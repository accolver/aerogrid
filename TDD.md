# Technical Design Document — AeroGrid (`aerogrid`)

- **Repository:** [`github.com/accolver/aerogrid`](https://github.com/accolver/aerogrid)
- **Status:** **Final Hardened Rev 3** (Active Implementation — Hardened Across 2 Adversarial Review Rounds by 9 Specialist Red-Teamers)
- **Target Platforms & Delivery Order:** **macOS 13+** (first) → **Linux X11 & Wayland (GNOME 46–51, KDE Plasma 6)** (second) → **Windows 10 1809+ / Windows 11** (third)
- **Upstream Baseline Audited:** [`nikitabobko/AeroSpace`](https://github.com/nikitabobko/AeroSpace) commit `a35cf19` (45 commands, 26 config root keys, `config-version = 1 | 2`, 137 `axDumps/` fixtures)
- **Companion Document:** [README.md](./README.md)

---

## Table of Contents

1. [Overview, Goals, Non-Goals & Upstream Divergence Allowlist](#1-overview-goals-non-goals--upstream-divergence-allowlist)
2. [Workspace & Crate Dependency Architecture](#2-workspace--crate-dependency-architecture)
3. [Core Domain Model & Algorithms (`aero-core`)](#3-core-domain-model--algorithms-aero-core)
4. [Configuration Schema, Compatibility & 5-Profile Layering (`aero-config`)](#4-configuration-schema-compatibility--5-profile-layering-aero-config)
5. [CLI, Embedded Shell, Formatting & Hardened IPC (`aero-cli-args`, `aero-ipc`, `aero-cli`)](#5-cli-embedded-shell-formatting--hardened-ipc-aero-cli-args-aero-ipc-aero-cli)
6. [Platform Boundary (`aero-platform`), 2-Lane Brain Actor & Dual Echo FSMs (`aero-daemon`)](#6-platform-boundary-aero-platform-2-lane-brain-actor--dual-echo-fsms-aero-daemon)
7. [macOS Backend Specification (`aero-backend-macos` — Target #1)](#7-macos-backend-specification-aero-backend-macos--target-1)
8. [Linux Backend Specification (`aero-backend-linux-x11` & `aero-backend-linux-wayland` — Target #2)](#8-linux-backend-specification-aero-backend-linux-x11--aero-backend-linux-wayland--target-2)
9. [Windows Backend Specification (`aero-backend-windows` — Target #3)](#9-windows-backend-specification-aero-backend-windows--target-3)
10. [Security Threat Model & 2-Phase WAL 4-Layer Crash Recovery](#10-security-threat-model--2-phase-wal-4-layer-crash-recovery)
11. [Build, Signing, Packaging & Distribution Pipeline](#11-build-signing-packaging--distribution-pipeline)
12. [5-Layer Verification Plan & Calibrated Performance Budgets](#12-5-layer-verification-plan--calibrated-performance-budgets)
13. [Detailed Versioned Roadmap (`v0.1.0` → `v1.0.0`) & Risk Register](#13-detailed-versioned-roadmap-v010--v100--risk-register)

---

## 1. Overview, Goals, Non-Goals & Upstream Divergence Allowlist

### 1.1 Architectural Mandate (Alternative A)
**AeroGrid** (`aerogrid`, internal crate namespace `aero-*`) implements a **single pure-Rust window-management core** (`aero-core`) paired with thin, OS-native platform backends behind an asynchronous `PlatformBackend` trait.

- **Hard Separation Invariant:** `aero-core`, `aero-config`, `aero-cli-args`, `aero-classify`, and `aero-platform` MUST compile with zero platform-windowing FFI dependencies, zero wall-clock reads (strictly injected `SimInstant`), and zero syscalls on every target OS. Platform backend crates MUST NOT own tiling tree state, normalization logic, workspace rules, DPI gap/resize math, or layout geometry.
- **Why Alternative A over Alternatives B/C:**
  - *Meta-WM transpilation (Alt B)* leaks semantics across AeroSpace, Sway, and GlazeWM (accordion padding, normalizations, `join-with`, floating focus projection, and embedded shell commands cannot map 1:1).
  - *Standalone Smithay Wayland compositor (Alt C)* introduces multi-year DRM/KMS/PipeWire/XWayland/IME scope pre-1.0; our clean `PlatformBackend` boundary allows adding `aero-backend-linux-smithay` post-1.0 without altering `aero-core`.

### 1.2 Explicit Non-Goals (Up to `v1.0.0`)
- No custom window decorations/titlebars or status-bar UIs (SketchyBar, Polybar, Waybar, Zebar integrate via CLI & `subscribe` JSONL).
- No disabling macOS System Integrity Protection (SIP) or injecting scripting additions into `Dock.app`.
- No Windows kernel drivers, DLL injection, or reliance on `IVirtualDesktopManagerInternal` COM vtables (public `IVirtualDesktopManager` is used strictly read-only for desktop isolation).
- No Sway/i3 IPC transpiler backend (architectural impedance mismatch — Sway/i3 own the tiling tree).
- No standalone DRM/KMS Wayland compositor before `v1.0.0`.

### 1.3 Upstream AeroSpace Practices Preserved vs. Intentional Divergence Allowlist

Exact initial-title `[window-launch]` preferences are an AeroGrid extension: an app ID alone cannot distinguish Steam's main client from Friends List. They change neither upstream callback syntax nor configs without the key. Their initial placement and simple callback precedence are specified in §4.

`agent` and `mcp` are AeroGrid-only local CLI entry points (§5.3) for
machine-readable discovery, validated editing and agent access. Neither is
available inside bindings, `eval`, or the daemon command protocol.

Desktop Settings adds optional `workspace-labels`, `workspace-default-monitor`, `window-launch` and exact-ID `app-launch` tables
as AeroGrid-only keys (§4). Legacy files require a separate AeroGrid copy before
using these extensions. None of them synthesize shell commands or callbacks.
Unlike upstream force assignments, preferred screens allow temporary manual moves.
Settings uses the shared configuration. A structured edit reconciles only that
preference in existing overlays; explicit platform customization remains available
in TOML. Legacy migration and first-file creation use the discovery home resolver,
including its account lookup when HOME is missing, never a symlink target's parent.

AeroGrid product names intentionally differ from the upstream AeroSpace oracle. Ship `aerogrid`, `aerogrid-daemon` and `aerogrid-watchdog`. Use AeroGridDaemon inside AeroGrid.app to avoid a case-insensitive filename collision with the CLI. Retain the upstream config grammar and legacy file lookup.


**Private GNOME and KWin L5 diagnostics (#92, #290, §6.2).** Only under explicit daemon
opt-in, bare `debug-windows` returns local WAL timings and hide decisions instead of inspecting
the focused client. This works without a responsive bridge or focused window
and avoids retrieving client data. Explicit `--window-id` retains its meaning.

**macOS built-in display parking trial (#8, §7.3.4).** In disposable
Aqua only, `AEROGRID_EXPERIMENTAL_RESIZE_PARK=1` enables a position-only
parking exception for previously laid out, managed external tiles too
large for every alternative display. Native minimization takes precedence
if both trials are requested. Use a unique Core Graphics built-in display
with a clear exterior edge. Never infer it from the screen name or primary
status. Exclude Zoom, floating windows and known size clamps. Fall back to
ordinary parking when planning cannot establish a safe reduced target.
The pure backend planner returns a temporary rectangle. Carry its size
and the journaled PID and process start time in the hide operation. Never
downgrade an existing reduced park to ordinary parking when its target
disappears. Retain its WAL until show or recovery. Preserve the full layout target and journal
the original restore frame, final anchor and temporary `parked_size`
before either AX mutation. This optional WAL field is omitted for
ordinary entries to retain legacy checksums. Recover any active trial
journal before downgrading. Recovery needs no environment flag.
For an exact offscreen reduced park whose original display area is
available, move the small frame first. Verify the new origin and unchanged
size before expanding, then require exact readback. Batch the moves by
PID and schedule a single 100 ms settling checkpoint on a global queue
within the existing recovery deadline. Keep AX on the recovery worker.
Recheck the process, live display bounds and the exact intermediate
frame before expansion. Recheck active display coverage before the first
position write as well. A late timer cannot issue writes. Stop on changed
identity, geometry or deadline. Preserve already visible frames including
a park point newly covered by a display. This avoids a 1081-point
AppKit clamp when expanding a portrait tile on a short laptop first.
Layout owns tiled restore geometry even through an unconfirmed show.
An AX intermediate frame must never become the restore frame on re-hide.

**macOS oversized-window experiment (#8, §10).** Only in an isolated
test session with `AEROGRID_EXPERIMENTAL_MINIMIZE=1`, a visible tile that fits
its source but exceeds the width or height of each alternative work area
can use AX minimization instead of corner parking. Preserve the original strategy while hidden. Commit
`MacMinimizePending` before attempting the mutation. Strictly verify
false → true on the per-PID worker and promote only the current hide
generation to `MacMinimized` on the serialized WAL lane. Consume this
authority durably before show or replay. An ambiguous minimized intent
stays unresolved and never authorizes unminimizing. Require matching
process and native identity and verified visibility before pruning.
No persistent helper or change to watchdog lifetime. This experiment
requires no external minimize actions outside explicit ownership tests (#58). AX cannot reliably
attribute a user re-minimization that races a crash. Production use
remains blocked on that ambiguity. Defer a same-PID cross-screen tile
transfer while a minimize is pending. Recompute from current state on
a 200 ms post-acknowledgment settle deadline, capped at 950 ms from the first hide. Retries
do not renew the hold. Resize retry count and tolerances are unchanged.

Every intentional behavioral divergence from upstream `nikitabobko/AeroSpace` (`a35cf19`) is locked here as the **Layer 3 Differential Oracle Allowlist**:

| Area | Upstream Behavior (`a35cf19`) | AeroGrid Design | Oracle Classification |
|---|---|---|---|
| macOS multi-display parking | Exterior probes choose a bottom corner of the source screen. | Check the full adjusted frame against each display. Prefer a clear far-right edge for fitting or unsettled windows on interior displays and oversized frames with a clear lower anchor to avoid caching a parked frame on the middle panel and to tolerate width changes. Keep settled windows on the original screen if they cannot fit at the destination. Otherwise try a clear upper edge on the source before an exterior corner on another screen to avoid exposing hidden windows or triggering AppKit repositioning. Keep the original restore frame. | Native visibility and recovery fix, tested by `--multi` |
| KDE Wayland held resize and gaps | Upstream uses macOS Carbon, not KGlobalAccel. | Allow native repeats only for single, nonzero relative resize or gap commands, including inner, outer, directional inner and all gaps. | Intentional native input extension, no TOML or CLI changes |
| macOS held resize | Pinned HotkeyBinding.swift dispatches on Carbon press. A held chord delivered only one press in a native control. | Repeat only direct relative resize commands to support continuous adjustment, without repeating destructive commands or compound shells. | Intentional native input extension, no TOML or CLI changes |
| Tree typing & global state | Untyped `TreeNode` class + 239-line runtime `getChildParentRelation()` `die()` + `@MainActor` globals | Typed `SlotMap` arenas + closed `WindowPlacement` enum inside owned `WorldState: Clone + Send` | **Structural** (identical observable behavior) |
| Concurrency & reentrancy | Reentrant `@MainActor` `async/await` sessions (`refresh.swift:198` hotfix) | 2-Lane Brain actor (immediate OS Causal Queue + serialized `ShellTransaction` lane) + off-thread `PlanCoordinator` & OS workers | **Bug Fix** (eliminates mid-layout GC & AST races) |
| Weight sizing on monitor switch | Pixel-scaled `adaptiveWeight` can go negative moving from ultrawide to narrow monitor | Strictly positive proportional weights + largest-remainder pixel allocation + symmetric water-filling clamp | **Allowlisted Upgrade** (pixel-identical on fixed monitor; eliminates negative widths) |
| Nested accordion entry & `auto` accordion orientation | First nonmatching layout target; `I7` enforces opposite orientation on all nested containers | Adds `default-accordion-orientation = 'auto' \| 'horizontal' \| 'vertical' \| 'inherit'` (default `'auto'`). Entering `Accordion` via `layout accordion` (or `h_accordion v_accordion` / `v_accordion h_accordion` from nested tiles when `opposite_orientation` is enabled) resolves `'auto'` from the container's fresh `last_virtual_rect` (fallback `last_physical_rect`, then `monitor.work_area`; `width >= height` → `Horizontal`, else `Vertical`). `Alive` nested `Accordion` containers are exempt from `I7` opposite-orientation normalization and stop `change_container_orientation` ancestor walks (so nested accordions and their children never rotate root columns into rows). Temporarily `MustBeFlattened` accordions still follow parent orientation under `I7`. | **Allowlisted Upgrade** |
| New window tiling parent | Always inserts newly created tiled windows into `focus.workspace.rootTilingContainer` | Adds `new-window-placement = 'focused' \| 'root'` (default `'focused'`). `'focused'` prefers the currently focused tiled window's parent container on the target workspace so new windows join the active nested group (e.g. an accordion or split), falling back to `root_tiling` when nothing tiled is focused there. `'root'` restores upstream top-level placement. | **Allowlisted Upgrade** |
| New window monitor placement | Always inserts newly created windows onto `focus.workspace` regardless of initial window frame | Uses `WorldState::workspace_for_new_window(info.frame)` (for both live `WindowCreated` and `FullSnapshot` adoption): when `info.frame` has positive width and height, prefers the focused monitor if its `rect` contains `info.frame.center()` (handling mirrored/overlapping monitors), else hits `monitor_at_point(center)` and places onto that monitor's visible workspace; falls back to `global_focus.workspace` for degenerate or off-screen frames. Does not steal `global_focus` until `WindowFocused`; `new_window_tiling_parent` falls back to `root` when unfocused. Accepted caveats: unplaced clients reporting `(0, 0, w, h)` hit the monitor covering `(0, 0)`; `next_window_layout_override` remains a single global slot. | **Allowlisted Upgrade** |
| Empty-workspace `Auto` root orientation sync | Resolves `default-root-container-orientation = 'auto'` only at workspace creation time | Calls `sync_auto_root_orientation(ws)` when an effectively empty workspace (`mru_windows.is_empty()`) is moved or adopted (`reparent_workspace`, `move_invisible_workspace_to_monitor`, `replace_monitor_adopting_workspaces`, `drain_removed_monitor_into`), when an existing monitor's `work_area` crosses orientation threshold (or was invalid) in `sync_monitors`, or when `reload-config` switches `default-root-container-orientation` to `'auto'`. Unchanged aspect ratios preserve explicit `layout` overrides on empty workspaces. | **Allowlisted Upgrade** |
| Stub workspace selection | Skips all `persistent-workspaces` when selecting a stub workspace (often inventing `"10"`) | After `prev_visible_workspace` and `workspace_mru`, reuses the first existing empty, invisible, non-force-assigned, non-focused workspace in natural order (avoiding donor `prev_visible_workspace` when possible), only creating a fresh non-persistent numeric workspace if none exist. | **Allowlisted Upgrade** |
| Primary-first default & blank workspace assignment | Assigns `"1"` and blank `persistent-workspaces` to `monitors[0]` or the focused monitor even when primary is at another index (or after Wayland bootstrap handoff) | `WorldState::new` assigns `"1"` to `primary` (`is_primary == true`, else index `0`) and `"2"`, `"3"`, ... (or a monitor's force-assigned workspace when targeting that index) to remaining monitors in input order (preserving `monitor_order`); `sync_monitors` adopts orphans into incoming primary monitors first and swaps an unconfigured empty visible placeholder on a newly added monitor to the first empty invisible non-forced non-focused workspace when `better_name < cur_name`; `instantiate_configured_workspaces` runs `force_assigned_workspaces` before placing remaining `persistent_workspaces` on `primary` (non-force-assigned existing workspaces are never reparented on `reload-config`). | **Allowlisted Upgrade** |
| Multi-level root absorption | Single `if` root absorption + child flatten (`normalizeContainers.swift:22`) | 1-pass idempotent `while` absorption in Subpass 1b | **Allowlisted Normalization Detail** |
| Fullscreen MRU with `Invisible` tab | `layoutRecursive.swift:43` checks `mostRecentWindowRecursive` (includes `Invisible` tabs) | Checks `most_recent_inhabited_window` so an active tab can fullscreen while a background tab is `Invisible` | **Allowlisted Upgrade** |
| Floating-window directional `focus` | Temporarily mutates live tree + async AX `getCenter()` (corrupts MRU) | Read-only `FloatingFocusProjection` with exact upstream-matching ephemeral MRU over cached/on-demand rects | **Allowlisted Upgrade** (identical focus target; zero MRU corruption & zero AX I/O) |
| `run-callback` no-match exit code | `Int32ExitCode.succ` bug (`ExitCode.swift:17`) returns `2` when 0 `on-window-detected` match | Returns `0` when 0 callbacks match (`2` only on error) | **Allowlisted Upstream Bug Fix** |
| macOS corner parking | Requests one point on both axes for ordinary windows | Keep one point horizontally and reserve the standard AppKit title bar vertically. On macOS 27 the system moved the requested y coordinate up by 31 points, leaving the pre-hide journal inaccurate. Zoom retains zero offsets. | **Allowlisted native bug fix** (L5 measured fixture geometry, outside the pure L3 corpus) |
| Termination unhide on macOS | Serial across apps; omits `+ monitorVisibleRect.topLeftCorner` on secondary displays; POSIX signal UB; no disk WAL | GCD signal source + parallel `>= 1500ms` unhide + fixed secondary-monitor origin + 2-phase WAL + zero-AX watchdog launching `open -g -n <bundle> --args --recover-only` (idempotent read-before-restore) | **Bug Fix & Hardening** |
| IPC socket path, framing & auth | `/tmp/bobko.aerospace-<user>.sock` (world-writable `/tmp`, no `flock`, 4 GiB untrusted alloc) | `dirhelper`-immune `0700` per-user runtime dir (`~/.local/state/aerogrid/s.sock` / `_CS_DARWIN_USER_CACHE_DIR` on macOS, `$XDG_RUNTIME_DIR` on Linux), `flock`, mutual peer auth, 1 MiB request cap, opt-in `--compat-tmp-socket` | **Security Hardening** |
| Subscriber fan-out | Sequential `await` on `@MainActor` per subscriber | Per-subscriber 256-slot `RingBuf + Notify` writer task (`v2` emits `lagged`; `v1` drops oldest silently) | **Reliability Fix** |
| Config diagnostics | Dotted `ConfigBacktrace` | Preserves `ConfigBacktrace` + `file:line:col` spans + Levenshtein suggestions + config-time regex validation for `test ~=` in TOML | **UX Enhancement** |
| `test` empty RHS literal | `test %{window-title} = ''` rejected (`singleOrNil()` returns `nil` on empty token list) | Allows empty RHS literal `""` (useful for matching untitled windows) while still rejecting RHS `%{...}` interpolations | **Allowlisted Upstream Bug Fix** |
| `config` CLI formatting details | `exec-and-forget` description prepends an extra space (`"exec-and-forget  ..."`), `--config-path` points to app-bundle `default-config.toml`, `--json` pretty-prints | Single-space `exec-and-forget ...` description, `<built-in default>` sentinel when running embedded default with no file on disk, and compact deterministic JSON encoding | **Allowlisted Formatting Detail** |
| Native `.aerogrid.toml` merged defaults & `key = ""` clear | Any config file on disk parses standalone against empty `Config::default()` (`modes = {}`), and `key = ""` parses as `Shell::Empty` | Native AeroGrid config files (`~/.aerogrid.toml`, `${XDG_CONFIG_HOME}/aerogrid/aerogrid.toml`, `%APPDATA%\aerogrid\aerogrid.toml`, and non-`aerospace.toml` explicit paths) layer on top of embedded `default-config.toml` (`default_base → default_overlays(profile) → user_base → user_overlays(profile)`), defaulting omitted `config-version` to `2`. Exact empty string `key = ""` inside `[mode.<m>.binding]` clears/unbinds an inherited default binding, while `key = []` (and `" "` / `[""]`) remains `Shell::Empty` (grab & swallow). Legacy `.aerospace.toml` / `aerospace.toml` files (including symlinks targeting one) remain strictly standalone for upstream parity. | **Allowlisted Upgrade** |
| Mouse drag-resize & drag-to-swap commit | Live resize/swap during `leftMouseDragged` | Commit on `LeftMouseUp` with pre-drag multi-level weight conservation (`w_i' = w_i + (Δ/S_c) * W_c`), `5pt * unit_scale` threshold, same-workspace swap, cross-monitor move, and center-based floating reparenting without double-scaling | **Allowlisted Ergonomic Detail** (zero AX echo feedback mid-drag; exact multi-level sibling preservation) |
| Focus-follows-mouse occlusion | `AXUIElementCopyElementAtPosition` checks `AXRole == AXWindow` only (focuses tiles behind Raycast/popups) | Off-main `AXUIElementCopyElementAtPosition` + `_AXUIElementGetWindow` emits `PointerHit::{OsWindow, NonWindowUi, Unknown}`, suppressing FFM over unmanaged popups/menus/Raycast/Spotlight | **Allowlisted Upgrade** (eliminates focus theft behind overlays) |
| Secure Input polling | Global `kAXFocusedUIElementChangedNotification` across apps | Main-Thread debounced `IsSecureEventInputEnabled()` probes (`didActivateApplication`, `AXFocusedWindowChanged`, `LeftMouseUp`, active-only 1.5s timer) + active-only IOKit `IOConsoleUsers` refresh | **Performance Hardening** (avoids Chromium/Electron 50–500 Hz DOM AX tree instantiation) |
| macOS AX & UX engineering | Per-PID AX workers, 1s timeout, `AXEnhancedUserInterface`, `Size→Pos→Size`, 137 `axDumps`, Carbon hotkeys, Secure Input HUD, corner probe, proactive `closedWindowsCache`, `height - 1` | **Preserved faithfully** (batch-scoped `AXEnhancedUserInterface` with `needs_eui_restore` + `tiling_height_inset = 1`) | **Upstream Parity** |

---

**macOS floating movement (intentional §1.3 divergence).** Upstream rejects directional move on a float. AeroGrid moves it 50 points per command within the workspace work area, preserving dimensions, focus and placement. First detachment leaves room to move on axes filled by a tile. Later toggles restore the manually positioned frame. Apply the existing press/release correlation to floating windows too. Keep native fullscreen and tiling guards.

**KWin move intent (#348).** Latch `move === true && resize === false` at interactive grab start. Carry `move_only` on the matching `UserDragEnded` (absent means false). A confirmed move can change size during tab detachment; preserve tile weights and use normal drop targeting. Other gestures retain geometry inference.

**Alt/Option move (intentional §1.3 divergence).** Ordinary moves still swap. While a native move is in progress the OS owns the frame (`UserManipulating`); the Brain commits a persistent float instead of swapping only after genuine displacement beyond the existing deadzone. Preserve the native final frame, choose the visible workspace at its center, invalidate closed-window state and reflow siblings through core mutators. No browser automation or global keyboard grab.

Latch Option on the existing AppKit mouse-down event and consume it only for a focused move from that press, including same-batch mouse-up. Reject pre-press observations. For X11 use live MOD1 on a verified Button1 EWMH Move; GNOME reports the starting frame for MOD1 `MOVING` and `MOVING_UNCONSTRAINED` only. Authoritative brackets take precedence over background geometry; compare against the native start frame so cancellation returning to that frame cannot detach a tile. Missing metadata (including older GNOME bridges and Plasma QML) means ordinary drag. Never float on resize, click, stale/aborted session, hidden or fullscreen window, disabled or read-only daemon. See §3 and §6 for drag and echo semantics.

Reject native starts older than the last completed grab. A GNOME reader that still owns its connection epoch on EOF emits `BridgeDragCancelled`; unwind manipulation without a synthetic drop, hiding or destroying windows. A newer grab must survive delayed cancellation of the previous stream.

## 2. Workspace & Crate Dependency Architecture

`aero-settings` → `aero-daemon` (shared source, writer and local snapshot types),
`aero-config`, `aero-cli-args`, `aero-ipc`. Its `aerogrid-settings` executable is installed
next to `aerogrid-daemon`. Only the editor links the GUI stack. The daemon launches
it by absolute sibling path; CLI, daemon and backend dependency bans still apply.
The default launcher asks the running daemon to show its editor via a bare authenticated
`internal-open-settings` request (no payload or targets). The offline editor can also
be used without a daemon, or with an explicit `--config-path` for a different file.

```mermaid
flowchart TD
    CLI[aero-cli] --> ARGS[aero-cli-args]
    CLI --> IPC[aero-ipc]
    WD[aero-watchdog] --> IPC
    IPC --> ARGS

    DAEMON[aero-daemon] --> CORE[aero-core]
    DAEMON --> CONFIG[aero-config]
    DAEMON --> ARGS
    DAEMON --> IPC
    DAEMON --> PLAT[aero-platform]
    DAEMON --> CLS[aero-classify]
    DAEMON -. "cfg(macos)" .-> MAC[aero-backend-macos]
    DAEMON -. "cfg(linux)" .-> X11[aero-backend-linux-x11]
    DAEMON -. "cfg(linux)" .-> WL[aero-backend-linux-wayland]
    DAEMON -. "cfg(windows)" .-> WIN[aero-backend-windows]

    CONFIG --> ARGS
    CONFIG --> PLAT
    CORE --> ARGS
    CORE --> CONFIG
    CORE --> PLAT
    MAC --> PLAT
    MAC --> CLS
    X11 --> PLAT
    X11 --> CLS
    X11 --> LCOM[aero-backend-linux-common]
    WL --> PLAT
    WL --> CLS
    WL --> LCOM
    LCOM --> PLAT
    WIN --> PLAT
    WIN --> CLS
```

### Crate Contracts & Rules
- **`aero-cli-args`**: Zero-heavy-dep crate shared by `aero-cli`, `aero-core`, and `aero-config`. Houses all 45+2 command arg structs, `LogicalWorkspaceName`, exact upstream embedded shell lexer/parser, `%{format-var}` parser, and `ExitCode` (`0 | 1 | 2`). Keeps `aero-cli` startup `< 5 ms`.
- **`aero-config`**: `toml` + `toml_edit` span-aware parser for `config-version = 1 | 2` (all 26 root keys), non-fail-fast diagnostics, 5-profile `[os.*]` validation & sequential unbind/merge pipeline, `[key-mapping]` presets + `modifier-aliases`, and `DynamicConfigValue<T>`.
- **`aero-classify`**: Pure zero-FFI crate containing all 4 window classification engines (`macos`, `x11`, `wayland`, `win32`) operating against abstract attribute traits so **every classifier and all 4 real-app dump corpora (`ax-dumps/`, `x11-dumps/`, `wayland-dumps/`, `win32-dumps/`) compile and run unconditionally on every CI OS**.
- **`aero-platform`**: Pure interface crate defining `PlatformBackend`, `BackendCapabilities`, `PlatformError`, `CoordSpace`, `MonitorInfo`, `DesiredLayoutPlan`, `PlatformEvent`, `ApplyOutcome`, `PhysicalKey`/`LogicalKey`, `SimInstant`/`SimClock`, and **`MockPlatformBackend`** (feature-gated `test-support` so L1/L4 tests need no separate mock crate). Zero OS FFI.
- **`aero-core`**: Pure deterministic WM engine (`WorldState`, `SlotMap` arenas, invariants `I1`–`I10`, 3-subpass normalization, DPI-aware proportional layout solver, command executor, Dual Echo FSMs). Zero threads, zero wall clocks (takes `now: SimInstant`), zero syscalls.
- **`aero-ipc`**: Framed `v1`/`v2` wire protocol, `ClientRequest`/`ServerAnswer`/`ServerEvent`, mutual-auth UDS (`AF_UNIX`) and Windows Named Pipe transports, per-subscriber ring buffers. Splits `server` (Tokio async) from default lightweight `std` blocking client so `aero-cli` compiles with zero async-runtime overhead (`< 5 ms` cold start).
- **`aero-backend-*`**: Strictly target-gated via `[target.'cfg(target_os = "...")'.dependencies]`. On Linux, `aero-backend-linux-common` (`#![forbid(unsafe_code)]`, depending only on `aero-platform` + `rustix` on Unix) shares zero-FFI PipeWire/PulseAudio (`wpctl`/`pactl`) volume control and `systemd --user` helpers between `aero-backend-linux-x11` and `aero-backend-linux-wayland` without creating a cross-dependency between X11 and Wayland crates.
- **`aero-daemon`**: Entrypoint binary (`aerogrid-daemon` / `AeroGrid.app` / `aerogrid-daemon.exe`), 2-lane Brain actor (OS Causal Queue + serialized `ShellTransaction` lane + Coalesced Background Queue), off-Brain Tokio `PlanCoordinator`, `notify` parent-dir config watcher, 2-phase atomic WAL writer, `--recover-only` mode, and OS tray shell.
- **`aero-watchdog`**: Dedicated minimal zero-AX / zero-AppKit / zero-Tokio crash-recovery pipe monitor binary (`aerogrid-watchdog`, `#![forbid(unsafe_code)]`, depending ONLY on `aero-ipc` default features) bundled inside `AeroGrid.app/Contents/MacOS/` so `otool -L` guarantees zero GUI/Accessibility linkage and `killall AeroGridDaemon` cannot disarm Layer-2 recovery.
- **`aero-cli`**: Thin console binary (`aerogrid` / `aerogrid.exe` — separate console subsystem on Windows) depending ONLY on `aero-cli-args` + `aero-ipc` (**zero OS-windowing or D-Bus crates!**). `aerogrid recover-windows` delegates cleanly via process spawn to `aerogrid-daemon --recover-only` (or exact-path `/usr/bin/open -g -n -W <canonical_bundle> --args --recover-only --status-file <path>` on macOS — see §10.2).

---

## 3. Core Domain Model & Algorithms (`aero-core`)

### 3.1 Typed Generational Arena (`WorldState`)

All tree state lives inside a single owned value type `WorldState: Clone + Send` backed by `slotmap::SlotMap`. Distinct generational key types (`(idx: u32, gen: u32)`) eliminate ABA aliasing, dangling pointers, and upstream's 239-line runtime parent-child `die()` table at compile time.

```rust
use aero_platform::SimInstant;
use slotmap::{new_key_type, SlotMap};
use smallvec::SmallVec;
use std::collections::{BTreeMap, HashMap};

new_key_type! {
    pub struct MonitorKey;
    pub struct WorkspaceKey;
    pub struct ContainerKey;
    pub struct WindowKey;
}

/// Stable external window ID (`--window-id`, `AEROGRID_WINDOW_ID`, `subscribe`).
/// Decoupled from `WindowKey` and `Option<PlatformWindowHandle>` (which detaches on `Dead`
/// tombstones and remaps atomically on macOS `experimental-native-tabs` swaps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

/// Natural workspace sort key matching upstream `StringLogicalSegments`:
/// numeric runs compare numerically and sort before strings ("1" < "2" < "10" < "A").
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogicalWorkspaceName { /* pre-parsed segments + raw String */ }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TilingChild { Window(WindowKey), Container(ContainerKey) }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContainerParent { Workspace(WorkspaceKey), Container(ContainerKey) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePlacement { Tiling, Floating, Reclassify }

/// Closed placement enum replacing upstream's 6 shim containers + NilTreeNode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPlacement {
    Tiling { parent: ContainerKey },
    Floating { workspace: WorkspaceKey },
    NativeFullscreen { workspace: WorkspaceKey, restore_to: RestorePlacement },
    NativeHiddenApp { workspace: WorkspaceKey, restore_to: RestorePlacement },
    /// Global (workspace-less, matching upstream `macosMinimizedWindowsContainer`).
    /// Prevents dangling `WorkspaceKey` when the former empty workspace is GC'd;
    /// unminimizing restores onto `global_focus.workspace`.
    NativeMinimized { restore_to: RestorePlacement },
    Popup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLifeStatus { Alive, Invisible, Dead }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerLifeStatus { Alive, MustBeFlattened, DeadOrInvisible }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation { Horizontal, Vertical }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind { Tiles, Accordion }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MruPolicy { PromoteToFront, PreservePosition, InsertAtBack }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manageability {
    Managed,
    Clamped { min_size: Size },
    Unmanageable(UnmanageableReason), // AccessDenied (UIPI), NativeExclusiveFullscreen
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleHydrationState {
    Unhydrated { detected_at: SimInstant }, // Eligible for one-shot title-rule re-eval within 500ms
    Hydrated,
}

/// Transitional async window states stored on `WindowNode` without altering `WindowLifeStatus` or `I7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTransition {
    PendingClose { deadline: SimInstant },            // Skipped by focus/balance-sizes; cancelled if "Save?" sheet keeps window alive
    PendingNativeFullscreen { deadline: SimInstant }, // Excluded from corner-parking/cloaking if chained with `workspace`
    PendingNativeMinimize { deadline: SimInstant },   // Excluded from corner-parking/cloaking while native minimize RPC is in flight
}
```

#### Secondary Indices, `PendingClose` Focus Semantics & Zero-Display Fallback
`WorldState` fields are private to `aero-core::world`. All mutations run through atomic primitives (`attach_tiling_child`, `detach_tiling_child`, `set_window_placement`, `remap_window_handle`, `remove_window`, `reparent_workspace`, `normalize_workspace`):
- `workspace_by_name: BTreeMap<LogicalWorkspaceName, WorkspaceKey>` (natural order everywhere).
- `window_by_id: HashMap<WindowId, WindowKey>` (total bijection with `self.windows`).
- `window_by_handle: HashMap<PlatformWindowHandle, WindowKey>` (exact bijection over `{ w | w.platform_handle.is_some() }`).
- **`PendingClose` semantics:** Marking a focused window `PendingClose` immediately repairs `global_focus.window` to the next non-`PendingClose` MRU window (so chained `close; close` closes two distinct windows, never the same window twice) while recording a transient `last_closed_origin` for an immediately chained directional `focus` (`close; focus left`).
- **Zero-Display Fallback:** Whenever the OS reports 0 displays (macOS lid close, RDP disconnect, DPMS blackout), `WorldState` retains a synthetic virtual fallback `MonitorNode` so `I5` and `I10` remain unconditionally satisfied.
  On macOS (#52) this monitor is model-only: fence queued layout packets on display loss, discard synthetic pointer warps, and defer layout dispatch, focus and disable restores until physical adoption. Preserve WAL failure bookkeeping and parked restore frames through model refreshes. Reset stale echo state and re-solve against the returning display. For deferred disable, fit the original parked restore frame into the adopted work area. A synthetic monitor cannot supply WAL visibility evidence. Native state changes still take precedence over workspace intent; never infer ownership from a journal entry alone.
  **Queued macOS shows (#53):** Before Stage A, a parked restore has one claim per window. Under the stage lock the coordinator claims it before WAL mutation. A superseding solve can instead claim it before publishing the new plan, merging the unhide into current geometry and rearming current focus. Replacing an unchanged target advances the generation without extending its deadline or renewing the retry budget. Even after silent timeout, transfer only the outstanding last attempt. Never replay staged work or superseded pointer warps. Invalidate individual claims on lifetime loss, native takeover or drag. On display loss or disable, reclaim only unstarted parks, retaining original restore metadata without reviving old hide callbacks. Only current physical readback authorizes journal release.
  Until Stage A, passive AX geometry belongs to the previous frame. Only an eligible drag can take over the queued restore. A target change within clamp tolerance updates the queued destination without moving the original clamp baseline or granting another attempt.
  A hide reversal before Stage A reclaims the original park and restore frame. An unresolved hide must dispatch even without a sibling change, under a fresh generation but sharing the same-target, same-epoch write permit. A settled park needs no new write. While disabled, renew only unstarted restores on a new display epoch, fitting the original frame to the current workspace.
  Queuing a show interrupts an in-flight hide. Disable, re-enable and display changes preserve that unresolved intent without accepting the interrupted generation’s callbacks. Only a newly dispatched hide can make its own generation eligible again.

#### Executable Structural Invariants (`I1`–`I10`, verified via `WorldState::assert_invariants`)
Verified under `#[cfg(debug_assertions)]` after commands and after every transition in `proptest`:
- **I1 (Bidirectional Exactness):** `c.children` contains `child` iff `child.parent == Container(c)`, with zero duplicates.
- **I2 (Acyclicity & Reachability):** Every `ContainerKey` in `self.containers` is reachable from exactly one `WorkspaceNode.root_tiling` (zero leaked arena slots).
- **I3 (Window Partitioning & Bijections):** Every `WindowKey` appears in **exactly one** placement list matching `window.placement`; `window_by_id` is a total bijection with `self.windows`; `window_by_handle` is an exact bijection with `{ w ∈ windows | w.platform_handle.is_some() }`.
- **I4 (MRU Permutation):** For every container `c`, `c.mru_order` is a duplicate-free permutation of `c.children`. For every workspace `ws`, `ws.mru_windows` is a duplicate-free permutation of **all** windows currently placed in `ws` (including `Invisible` and lock-frozen `Dead` tombstones until `remove_window`); callers filter `is_inhabited && !is_pending_close` on read.
- **I5 (Workspace–Monitor Consistency):** At least one `MonitorNode` exists; every `WorkspaceKey` belongs to an existing `MonitorKey`; every `monitor.visible_workspace` is in `monitor.workspaces`; `workspace_by_name` is an exact bijection.
- **I6 (Weight Positivity):** Every tiling node has `weight.is_finite() && weight >= MIN_WEIGHT` (`1e-4`).
- **I7 (Post-Normalization Tightness):** After `normalize_workspace`:
  - Root container ALWAYS has `r.life_status == Alive`.
  - No empty non-root container exists.
  - If `flatten_containers`: no non-root container has `children.len() == 1`, and `r.children` is not a single `Container`.
  - For every non-root container `c`: `c.life_status` matches its exact inhabited count (`0 => DeadOrInvisible`, `1 if flatten => MustBeFlattened`, `_ => Alive`).
  - If `opposite_orientation`: every `Alive` nested non-`Accordion` container has `orientation == nearest_alive_ancestor.orientation.opposite()`, and every `MustBeFlattened` container has `orientation == parent.orientation`. (`Alive` nested `Accordion` containers keep their own orientation and pass it down to descendants.)
- **I8 (Focus Validity):** `global_focus.workspace` exists and equals its monitor's `visible_workspace`; if `global_focus.window == Some(w)`, then `w` exists, has a **workspace-bound** placement (`Tiling | Floating | NativeFullscreen | NativeHiddenApp` — NEVER `NativeMinimized` or `Popup`), and belongs to `global_focus.workspace` (`life_status != Alive` permitted only via explicit `focus --window-id` or lock-freeze). `set_window_placement` and `remove_window` immediately repair `global_focus.window` if invalidated; `focus --window-id` rejects `NativeMinimized`/`Popup` with exit `2`.
- **I9 (Fullscreen Uniqueness & Auto-Clear on Visible Workspaces):** Post-layout on every **visible** workspace: at most one inhabited, non-`UserManipulating` tiling window has `is_fullscreen == true`, and it MUST equal `root_tiling.most_recent_inhabited_window`; no inhabited floating window on a visible workspace retains `is_fullscreen == true` post-layout.
- **I10 (Monitor Workspace Partitioning):** Monitor workspace lists are pairwise disjoint, non-empty, and cover every workspace in `self.workspaces`.

### 3.2 3-Subpass $O(N)$ Tree Normalization & `MustBeFlattened` Transparency
Runs on every workspace after every command and every refresh:

1. **Subpass 1a — Bottom-Up Empty Pruning:** Post-order traverse child containers; remove any empty non-root container from `parent.children`, `parent.mru_order`, and `self.containers`.
2. **Subpass 1b — Pre-Order Root Absorption:** `while flatten_containers && r.children.len() == 1 && matches!(r.children[0], TilingChild::Container(_))`: absorb the sole child container's `orientation`, `layout`, `children`, and `mru_order` directly into `r`, reparent grandchildren to `r`, and delete the child container. *(Guarantees `root(H-tiles, [c(V-accordion, [W1])])` becomes `root(V-accordion, [W1])`.)*
3. **Subpass 1c — Post-Order Non-Root Flattening & Tombstone Status:** For every remaining non-root container `c`:
   - If `flatten_containers && c.children.len() == 1`: replace `Container(c)` in `parent.children` at `c`'s exact index with `sole_child`, replace `Container(c)` **in place** inside `parent.mru_order` (preserving MRU rank), transfer `c.weight`, update parent pointer, delete `c`.
   - Compute `inhabited_count` across `c.children`: set `0 => DeadOrInvisible`, `1 if flatten_containers => MustBeFlattened`, `_ => Alive`. Force `r.life_status = Alive`.
4. **Pass 2 — Top-Down Opposite Orientation:** When `enable-normalization-opposite-orientation-for-nested-containers = true`: `DeadOrInvisible` returns; `Alive` nested `Accordion` containers preserve their orientation and pass it down to descendants (a temporary `MustBeFlattened` dip still adopts `parent_orientation` under `I7`); other `Alive` containers flip opposite `parent_orientation`; `MustBeFlattened` transparently adopts `parent_orientation`. Calling `change_orientation(c, target)` walks up flipping every `Alive` ancestor until hitting either root or an `Alive` nested `Accordion` (which absorbs the flip and stops the walk), then normalizes the workspace so descendants update without rotating ancestors. Note that wrapping a `v_accordion` root on perpendicular `cmd_move` preserves its `Accordion` orientation, and `deep_move_in` into a same-orientation nested `Accordion` matches its orientation directly.
5. **Mandatory `MustBeFlattened` Transparency:** Every tree command (`layout`, `resize`, `join-with`, `move`, `deep_move_in`, `swap`, `FloatingFocusProjection`) and `attach_tiling_child` MUST resolve targets through `nearest_alive_tiling_parent()` and `resolved_through_must_be_flattened()` (debug-asserting no direct mutation/attachment onto a `MustBeFlattened` container).

### 3.3 DPI-Aware Proportional Weight Layout Solver (`tiles`, `accordion`, `resize`, `fullscreen`)

1. **Unified Coordinate-Space Scaling (`aero-core` owns ALL scaling!):**
   - `MonitorInfo` carries `coord_space: CoordSpace::{Logical, Physical}`, `scale_factor: f64`, and `tiling_height_inset: u32` (`1` on macOS, `0` on Linux/Windows).
   - Preserve the one-based `NSScreen.screens` index in `MonitorInfo.appkit_screen_index` before spatial sorting. Refresh it with every topology snapshot. Only `%{monitor-appkit-nsscreen-screens-id}` uses this value, falling back to spatial order when absent. Monitor selectors and `%{monitor-id}` retain spatial order.
   - `unit_scale = match monitor.coord_space { Logical => 1.0, Physical => monitor.scale_factor }`.
   - Every user-configured length (`gaps.{inner,outer}.*`, `accordion-padding`, `resize` units, `min_tile_px = round(32.0 * unit_scale)`, `5pt` mouse drag deadzone, and floating-window cross-monitor size transfers) scales uniformly by `unit_scale` inside `aero-core`.
   - **Per-monitor gaps (#263).** Upstream `a35cf19` (`DynamicConfigValue.getValue`, `MonitorDescriptionEx.swift`, `layoutRecursive.swift`) resolves each of the six lengths for the **workspace's monitor**. The Brain resolves each output against a separate spatial view of the complete real snapshot, ordered by `(rect.x, rect.y)` as in `globalSortedMonitorInfos`. Break equal-origin ties by ID then input position, consistent with X11 and AeroGrid's existing distinct-ID mirrored-output tests (upstream's monitor tree assumes unique origins). In this private view only, after sorting, use unique nonempty snapshot indices as comparison IDs for `resolve_for_monitor` on both sides of the match. This preserves compiled regex reuse and distinguishes duplicate or absent IDs even at the same origin. Each regex selects the first matching name, then the first applicable rule wins per field. Never alter platform IDs, sort primary first or reorder CLI/force-assignment indices to implement gaps.
   - Store logical `GapConfig` values in **original snapshot order**, not spatial rank. `WorldState::new` and `sync_monitors` populate `monitor_order` in input order even on adoption. Find the workspace's current generational `MonitorKey` in that order once per workspace pass. Never index by arena slot, persist ranks across snapshots, or key a map solely by `MonitorInfo.id` (possibly empty, duplicated, or index-derived). Rebuild settings together with startup, accepted reload, authoritative reconnect and topology snapshots, even when only primary changes. Preserve scalar gaps for uniform callers and the existing no-output behavior: an empty startup/topology slice yields zero gaps, a reconnect without monitor data retains the current topology, and reload resolves against the world's current order (including a lone synthetic monitor).
   - Share one pure root calculation between `workspace_root_rects`, floating focus, background virtual layout for resize/drag and visible layout. Carry the same gaps and scale through recursive children, including nested tiles inside accordions. Apply outer insets once, preserve fullscreen bypass and floating placement, and never modify the backend's work area. On topology changes compare the previous and incoming resolved gaps and `(id, scale)` in snapshot order, never arena order. A gap change uses the existing scale-change reset of clamped windows and dispatch targets, even at equal scale, so small changes within echo tolerance can be applied. Reconnect and reload already reset clamps.
   - Verify exact dispatched and native frames on two 1280×800 logical outputs: with all gaps 8 except `outer.right = [{ monitor.main = 8 }, 625]`, widths must change from `(1264, 647)` to `(647, 1264)` when only priority reverses. Exercise unsorted enumeration, equal-origin ties, reversed positions, slot reuse, primary-only changes, hidden workspace reload, clamp tolerance, dynamic inner gaps, extreme insets, scale and transfers in L1/L4; require L3 (§12.1).
   - Workspace physical tiling root starts at `work_area` minus scaled `outer_gaps`, subtracting `monitor.tiling_height_inset` **once** from root tiling physical height while leaving `virtual_rect`, `fullscreen`, `floating`, and `visible_rect` exact (`last_physical_rect == actual AX frame`).
2. **`WEIGHT_AUTO` & `balance-sizes`:**
   - `WEIGHT_AUTO` on insertion computes `mean(inhabited_siblings.weight)`, falling back to `mean(all_siblings.weight)`, else `1.0`.
   - `balance-sizes` sets every inhabited child of every `.tiles` container recursively to `mean(inhabited_children.weight)` (preserving total weight scale relative to `Invisible` tombstones).
3. **Proportional `tiles` Layout & Exact Odd-Gap Splitting:**
   - Ideal float spans $s_i = \text{available\_span} \cdot (w_i / W)$ over inhabited children, rounded via **largest-remainder integer allocation** (ties broken by child index) so $\sum \text{span}_i = \text{available\_span}$ to the exact pixel with zero overlap.
   - Odd inner gap $g$ splits as `left = g / 2`, `right = g - left` so every adjacent pair has exact gap `right + left == g` with zero 1px loss: single `(0, 0)`, first `(0, right)`, middle `(left, right)`, last `(left, 0)`.
4. **`resize <width|height|smart|smart-opposite> ([+|-]<N> | <N>)` & Symmetric Water-Filling Clamping:**
   - Resolve `(node, parent, orientation)` through `Alive` `.tiles` ancestors. If inhabited count $k \le 1$, no-op.
   - Compute `virtual_span(parent)` via a pure on-demand recursive layout helper from `monitor.work_area - outer_gaps` whenever `parent.last_virtual_rect` is `None` or dirty (works identically on background workspaces and chained commands!).
   - `ResizeMode::Add(px)` / `Sub(px)` / `Set(target_px)` (`px_delta = target_px * unit_scale - virtual_span * (w_node / W)`).
   - **Symmetric Saturation-Safe Water-Filling Clamp (guarantees `I6` & constant `Σw` unconditionally!):**
     - `eff_min = ((min_tile_px / virtual_span) * W).min(W / (k as f64)).max(MIN_WEIGHT)`.
     - Clamp `w_delta = (px_delta / virtual_span) * W` symmetrically **before** distribution:
       `w_delta = w_delta.clamp(eff_min - w_node, siblings.iter().map(|s| (w_s - eff_min).max(0.0)).sum())`.
     - Add `w_delta` to `w_node` and iteratively distribute `-w_delta` across unclamped siblings (flooring each sibling at `w_s.min(eff_min)` on shrink/grow), transferring any residual to remaining slack siblings.
   - **macOS title-bar release ordering.** AX can first report movement after button release. Correlate one press inside the focused visible tile with a matching translated frame and pointer release in either order within 250 ms of each other. If AX arrives first, later frames update the geometry without extending the 250 ms deadline from the first translated button-up frame. Keep the original Option state and drop point. Require stable window identity, focus and plan generation. Reject clicks, stale observations, unrelated motion and changed sizes. Expire unmatched evidence without blocking new gestures. A drag to an empty monitor must not become a desktop click.
   - **Mouse drag-resize & drag-to-swap/move:** Skip resize inference for confirmed KWin moves (§1.3). Capture pre-drag `ActiveUserDrag` (`start_rect` from `Clamped.observed_rect` or `last_physical_rect`/`floating_rect` + horizontal/vertical `DragResizeSnapshot` chains). Use threshold `thresh = round(5.0 * unit_scale)`: if `|dw| > thresh || |dh| > thresh` (and not WM `fullscreen`), evaluate all 4 edges independently (`Before`/`After`) via `apply_multi_level_drag_resize`: select innermost ancestor with non-empty `side_range`, constrain `Δ` against every intermediate container's `eff_min` (`I6`/`I10`), apply clamped `applied_delta` to that ancestor, and update every intermediate container's dragged-branch weight via $w_i' = w_i + (\text{applied\_delta} / S_c) \cdot W_c$ so untouched inner siblings keep exact pixel spans! Otherwise, if displacement `>= thresh`, run `commit_tiling_mouse_drop` (same-workspace swap preserving weights, or cross-monitor move to target monitor's visible workspace matching `moveWithMouse.swift`). Dragged floating windows reparent via `reparent_floating_window_from_user_drag` using `final_rect.center()` without `transfer_floating_rect` double-scaling.
5. **`accordion` Layout:** Exact upstream priority order around `mru_index` using `p = round(accordion_padding * unit_scale)`: `k==1 -> (0,0)`, `i==0 -> (0,p)`, `i==k-1 -> (p,0)`, `i==mru-1 -> (0,2p)`, `i==mru+1 -> (2p,0)`, else `(p,p)`.
6. **WM `fullscreen` (`--no-outer-gaps`):** On visible workspaces, tiling window with `is_fullscreen && self == root_tiling.most_recent_inhabited_window` fills `monitor.work_area` (if `no_outer_gaps_in_fullscreen`) or `work_area - outer_gaps`. Other inhabited non-`UserManipulating` tiling windows auto-clear `is_fullscreen = false`; floating fullscreen clears after its one-shot resize on the visible workspace.

### 3.4 Floating Windows, Exact `FloatingFocusProjection` & Workspace Lifecycle
- **Read-Only `FloatingFocusProjection` (Exact L3 Upstream Parity):**
  - Unless `--ignore-floating`, ensure virtual rects are up-to-date via the pure on-demand layout helper (zero reliance on stale/`None` `last_virtual_rect`).
  - For each alive floating window `fw` with `center = fw.floating_rect.map(|r| r.center()).unwrap_or(monitor.work_area.center())`:
    1. Clamp `center` **only** for `find_window_recursively(root_tiling, virtual: true)` hit-testing; fallback to `(root_tiling, 0)` when the tiling tree is empty.
    2. Resolve `(tiling_parent, ancestor_idx) = hit.nearest_alive_tiling_parent()`.
    3. Compare **unclamped** `center.proj(orient) >= hit_center.proj(orient)` → `ancestor_idx + 1` else `ancestor_idx` (`Tiles`), or `len` else `0` (`Accordion`); sort projected floating entries descending by unclamped `center.proj(tiling_parent.orient)` with deterministic `WindowId` tie-breaker.
    4. **Exact Ephemeral MRU Construction:** Initialize each container's ephemeral MRU from `c.mru_order`; for each projected floating window in descending `center.proj` order, simulate `push_or_raise` along its ancestor chain up to `root`; finally re-raise `workspace.most_recent_inhabited_window` along its ancestor chain (reproducing upstream `makeFloatingWindowsSeenAsTiling`'s exact perpendicular-focus winner with zero `WorldState` mutation!).
    5. Applies to cardinal `focus`, `dfs-next`, `dfs-prev`, `dfs-index`, and `--boundaries-action wrap-around-the-workspace` (destination monitors on `all-monitors-outer-frame` are not projected).
- **Workspace GC, Stubs, Force Assignment & Proactive `closed_windows_cache`:**
  - `refresh_model` calls `instantiate_configured_workspaces()` (processing `workspace-to-monitor-force-assignment`, which reparents matching workspaces, before remaining `persistent-workspaces`, which default to the primary monitor without reparenting already-existing non-force-assigned workspaces on `reload-config`), and GCs workspaces that are non-persistent, effectively empty, invisible, and unfocused.
  - At startup and on `sync_monitors` orphan handoff (e.g., 2-monitor Wayland bootstrap `[wayland-bootstrap-0]` → `[DP-2, DP-3]`), the primary monitor receives `"1"` and all remaining blank persistent workspaces (`3..9`, `A..Z` for 2 monitors; `4..9`, `A..Z` for 3 monitors), secondary/tertiary monitors receive `"2"`, `"3"`, ... (swapping placeholders like `"10"` to the first empty invisible workspace when `better_name < cur_name`), while `monitor_order` retains input order. When `default-root-container-orientation = 'auto'`, effectively empty workspaces (`is_workspace_effectively_empty`, conservatively skipping workspaces holding any floating, fullscreen, hidden, or lock-frozen window) re-resolve `root_tiling.orientation` to match their monitor's `work_area` across reparent/move/adopt/drain, aspect-ratio-changing `sync_monitors` updates, and `reload-config` transitions to `'auto'`.
  - `get_stub_workspace(monitor)`: (1) `prev_visible_workspace` if invisible, on monitor, not force-assigned; (2) MRU workspace on monitor; (3) first existing empty, invisible, non-force-assigned, non-focused workspace in natural `LogicalWorkspaceName` order (preferring one that is not its donor monitor's `prev_visible_workspace`), moved without disturbing `global_focus`; (4) first positive integer `"1", "2", ...` that is unused, non-persistent, AND not in `workspace-to-monitor-force-assignment`. *(Intentional §1.3 divergence: reuses empty persistent workspaces instead of inventing `"10"` when a monitor's only workspace is moved away.)*
  - Startup focuses each monitor's minimum `LogicalWorkspaceName` before `smart_layout_at_startup` (`root.children.len() <= 3` → `Tiles`, else `Accordion`).
  - **Proactive `closed_windows_cache: Option<WorldState>`:** Before removing any window on disappearance, snapshot `world.clone()` (unless already cached); clear on every tree-mutating command (`should_reset_closed_windows_cache`) or user drag/resize. Reappearing `WindowId`s match against the cache to restore exact tree, weights, and MRU across screen locks, Fast User Switching, and sleep blackouts.

---

## 4. Configuration Schema, Compatibility & 5-Profile Layering (`aero-config`)

### Desktop settings and pre-placement contract (AeroGrid extension)

The desktop editor is a separate executable; `--settings` forwards to it before
normal daemon startup. It has no web server or remote content, uses the system's appearance,
and operates with the user's existing permissions. Keep the UI out of CLI, core, config and
watchdog. Only a bounded nonblocking request leaves the Brain. The host owns launching,
reaping and coalescing editor requests, using the Darwin spawn path on macOS, preserving the
daemon's Windows manifest and using an ordinary user process for the editor. Internal editor
data stays local. Only the daemon resolves the active configuration, not a bridge message.
Read-only sessions reject edits; paused sessions may edit settings. Exclude editor windows
from tiling by process identity. Validate the candidate for every target before committing;
serialize writers and recheck source identity, path and hash under lock before atomic replace.
The first edit starts with the actual embedded defaults. Never overwrite a changed file or
silently convert a legacy AeroSpace file to an incompatible schema. Save and reload are
distinct: report persistence separately, require matching accepted content for a reload
acknowledgement, and leave the draft recoverable on errors. Watcher reloads remain idempotent.

`workspace-labels` is an optional table keyed by exact workspace name. Labels affect display
only (`[M] Music`); commands, bindings, rules, monitor assignment and empty-workspace detection
always use `M`. Names and shortcuts are independent. Preserve the existing root-layout versus
focused-parent placement semantics. Resolve keyboard mappings per mode and platform.

`workspace-default-monitor` merges exact workspace keys across overlays; an empty
string masks an inherited default. Values are literal backend output IDs (up to
512 UTF-8 bytes, no control characters), never indices or regexes. On GNOME use
the unique named output instead of the bridge ordinal. Ignore synthetic, ambiguous
and missing outputs. These identify OS outputs, not guaranteed hardware serials.
Any configured force assignment takes precedence, even while unresolved.
Resolve from the accepted topology at startup, reload and hotplug. Apply when a
workspace is created or its resolved preference changes, including reconnection.
Track both the exact ID and live monitor key. Unchanged targets preserve manual
moves across refresh, reload and reorder unless the manually chosen output is lost.
Automatic and disconnected defaults use normal placement; preferences alone
do not create or retain a workspace. Exclude resolved defaults from cross-screen
stub borrowing. Keep monitor updates separate from editor activation: coalesce
the latest list with a watch channel, release the borrow before I/O, and retry
atomic publication in the private session on failure.

App actions carry a daemon-issued live window token, not a PID, name, path, shell fragment or
configuration text. Reject stale selections, missing app IDs and unauthorized bridge senders.
An action can only present an editor: changing the file requires a separate explicit local
user gesture. Keep PID, config path and app metadata out of bridge snapshots. Retain native
tray authorization, overflow access, recovery and quit. Missing icons never identify a rule.

**macOS inline editor (#345).** The status button anchors an AppKit popover. Selecting an
icon only presents local controls. Manage app rules uses `AppSettings(token)`. Only a separate
explicit toggle or destination choice may send a `#[serde(skip)]` local edit, never a bridge
or CLI message. Reject on any other profile, stale representative token or originating
workspace, unavailable ID, invalid destination, lock/sleep, shutdown, read-only, or changed
source. Bind the daemon-local one-shot authorization to the request ID, app identity,
workspace, session, accepted path, revision and generation. Keep accepted editor revision
across pause. Revoke on identity, revision and lifecycle changes and check at the guarded
atomic persistence boundary, not just when enqueueing. Never delay restoration for a writer.

Serialize host admission for Settings startup, open sessions and a single bounded inline
write. Reject conflicting edits immediately rather than queuing behind an open session.
Run the shared Settings transformation and locked writer off-Brain. Compare the source and
candidate across all five profiles including masks and protected callbacks; reject ambiguous
changes and migration needs. Persist terminal feedback in local snapshots keyed by token
and request, with a UI deadline for dropped submissions. A successful replacement is not
reload confirmation: request manual reload even when paused and match accepted path and
content hash (including watcher-first completion); show unconfirmed otherwise.

Use main-thread retained native targets with non-reused generation tags and disjoint icon
and workspace hit regions. Validate the anchor and loaded content before presenting. Never
hold Rust borrows over AppKit calls. Suppress both scheduling and delivery of stale pointer
focus probes across presentation generations. Clear suppression and invalidate targets on
failed presentation, dismissal, lock, sleep and teardown. Focus the first enabled control,
restore keyboard focus by semantic identity on updates and collapse, support nested Escape,
VoiceOver names and keyboard-accessible overflow and empty workspaces. Keep mode escape,
health warnings, recovery, verified TCC reset and graceful quit available.

Live Settings opens **App rules** directly to the two-pane **Active windows** browser. **Saved rules** below it lists app defaults, exact title preferences and literal title callbacks in the browser's format, including closed apps. Complex callbacks stay hidden. Deletion requires confirmation against the unchanged draft; removing a literal title callback targets only its original entry. Live Settings has no separate defaults screen. Use Edit TOML for closed apps and case-sensitive exact-title edits. Only the active browser requests window data. The browser polls `list-windows --all` over IPC one second after each response while visible, with one request in flight. Keep the last successful list during refresh and on transient errors. Select by window ID, not title or app ID. Selecting another window clears Match Title and its edited text. Load Workspace and Floating from the selected app's effective launch rule, not its current workspace. Preserve drafts on refresh while the window and saved app rule remain unchanged. Unchecked saves an ordinary app preference. Checked appends a shared `on-window-detected` callback matching the app ID and a literal, escaped, case-insensitive title (Contains, Equals or Starts with). Preview with the same matcher. Preserve callback order and warn about earlier stops; reject active array overrides rather than save a hidden callback. Do not log titles. This is separate from the exact, case-sensitive launch preferences below.

`[window-launch."<app-id>"."<exact title>"]` is a shared opt-in table. Match both nonblank, control-free keys literally and case-sensitively, preserving spaces. Require `layout = "default" | "tiling" | "floating"`; optional `workspace` uses app-launch validation. Merge OS layers by pair, replacing the entire pair. Settings writes a shared entry, removing only same-pair overlays. Explicit default/current is not deletion. Show running windows separately from saved exact-title rules. Do not store observed titles unless selected, and never build shell commands from them.

Resolve once at initial adoption or creation with the then-available title. Untitled windows fall back to ordinary app placement, never replay placement on late title changes. Exact pairs replace both app fields: default means classifier layout, absent workspace means ordinary current placement. Same exclusions as app rules except classifier-confirmed otherwise tileable KDE Steam Friends and extension windows can be explicitly targeted via `WindowCreationInfo.is_rule_float` (false by default); never relax exclusions for other floating, fixed, transient or modal windows. Exact entries suppress matching simple app placement callbacks and equivalent simple anchored literal app-and-title placement callbacks only, retaining callback order and stop barriers for detection and manual replay. Do not rewrite custom callbacks.

`[app-launch."<app-id>"]` is a shared opt-in exact-match table with optional
`floating = true` and `workspace = "M"` for eligible unseen top-level windows (both during
initial startup adoption/discovery and on live interactive window creation). No embedded
command construction. This is initial placement, **not** reordering or speculatively executing
`on-window-detected`: when an `[app-launch."<app-id>"]` entry exists, it overrides simple
`if.app-id`-only `[[on-window-detected]]` callbacks (unconditional `layout floating` and/or
direct `move-node-to-workspace <ws>` with no `os` filter or additional matchers) during both
window detection and `run-callback on-window-detected`, while preserving
`check-further-callbacks` stop-barrier semantics so later callbacks are not unblocked.
Complex/custom callbacks (including broader title patterns or compound commands) remain active,
still run once in order against the resulting snapshot, and may override initial placement.
Surface that precedence to the user. Without `[app-launch]` or `[window-launch]`, callback semantics are unchanged. Do not apply quick preferences on reload,
`Recover Windows`, `enable on`, reconnect snapshots for already-tracked handles, or
lock-screen/`closed_windows_cache` restoration, and never reinterpret native fullscreen,
minimized, macOS `Cmd+H` hidden (`WindowCreationInfo.is_app_hidden`), ignored, transient, or
default-floating windows as eligible targets except the classifier-confirmed soft preferences for exact pairs above. (On Windows, tray-restored `EVENT_OBJECT_SHOW`
windows without a prior `EVENT_OBJECT_CREATE` emit `WindowDiscovered`, matching
`on-window-detected` parity.) Initial discovery must remain distinguishable from an interactive
launch for focus-following: resolve placement before the first layout emission, through normal
world insertion, focus, echo and WAL paths. Never issue a direct OS geometry operation from the
editor. Never persist an inferred app ID. Follow the destination only on the first eligible
interactive window of a freshly launched application after startup. Remember observed process
lifetimes across last-window closure when available. Adoption, restoration, duplicate events,
background/hidden windows, subsequent windows and reloads never initiate this workspace switch.
Use normal focus paths
after insertion, before callbacks and first layout; preserve later callback overrides.

### 4.1 Discovery, Empty-File vs. Default-Config Semantics & Auto-Reload

An explicit path wins. Search the AeroGrid home and platform config locations first, then the corresponding legacy AeroSpace locations only if neither native file exists. Multiple files within the selected pair are ambiguous. Never rewrite existing configs.

1. `--config-path <path>` (must exist; fatal if missing).
2. Otherwise probe: macOS & Linux (`~/.aerogrid.toml` and `${XDG_CONFIG_HOME:-~/.config}/aerogrid/aerogrid.toml`); Windows (`%USERPROFILE%\.aerogrid.toml` and `%APPDATA%\aerogrid\aerogrid.toml`).
3. Resolution: `0` found → embedded `default-config.toml` (`v2`, 31 persistent workspaces, `move-mouse monitor-lazy-center`, full bindings); `1` found → legacy `.aerospace.toml` / `aerospace.toml` (or symlink targeting one) parses standalone against `Config::default()` (`v1` + deprecation warning, `modes = {}`, `persistent-workspaces = []`), whereas native AeroGrid config files (`.aerogrid.toml` / `aerogrid.toml` / non-`aerospace.toml` explicit paths) merge on top of embedded `default-config.toml` (`default_base → default_overlays(profile) → user_base → user_overlays(profile)`, omitting `config-version` defaults to `2`); `>= 2` found → **fatal ambiguous config error** (`prevent_reload = true`).
4. **`auto-reload-config = true`:** `notify` watches the **parent directory** (handles Vim/VSCode atomic save-via-rename) with a **200 ms** debounce.

### 4.2 Full Verbatim Upstream `config-version = 1 | 2` Parity (All 26 Root Keys)
All **26** upstream root keys are supported verbatim with exact non-empty-table validation:
- `config-version = 1 | 2` (file-global; forbidden inside `[os.*]`; `v1` auto-derives `persistent-workspaces` **after** merging each target OS profile).
- Lifecycle/hooks: `after-startup-command`, `after-login-command` (deprecated; only `[]` valid), `on-focus-changed`, `on-focused-monitor-changed`, `on-mode-changed`, `exec-on-workspace-change` (direct `argv`, no shell).
- Tree/layout: `enable-normalization-flatten-containers` (cross-field error if `true` with any `split` binding), `enable-normalization-opposite-orientation-for-nested-containers`, `default-root-container-layout` (`tiles`|`accordion`|legacy `list`), `default-root-container-orientation` (`horizontal`|`vertical`|`auto`), `default-accordion-orientation` (`auto`|`horizontal`|`vertical`|`inherit`, default `'auto'`), `accordion-padding` (`30`), `gaps.{inner,outer}.*` (`DynamicConfigValue<i32>`, regex rules resolve via first matching sorted monitor).
- Deprecated compatibility keys: `non-empty-workspaces-root-containers-layout-on-startup` (`'smart'` accepted silently with zero errors/warnings; others error), `indent-for-nested-containers-with-the-same-orientation` (deprecation error).
- Behavior: `start-at-login`, `auto-reload-config`, `focus-follows-mouse.enabled`, `persistent-workspaces`, `workspace-to-monitor-force-assignment` (`main`, `secondary` [iff `monitors == 2`], 1-based index, case-insensitive regex).
- macOS-specific keys: `automatically-unhide-macos-hidden-apps`, `experimental-native-tabs` (runtime change emits restart warning and keeps startup value; non-default values on Linux/Windows emit non-fatal warnings).
- **Non-empty tables:** Reject `{}` on `[gaps]`, `[gaps.inner]`, `[gaps.outer]`, `[exec]`, `[key-mapping]`, `[focus-follows-mouse]`, `[mode.<name>]`, `[[on-window-detected]]`, legacy `if = {}` (allowing `mode.main.binding = {}`).
- **`[exec]` exact rules:** `inherit-env-vars` (`true`), `env-vars` (`PWD` forbidden; `${VAR}` allows unmutated inherited env + self-reference to original inherited value, **forbidding** cross-reference to other keys in `env-vars`). On macOS, prepend `/opt/homebrew/bin:/opt/homebrew/sbin` whenever *both* `exec.inherit-env-vars` and `exec.env-vars` are omitted (even if `exec.shell` is set). `exec.shell = [...]` (used strictly by `exec-and-forget`, which bypasses the shell lexer verbatim) defaults to `['/bin/bash', '-c']` (fallback `/bin/sh`) on Unix and auto-resolves `pwsh.exe -NoProfile -NonInteractive -Command` → `powershell.exe -NoProfile -NonInteractive -Command` (or explicit `cmd.exe /C`) on Windows (warning if `inherit-env-vars = false` omits `SYSTEMROOT`/`COMSPEC`/`WINDIR`/`PATHEXT`).
- **`[[on-window-detected]]`:** Supports modern `if = "test ..."` (`allow_exec_and_forget = false, allow_eval = false`) and legacy table matchers (`app-id`, `workspace`, `app-name-regex-substring`, `window-title-regex-substring`, `during-aerospace-startup`). Omitting `if` errors unless `check-further-callbacks = true`; any parse error discards that entire entry; linear-time Rust `regex`.

### 4.3 Opt-In 5-Profile `[os.*]` Layering, Sequential `unbind`, Dual Keymaps & Extension Catalog
- **5 Synthesized Validation Profiles (Validated on Every OS):**
  `macos` (`base → [os.macos]`), `linux/x11` (`base → [os.linux] → [os.linux.x11]`), `linux/gnome` (`base → [os.linux] → [os.linux.wayland] → [os.linux.gnome]`), `linux/kde` (`base → [os.linux] → [os.linux.wayland] → [os.linux.kde]`), `windows` (`base → [os.windows]`).
  - **Active-Backend Selection Rule:** On Linux, `[os.linux.x11]` vs `[os.linux.wayland]` + `[os.linux.gnome]`/`[os.linux.kde]` selects strictly by **active backend** (so GNOME-on-X11 and Plasma-on-X11 load `[os.linux.gnome]`/`[os.linux.kde]`, matching runtime `BackendCapabilities`!).
  - Any root key (except `config-version`) may be overridden inside any `[os.*]` or nested backend overlay. Cross-field checks (`main` mode present, `flatten + split`, `BackendCapabilities` warnings) run on each final synthesized profile.
- **Preserving `key = []` Grab-and-Swallow, Merged-Default `key = ""` Clear & Sequential `unbind` (Fixes Alias Collisions!):**
  - `cmd-h = []` ALWAYS means `Shell.empty` (grab & swallow). `mode.<name>.unbind` is **forbidden at top-level** (strictly allowed inside `[os.*]` overlays only).
  - In merged-defaults mode (`ParseOptions::merge_defaults = true`, used for native `.aerogrid.toml` / `aerogrid.toml`), exact empty string `key = ""` inside `[mode.<name>.binding]` clears/unbinds the inherited default binding for `key` (pass-through, silently ignoring profiles where `key` is already unbound, while still validating key syntax and rejecting same-layer clear+bind collisions as redeclaration errors). `key = []`, `key = " "`, and `key = [""]` remain `Shell.empty` (grab & swallow). Top-level `mode.<m>.binding = {}` leaves inherited defaults intact without emitting an `[os.*]` overlay warning.
  - For each overlay layer applied sequentially (`prev → overlay`):
    1. If `overlay.mode.<m>.unbind = '*'` (or `clear-bindings = true`), wipe all inherited bindings for mode `<m>`. (Empty overlay `binding = {}` without `unbind = '*'` emits a warning so users don't expect it to wipe inherited keys.)
    2. First remove any raw key notation listed in `overlay.mode.<m>.unbind` that exists verbatim in `prev` (**before** applying `overlay`'s new `modifier-aliases`, preventing false `cmd-h` vs `mod-h` duplicate-key collisions when switching `mod = 'super'`!).
    3. Merge `[key-mapping]` (`preset`, `key-notation-to-key-code`, `modifier-aliases` — aliases apply strictly to modifier segments `parts[..len-1]`, never key segments) and resolve surviving keys using the profile's native key identity (`logical_key` on Linux unless `use-physical-preset = true`; `ansi_physical_key` on macOS/Windows).
    4. Remove any remaining `overlay.mode.<m>.unbind` entries by resolved key (warning if an unbind matches nothing or unbinds+rebinds the same key in one layer).
    5. Apply `overlay.mode.<m>.binding` by resolved key, replacing any colliding entry and adopting the overlay's `descriptionWithKeyNotation` (keeping `"cmd"` canonical display on macOS/`v1`).
- **Dual Key Representation (`CompiledKeymap`):** Every binding carries both `logical_key: LogicalKey` (pre-preset, used by Linux X11/GNOME/KDE via live XKB Group-0 keysyms; warns if `key-notation-to-key-code` is set on Linux while `use-physical-preset = false`) and `ansi_physical_key: PhysicalKey` (post-preset incl. `PhysicalKey::IsoSection`, used by macOS Carbon & Windows Set-1 scan codes).
- **Complete Cross-Platform Extension Key & `%{app-id}` Catalog:**

| Extension Key | Scope | Type / Default | Purpose |
|---|---|---|---|
| `[ipc] require-session-token` | Global | `Bool` (`false`) | Requires 256-bit `0600` session token in `v2` handshake; hard-rejects `v1` & `--compat-tmp-socket`. |
| `[key-mapping.modifier-aliases]` | Global / `[os.*]` | `Table<String, String>` (`{}`) | Logical modifier aliases (`mod = 'alt'`, `hyper = 'ctrl-alt-shift-super'`). |
| `[exec] shell` | Global / `[os.*]` | `[String]` (OS default) | Shell argv for `exec-and-forget`. |
| `[[on-window-detected]] os` | Global | `String \| [String]` | Restricts rule to `'macos' \| 'linux' \| 'windows'` alongside modern `if = "test ..."` or legacy `if = { ... }`. |
| `[os.<p>.mode.<m>] unbind` | `[os.*]` only | `'*' \| [String]` | Explicit pass-through unbind of inherited base bindings. |
| `[os.linux.key-mapping] use-physical-preset` | Linux | `Bool` (`false`) | Opt-in physical keycode matching instead of XKB Group-0 logical keysyms. |
| `[os.linux.kde] modal-overlay` | KDE Plasma 6 | `Bool` (`true`) | Frameless QML focus-capture OSD for bare single-key modal modes. |
| `[os.windows] hide-strategy` | Windows | `'cloak' \| 'minimize' \| 'hide'` (`'cloak'`) | Virtual workspace hiding strategy (with build-gated automatic fallback). |
| `[os.windows] hotkey-backend` | Windows | `'low-level-hook' \| 'register-hotkey'` | Degraded `RegisterHotKey` fallback for locked-down corporate hosts. |
| `[os.windows] mask-key-vk` | Windows | `u8` (`0xE8`) | Unassigned VK injected on suppressed `Win`/`Alt` chords. |

- **Per-OS `%{app-id}` & Cross-OS `FormatVar`s:** `%{app-id}` (`%{app-bundle-id}` alias) resolves to: **macOS** `CFBundleIdentifier` (`org.mozilla.firefox`), **Linux Wayland** `xdg_toplevel.app_id` / `.desktop` stem (`org.mozilla.firefox` or `firefox`), **Linux X11** `WM_CLASS` class (`firefox`), **Windows** AppUserModelID for UWP/Packaged apps or lowercase executable stem (`firefox`) for classic Win32 apps. Additional `FormatVar`s: `%{os}`, `%{during-startup}`, `%{x11-wm-class}`, `%{x11-wm-instance}`, `%{x11-window-role}`, `%{wayland-app-id}`, `%{win32-exe-name}`, `%{win32-class-name}`, `%{win32-aumid}`, `%{macos-ax-subrole}`.

### 4.4 Diagnostics & Reload Semantics
Non-fail-fast accumulation (`ConfigBacktrace` + `file:line:col` + Levenshtein ≤ 2). Exact upstream `reload-config` stream polarity: **parse errors → `stdout`**, **warnings → `stderr`** (`--warnings-as-errors` moves warnings to `stdout`); fatal syntax/IO/ambiguity errors set `prevent_reload = true`; non-fatal semantic errors apply valid fields while exiting `2`.

---

## 5. CLI, Embedded Shell, Formatting & Hardened IPC (`aero-cli-args`, `aero-ipc`, `aero-cli`)

### 5.1 Complete Command Inventory & Exact Embedded Shell Grammar
All **45 upstream commands** (+ aliases `move-through`, `move-workspace-to-display`), **1 runtime layout command** (`gaps`), plus **2 operational commands** (`recover-windows`, `install-bridge`):
- **Tree & Layout (11):** `focus`, `focus-back-and-forth`, `move`, `join-with`, `split`, `swap`, `layout`, `resize`, `gaps (all|inner|inner-horizontal|inner-vertical|outer) [+|-]<number>` *(by default, `alt-shift-minus` and `alt-shift-equal` adjust inner gaps by −5 and +5; adding `ctrl` adjusts only outer padding by the same steps; use `gaps all +/-5` to adjust both; adjusts each matching axis independently, clamped to `[0, 256]` — negative TOML values normalize to `0`, TOML values `> 256` snap to `256` on first runtime adjustment, and relative offsets between axes are not preserved once an axis saturates at `0` or `256` — repeatable on hold, preserved across topology changes/reconnects, reset on `reload-config`; `config --get gaps` continues to report static TOML config values)*, `balance-sizes`, `flatten-workspace-tree`.
- **Workspace & Monitor (7):** `workspace`, `workspace-back-and-forth`, `summon-workspace`, `move-node-to-workspace`, `focus-monitor`, `move-node-to-monitor`, `move-workspace-to-monitor`.
- **Window & Input (7):** `fullscreen`, `close`, `close-all-windows-but-current`, `move-mouse`, `macos-native-fullscreen` *(alias `native-fullscreen`)*, `macos-native-minimize` *(alias `native-minimize`)*, `volume [--no-gui]` *(capability-gated via `VOLUME_CONTROL`)*.
- **Inspection & Formatting (8):** `list-windows` *(supports `--app-id` alias)*, `list-workspaces`, `list-monitors`, `list-apps`, `list-modes` *(`--json`: `[{"mode-id": "..."}]`)*, `list-exec-env-vars`, `config`, `debug-windows`.
- **Control, Scripting & Events (13):** `mode`, `enable`, `reload-config`, `subscribe`, `eval`, `test`, `test-not`, `true`, `false`, `echo`, `run-callback`, `trigger-binding`, `exec-and-forget` *(config-only)*.
- **Operations (2):** `recover-windows`, `install-bridge (gnome|kde) [--resolve-conflicts]`.

#### Exact Upstream Shell, Stdin, `enable off` & Parser Limits
- **Shell grammar:** `Seq = Or (";" Or?)*`, `Or = And ("||" And)*`, `And = Pipe ("&&" Pipe)*`, **`Pipe = "(" Seq ")" | Cmd ("|" Cmd)*`** (subshells not pipeable; `;` required between newline-separated commands; whitespace around `'...'`/`"..."` quotes; `#` comments; `\` line continuation; `~=` carve-out; `pipefail` exit code; `refresh_model` after every `.cmd`).
- **Safety Caps:** Max AST depth **`64`**, max recursive `trigger-binding`/`eval`/hook depth **`16`**, max commands/transaction **`1024`**.
- **Target Precedence & Exit Codes:** `--window-id` > `--workspace` > `AEROGRID_WINDOW_ID` > `AEROGRID_WORKSPACE` > `globalFocus`. Exit codes: `0` = success/true, `1` = false (`test`/`test-not`/`false`), **`2` = all errors**.
- **Stdin Matrix:** Max **1000 lines**; relative `workspace`/`move-node-to-workspace` require `--stdin` or `--no-stdin` when piped; `eval` supports `--stdin` only (no implicit-stdin error).
- **`enable off` / `enable on`:** `enable off` sets `active_mode = None` (ungrabs all hotkeys, fires `mode-changed`/`on-mode-changed`), unhides/lays out all workspaces, prunes WAL, and rejects all RPC except `enable` and `subscribe`. `enable on` snapshots `last_floating_size` and activates `main`.
- **`--read-only` Strict Allowlist:** ONLY `list-windows`, `list-workspaces`, `list-monitors`, `list-apps`, `list-modes`, `subscribe`, and `config` (redacting `[exec.env-vars]`). Explicitly forbids `list-exec-env-vars`, `trigger-binding`, `run-callback`, `reload-config`, `eval`, and all state mutations.

### 5.2 Hardened IPC Transport, Mutual Auth & `v1`/`v2` Protocol

| OS | Transport | Default Endpoint | Auth, Anti-Squatting & Path Hardening |
|---|---|---|---|
| **macOS** | `AF_UNIX` `SOCK_STREAM` | `<pw_dir>/.local/state/aerogrid/s.sock` (via thread-safe `getpwuid_r(geteuid())` — immune to 72h `dirhelper` purge & env scrubbing). If path `> 103` bytes, fallback to **`confstr(_CS_DARWIN_USER_CACHE_DIR)` + `aerogrid/s.sock`** (~64 bytes, `0700`, **not** purged by `dirhelper`'s `/T/` sweep!). | For long `AEROGRID_SOCKET` overrides (`> 103` bytes), `fchdir(dir_fd)` + relative bind/connect is permitted **strictly while single-threaded at process startup** (else `ENAMETOOLONG` — Darwin has no `bindat(2)`!). `O_NOFOLLOW` on `0700` leaf dir only (avoids `/var` `ELOOP`); `fstat(uid == euid, mode & 0o077 == 0)`; `flock(s.lock)` before `unlinkat`; **`fchmodat(dir_fd, "s.sock", 0o600, AT_SYMLINK_NOFOLLOW)`** (`fchmod` returns `EINVAL` on macOS sockets); **mutual `getpeereid` / `LOCAL_PEERPID`**. Opt-in `--compat-tmp-socket`. |
| **Linux** | `AF_UNIX` `SOCK_STREAM` | `$XDG_RUNTIME_DIR/aerogrid/aerogrid.sock` → probe `/run/user/<euid>` (`0700` owned by `euid`) → fallback `${XDG_STATE_HOME:-$HOME/.local/state}/aerogrid/aerogrid.sock` (zero `/tmp` DoS). | Same leaf `O_NOFOLLOW` + `fstat` + `flock` + `0600` sequence + **mutual `SO_PEERCRED`** (`uid == euid`). |
| **Windows** | **Named Pipes** (`tokio::net::windows::named_pipe`) | `\\.\pipe\aerogrid-<user-sid>-s<session-id>` | **Two-stage factory:** Instance #0 uses `first_pipe_instance(true)`; instances #1..N in the eager accept loop MUST use **`first_pipe_instance(false)`**. Every instance sets `bInheritHandle = FALSE`, `reject_remote_clients(true)`, SDDL `D:(A;;GA;;;<USER_SID>)S:(ML;;NW;;;ME)`. **Strict Auth Sequence (Fixes `1368`/`1346`/Tokio Poisoning!):** (1) CLI connects with `SECURITY_SQOS_PRESENT \| SECURITY_IDENTIFICATION` and verifies pipe owner SID via **`GetSecurityInfo(handle, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION)`** BEFORE writing anything; (2) Server **reads the 4-byte LE version first** (`read_exact`, mandatory before `ImpersonateNamedPipeClient` or Windows fails `1368`!), then calls a **non-`async` function** `verify_pipe_client(handle)` wrapping `ImpersonateNamedPipeClient` in a `!Send` RAII `RevertGuard` (calling `RevertToSelf()`, aborting process if `RevertToSelf()` returns `FALSE`!) + **`OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, /* OpenAsSelf = */ TRUE)`** + `GetNamedPipeClientSessionId`, asserting `TokenUser == self_sid`, `session == self_session`, `client_il >= Medium (0x2000)`. |

- **`AEROGRID_SOCKET` Validation:** On Windows, reject any override not strictly starting with `\\.\pipe\` or containing `..` (blocks SMB/Net-NTLMv2 leak). On Unix, CLI enforces mutual peer UID verification before sending tokens or commands.
- **Wire Protocol (`v1` Upstream Parity + `v2` Negotiated):**
  - 4-byte `u32` LE version handshake; hard-reject `client_ver < 2` and `--compat-tmp-socket` whenever `[ipc] require-session-token = true` (`<runtime_dir>/session.token` `0600`). CLI auto-reconnects as `v1` if an upstream server replies `1` and closes.
  - Framing: `[len: u32 LE][UTF-8 JSON]`; hard caps **`MAX_REQUEST_FRAME = 1 MiB`**, **`MAX_RESPONSE_FRAME = 16 MiB`**, max 64 RPC / 128 subscribers, **5 s read AND 5 s write timeouts**.
  - `ServerAnswer.data`, `lagged`, and `v2`-only events strictly gated on `negotiated_version >= 2`; double-optional `windowId`/`workspace` + `v1` missing-key warning preserved.
  - `subscribe`: `send_initial = true` default (`--no-send-initial`), initial `focused-workspace-changed` has `prevWorkspace == workspace`, skips `window-detected`/`binding-triggered`, sorted keys, runs even during `enable off`, backed by per-subscriber **`Arc<Mutex<RingBuf<ServerEvent, 256>>> + tokio::sync::Notify`** (truly drops oldest on overflow).

---

### 5.3 Local agent tools

The CLI launches only a canonical sibling with inherited stdio: the daemon
executable on Unix (`AeroGridDaemon` in the app), or `aerogrid-settings.exe`
on Windows (always `uiAccess=false`, including the UIAccess MSI). The shared
`aero-daemon` library handles this mode before starting any UI, runtime, locks
or backend. No PATH search, network listener, shell wrapper or IPC change.
`agent` makes one JSON call; `mcp` accepts sequential newline-delimited MCP
requests with bounded frames, ping and tools. Support 2026-07-28 discovery
and per-request metadata, plus 2025-11-25 and earlier initialized sessions.
Notifications never execute tools. Returned titles and TOML are untrusted data.

An exhaustive command policy gates listing **and** invocation. Five object
lists, catalog, embedded defaults and offline validation are public. Control
permits desktop changes (including closing windows and triggering existing
hooks). Config read permits effective queries and local source access. Config
write implies read and allows reload; it grants code execution through hooks,
including auto-reload, independently of daemon read-only mode. Sensitive
access implies control and read because eval, callbacks and bindings can
invoke other commands; it also exposes environment variables. Streaming,
recovery and bridge installation stay CLI-only; exec-and-forget is config-only.
Use parsed argv with explicit stdin and targets, normal IPC peer checks,
token discovery and timeouts. Fail closed on token lookup errors other than
absence; require a token when explicitly configured. Require IPC v2 even without a token to prevent
v1 fallback replaying an ambiguous mutation.

Use JSON-only custom list formats (64 tokens maximum, 4096 bytes of list
arguments) to prevent multiplying literal text and alignment by row count.
Cap input at 1 MiB, serialized MCP output at 16 MiB, TOML at 128 KiB and
expanded key paths and diagnostic estimates at 512 KiB each.
Only the launcher may specify the local config path. Use normal discovery
otherwise. Require bounded regular files, no final symlinks or legacy writes.
Bind edits to the source path, resolved destination, existence and content.
Validate all profiles with no inherited environment and reject any errors
before using the Settings writer's lock, stale checks and atomic replacement.
Persisting does not explicitly reload. See [agent usage](docs/agents.md).

## 6. Platform Boundary (`aero-platform`), 2-Lane Brain Actor & Dual Echo FSMs (`aero-daemon`)

### 6.1 `PlatformBackend` Trait, `BackendCapabilities` & `PlatformError`

For X11, the native lifetime token identifies a recovery/visibility epoch within
an adoption. `X11Minimized { handle, previous, lifetime, at }` is causal evidence
of an ownership handoff, not destruction or viewability. Both client and RPC
minimizes produce it, including successful repeats; emit before the RPC result,
after releasing the server grab. A timed-out RPC cannot suppress this evidence.
Carry the existing epoch on shows, hides, focus and native RPCs; no reverse
acknowledgement is needed.

X11 lifetime evidence (§10.2) travels with creation, destruction and native
viewability events. `dispatch_show_with_lifetimes`, `dispatch_hide_with_focus_lifetime`,
`close_with_lifetime` and `set_native_state_with_lifetime` carry the originating marker through
the coordinator. Other backends delegate to their existing methods. A stale
receipt cannot clear a newer lifetime's pending show or recovery entry.

```rust
bitflags! {
    pub struct BackendCapabilities: u32 {
        const MODAL_SINGLE_KEYS       = 1 << 0;
        const MODAL_SWALLOWS_UNBOUND  = 1 << 1; // GNOME Main.pushModal swallows unbound keys
        const DYNAMIC_HOTKEY_RELOAD   = 1 << 2;
        const POINTER_WARP            = 1 << 3;
        const POINTER_QUERY           = 1 << 4; // list-* --mouse & move-mouse *-lazy-center
        const FOCUS_FOLLOWS_MOUSE     = 1 << 5;
        const ASYNC_CONFIGURE         = 1 << 6;
        const NATIVE_FULLSCREEN       = 1 << 7; // OFF on Windows
        const NATIVE_MINIMIZE         = 1 << 8;
        const WORKSPACE_CLEAN_UNMAP   = 1 << 9;
        const VOLUME_CONTROL          = 1 << 10; // macOS AudioToolbox / Linux PipeWire-Pulse / Win32 CoreAudio
        const LOGIN_ITEM              = 1 << 11; // macOS SMAppService / Linux systemd / Windows logon task
        const TRAY_ICON               = 1 << 12; // macOS NSStatusBar / Linux PanelMenu & direct zbus SNI / Win32 tray
    }
}
```

#### Canonical 5-Profile `BackendCapabilities` Matrix

| Capability Bit | `macos` | `linux/x11` | `linux/gnome` | `linux/kde` | `windows` | Notes |
|---|---|---|---|---|---|---|
| `MODAL_SINGLE_KEYS` | Yes | Yes | Yes | Yes *(configurable)* | Yes | KDE uses `[os.linux.kde] modal-overlay = true` |
| `MODAL_SWALLOWS_UNBOUND` | No | No | Yes | No | No | GNOME `Main.pushModal` swallows unbound keys in modal modes |
| `DYNAMIC_HOTKEY_RELOAD` | Yes | Yes | Yes | Yes | Yes | Runtime hotkey rebind without daemon restart |
| `POINTER_WARP` | Yes | Yes | Yes | No | Yes | GNOME uses Clutter virtual pointer; KWin Wayland lacks warp |
| `POINTER_QUERY` | Yes | Yes | Yes | No | Yes | Used by `list-* --mouse` and `move-mouse *-lazy-center` |
| `FOCUS_FOLLOWS_MOUSE` | Yes | Yes | No | No | Yes | Wayland forbids global pointer tracking outside surfaces |
| `ASYNC_CONFIGURE` | No | No | Yes | Yes | Yes | Wayland async configure & Win32 `SWP_ASYNCWINDOWPOS`/cross-DPI |
| `NATIVE_FULLSCREEN` | Yes | Yes | Yes | Yes | No | Windows lacks a dedicated OS-level fullscreen Space/protocol |
| `NATIVE_MINIMIZE` | Yes | Yes | Yes | Yes | Yes | Supported across all 5 backends |
| `WORKSPACE_CLEAN_UNMAP` | No | Yes | Yes | Yes | Yes | macOS corner-park leaves 1px edge bleed; others unmap/minimize/cloak cleanly |
| `VOLUME_CONTROL` | Yes | Yes | Yes | Yes | Yes | AudioToolbox / PipeWire-Pulse / CoreAudio |

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PlatformError {
    CapabilityUnsupported(Cow<'static, str>),
    AccessDenied,
    BridgeDisconnected,
    Timeout,
    WindowGone,
    WalFailed(String),
    OsError(String),
}

pub trait PlatformBackend: Send + Sync {
    fn capabilities(&self) -> BackendCapabilities;

    /// Pure zero-RPC corner-park coordinate planner (used by macOS to keep `WindowHideOp` and
    /// pre-hide WAL `RecoveryEntry.parked_corner_pos` identical, honoring Dock/adjacent-monitor
    /// avoidance and `us.zoom.xos` 0px corner offset). Returns `None` on non-corner-park backends.
    fn plan_corner_park_position(
        &self,
        _monitor: &MonitorInfo,
        _all_monitors: &[MonitorInfo],
        _window_size: Size,
        _app_id: &str,
        _park_shrank: bool,
    ) -> Option<Point> {
        None
    }

    /// Dispatched by the off-Brain `PlanCoordinator` in non-blocking stages:
    /// Stage A (Phases 1-2 Show/Move) -> [WAL Ack + <=16ms Arrival Barrier] ->
    /// Stage B (Phase 3 Hide + Phase 4 Focus [Focus-before-Unmap on X11]) ->
    /// Stage C (Phase 5 WarpPointer after target frame lands).
    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>);
    fn dispatch_hide_and_focus(&self, plan_id: u64, hides: Vec<WindowHideOp>, focus: Option<FocusOp>);
    fn dispatch_warp_pointer(&self, plan_id: u64, point: Point);

    /// All OS queries & non-layout controls execute off-Brain returning `PlatformEvent::RpcResult`.
    fn set_active_bindings_async(&self, token: CommandToken, mode: &str, keymap: Arc<CompiledKeymap>);
    // Foreground mode commands await acceptance. Defaults to set_active_bindings_async.
    fn set_foreground_bindings_async(&self, token: CommandToken, mode: &str, keymap: Arc<CompiledKeymap>);
    // Defaults to true without side effects. False vetoes superseded foreground success.
    fn finish_foreground_bindings(&self, token: CommandToken, commit: bool) -> bool;
    fn request_full_refresh(&self, epoch: u64);
    fn close_window_async(&self, token: CommandToken, handle: PlatformWindowHandle, quit_if_last: bool);
    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>);
    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle);
    fn query_pointer_position_async(&self, token: CommandToken);
    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp); // `step_bps: u16` (625 = 6.25% = 1/16th notch) + `show_gui: bool`
    fn set_login_item_async(&self, token: CommandToken, enabled: bool);
    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    );
    fn on_runtime_config_changed(&self, _cfg: RuntimeBackendConfig) {} // `automatically_unhide_macos_hidden_apps` + `focus_follows_mouse` + `use_physical_preset` + `wm_active` (`enabled && !read_only`) + `kde_modal_overlay`
    fn update_tray_state(&self, _state: TrayMenuState) {} // coalesced off-Brain tray snapshot (workspace, mode, enabled, warnings, focused_monitor_id, visible workspaces in monitor order)
    fn sync_ewmh_desktops(&self, _snapshot: WorkspaceDesktopSnapshot) {} // coalesced off-Brain EWMH desktop arrays (`_NET_NUMBER_OF_DESKTOPS`, `_NET_DESKTOP_NAMES`, `_NET_CURRENT_DESKTOP`, `_NET_WM_DESKTOP`, conditional `4 * N` `_NET_WORKAREA`)

    /// Synchronous bounded-timeout unhide/restore for clean shutdown ONLY (never in POSIX signal handlers!).
    fn restore_all_windows_blocking(&self, entries: &[RecoveryEntry], timeout: Duration) -> RestoreSummary;
}
```

### 6.2 2-Lane Brain Actor, Serialized `ShellTransaction` & Non-Blocking `PlanCoordinator`

Title-specific placement uses only the creation snapshot (§4); ordinary callback hydration is independent. No waiting for titles, pending placement records, retroactive moves, or placement on reload.

Accept `X11Minimized` only for the matching previous lifetime. Retire that
recovery epoch, clear its pending visibility/retry and geometry state, install
the successor and reduce native minimize without changing `WindowId`. Cancel
queued internal activations for that client, even on repeated minimizes. Admit
later X11 MapRequest/pager activations causally (backpressure outside grabs,
coalesce to one queued activation per live client), preserving enable/read-only
and lock guards at execution. The following RPC result reports command status;
it cannot replay a superseded placement. Shutdown and replacement retain their
existing standalone remap versus takeover distinction.
Never exceed the 256-entry external admission threshold for an activation.
At capacity retain a pending bit per live marked window, drain in `WindowId`
order as slots open, and invalidate stale queued epochs on minimize, disable
or destruction. A restore remains a pending show across plan supersession
until matching native viewability, another hide or lifetime retirement.

For marked X11 creations, bypass handle-only closed-window restoration. Stamp
ordinary, retry and disable plans before dispatch. Fence outstanding disk
writers under the rename mutex before the final journal read and lock release.
1. **2-Lane Scheduling (`aero-daemon` — Fixes Mid-Flight Suspended `Shell` AST Races!):**
   - **Lane 1 — Immediate OS Causal Queue (FIFO by ingestion seq):** `Shutdown`, `SessionLock/Unlock`, `BridgeReconnected` (atomic Wayland unlock/reconnect resync carrying live compositor handles + monitors), `MonitorTopologyChanged`, `WindowDestroyed`, `WindowFocused`, `WindowCreated` (carrying `is_xwayland: bool`), `WindowHandleRemapped`, `ApplyOutcome`, `RpcResult`, `UserDragStart/End` (carrying optional release `pointer: Option<Point>` for exact drop-target swap), `LeftMouseDown`, `LeftMouseUp`, urgent `TrayAction` (`Quit`, `ExitModeToMain`, `ToggleEnable(Off)`). Always reduces immediately (`< 0.5 ms`).
     **GNOME replay rollback (#145):** A failed current non-main replay publishes an in-process `GnomeBindingReplayFailed` with a one-shot permit. Lane 1 atomically claims it before exiting to main. The sender revokes it on lease retirement or after reserving a new live/replay binding slot, **before** making the replacement visible to the writer. Claim versus cancellation orders the rollback. No sink callback runs under the sender lock. Ordinary refresh and failed reservation preserve the permit; explicit user exit remains unconditional.
   - **Lane 2 — Serialized `ShellTransaction` Command Lane (FIFO, strictly 1 active `ShellTransaction` at a time):** `Hotkey`, `IPC` mutating/Shell requests, `auto-reload-config`, non-urgent `TrayAction` (`ReloadConfig`, `SwitchWorkspace`, `ToggleEnable(On)`), EWMH pager requests (`ExternalDesktopSwitchRequested`, `ExternalMoveWindowToDesktopRequested`, `ExternalCloseWindowRequested`, `ExternalActivateWindowRequested`, all strictly gated on `enabled && !read_only`, bounded to 256 queued entries, never unfreezing `SessionLocked`, and delivered non-blockingly via `try_send`), `on-window-detected` callbacks. *(Read-only `subscribe` and pure cached `list-*` queries bypass without blocking; explicit `--window-id`/`--workspace` targets execute directly on the resolved target without mutating `global_focus`; `start-at-login` syncs fire-and-forget off-Brain on startup and non-dry-run `reload-config` without suspending or failing reload.)*
   - **Coalesced Background Queue (drained when Lanes 1 & 2 are idle; `LeftMouseUp` flushes active drag's `bg_geometry` first):** `WindowGeometryObserved` (latest per `WindowId`), `PointerMoved` (latest-wins, carrying `PointerHit::{OsWindow, NonWindowUi, Unknown}`), `TitleChanged` (latest per `WindowId`), `FullRefreshRequested` (collapsed to 1).
2. **Suspended `ShellTransaction` Safety:**
   - When an AST command requires an async off-Brain RPC (`fetch_window_titles_async`, `debug-windows`, `reload-config` disk I/O, `volume`, `set_active_bindings_async`, `close_window_async` dispatch ack, `set_native_window_state_async`):
     1. Flush any already-accumulated `DesiredLayoutPlan` to `PlanCoordinator`.
     2. Hold a `tx_focus_guard` absorbing unsolicited OS `WindowFocused` events (never blocking explicit user click/drag or `WindowDestroyed`), anchor continuation targets by stable `WindowId`, attach a bounded `1.5 s` RPC deadline (cancelled immediately on `Shutdown`/`enable off`), and execute nested hooks (`on-focus-changed`/`on-mode-changed`) on the transaction's own continuation stack (within the depth-16 limit).
   - **`close` resolution:** `close_window_async` resolves upon OS close-action dispatch (or window-count + `terminate()` for `--quit-if-last-window`), never waiting 1.5 s for `WindowDestroyed`; `PendingClose` handles chained `focus`/`balance-sizes` immediately for both `;` and `&&`.
   - **Mode commit:** `active_mode` commits and `mode-changed`/`on-mode-changed` fire **only after** `set_foreground_bindings_async` succeeds (exit `2` on `ModalAck { ok: false }`). On GNOME, urgent exit supersedes a suspended modal command even from `main`: reassert the main registration without duplicate events or hooks. A superseded foreground success returns exit `2` without committing (#152).
     **Foreground completion (#153):** GNOME stages one tentative registration, separate from the committed replay map. Under the sender lock, `finish_foreground_bindings` promotes it only when Brain accepts its matching live success. Negative response, mismatched payload, deadline or cancellation discards the candidate and attempts one ordered corrective replay of committed bindings if admitted. A full writer defers correction until capacity returns (#161). A background registration supersedes the candidate even on rejection; submit tray-disable ungrab before cancellation so rollback cannot consume its last slot. Retire candidates on lease loss or admitted reconnect replay; first Hello also fences disconnected synthetic success even when replay is full. Ordinary refresh preserves the candidate. No wire change or blocking I/O.
   - **Title Hydration:** Backends eagerly fetch initial title off-Brain before `WindowCreated` + subscribe to live title updates. If initial title is empty/placeholder, window enters `TitleHydrationState::Unhydrated { detected_at }`; a title update within `500 ms` runs `[[on-window-detected]]` at most once strictly for un-fired title-referencing rules.
3. **Off-Brain Non-Blocking `PlanCoordinator` (Eliminates Per-PID Head-of-Line Blocking & WAL Deadlocks!):**
   - OS workers NEVER block on `wal_seq`. Instead, Tokio's `PlanCoordinator`:
     1. Enqueues `WalDelta(plan.wal_seq)` to the WAL writer and **immediately** dispatches Stage A (`dispatch_show_and_move`).
     2. Awaits `WalResult { seq, Result<(), io::Error> }` with bounded timeout (`50 ms` Unix / `250 ms` Windows) AND a bounded `<= 16 ms` Phase-1/2 arrival barrier (so fast incoming windows render before outgoing windows hide, while a hung incoming app never stalls hiding!).
     3. On WAL `Ok`: dispatches Stage B (`dispatch_hide_and_focus`), and dispatches Stage C (`dispatch_warp_pointer`) once the target window's Phase-2 `ApplyOutcome` lands (or times out).
     4. On WAL `Err` / timeout: **fail-safe without deadlocking** — aborts Stage B hides for that plan (never hiding windows without WAL coverage!), emits `ApplyOutcome::WalFailed` to Brain, and raises a persistent tray/CLI warning.
   - X11 layout plans are incremental. Carry still-required, unacknowledged hides into independently nonempty replacement plans, including focus or warp changes. Recompute identity and topology and gate again on WAL. A matching `Hidden` ends retries. Failed retries retain uncertain hidden ownership for subsequent unhide; no-op refreshes must not generate new plans.
   - Retain X11 unhide intent until matching native viewability or a contrary lifecycle transition. Renew it on superseding layouts and topology changes, including `enable off`. A delayed verification for a visible window under native drag must query state without moving it or cancelling the grab.

   - **X11 transient storage failure (§6.4):** abort the failed plan's hides and retain the warning. A current, unacknowledged async X11 hide permits one automatic re-solve after 100 ms of simulated time. Only if that retry itself exceeds the coordinator acknowledgement deadline, allow a final re-solve after 500 ms. A timely write error or join failure does not qualify. Coalesce due handles; an independently superseding dispatch consumes the same per-handle attempt, never a new budget. A timer for one client must not accelerate another's pending deadline. Do not retry exhausted hides on no-op refreshes. Never replay a cached operation: the new plan requires fresh WAL authorization. Preserve uncertain ownership if an earlier unmap could have executed. End the budget on confirmation, visibility reversal, destruction or disable. No periodic retry on persistent failure.

   - **X11 equivalent coverage (#185, #200):** Only an async plan whose hides
     all spend existing X11 retry budgets may request fresh verification instead
     of another rename (§10.2). Never dispatch from the old completion. Apply the
     same ACK deadline, supersession checks and exhaustion rules to verification.
     Diagnostics distinguish a verified `reused=true` from fallback publication.
     A lock, disable or destruction of a current pending X11 hide fences the
     in-flight packet even when no replacement diff exists. Recompute surviving
     intent after destruction or unlock without advancing unrelated retry
     deadlines or resetting exhausted budgets.
     For async X11, IPC and other live activity do not authorize unlock.
     Require an unlock event and settle grace; re-lock cancels prior grace.

   - **GNOME async hide failures (#249):** a current `WalFailed` (write error or timeout, including late publication) allows one coalesced fresh solve after 100 ms of simulated time. Only a newly authorized WAL commit may dispatch Stage B. Keep the warning. A replacement hide spends the same per-window budget. Only a missed WAL acknowledgment deadline on the first retry permits one final fresh solve 500 ms later. Neither unrelated activity nor a sibling timer may advance that final deadline. A blocked due attempt spends its allowance. A same-stream Hello preserves the allowance and remaining backoff for each surviving hide intent with matching handle, PID and process start. A fenced, in-flight retry resumes under fresh authorization without replenishing the budget. A write error, worker failure or rejected hide on the retry exhausts the budget, as does any failure of the final attempt. Suspend while locked, including across refresh. Invalidate stale attribution on visibility reversal, disable, native minimize, destruction, remap or bridge epoch replacement. A superseded show may not have run: retain restoration responsibility through failed re-hide and disable, never infer unhide from synthetic geometry feedback, and exclude user-minimized clients.
   - **GNOME rejected re-hide (#138):** WAL renewal advances the park sequence but preserves accepted show and hide generations for the same Wayland client lifetime. Only hide admission invalidates that show. Serialize real receipt pruning with Stage B and reject stale WAL publication in either phase; a skipped write never authorizes a hide or releases recovery. Report current unadmitted hides (including cancellation by Stage A) separately from WAL failure. Share the one 100 ms fresh-solve budget above, without manufacturing geometry, hide or restore feedback.
   - **GNOME Stage C (#137):** `PlatformBackend::dispatch_gnome_warp` defaults to rejection. A pointer warp requires the originating Hello epoch, even if Stage B had no work. Under the ready sender lock, reserve a slot, recheck shutdown and atomically fence the current plan generation, then commit the slot without another fallible operation. Do not carry a warp across lock/grace, pre-Hello, replacement or supersession. A failed WAL alone does not invalidate a current warp.
     Reject pre-Hello GNOME packets before any stage. Lazy moves always sample afresh via `PlatformBackend::query_gnome_pointer` (default reject), queued after their own layout flush in coordinator FIFO order. Bind the original ready epoch before suspension; validate the post-flush plan, topology and focus at resume. Lock/unlock and drag invalidate pending queries. Reject a refused Stage B before Stage C. Rollback is per handle, never a global plan fence; an independent pointer plan can spend the first retry before its 100 ms timer fires (#93). Only the WAL deadline rule above can grant a final attempt.
     For GNOME, admit Stage A before starting a mixed WAL write. A successful first publication alone conveys no restoration ownership: only Stage B admission does. On rejection, discard never-admitted entries and publish a corrective Phase 2 snapshot under the same serialized stage. Keep earlier admitted lifetimes. Equal sequence is reserved for ordered phases of the same plan; raw GNOME receipts receive fresh sequences. Late timed-out WAL writes cannot authorize hides; later publications fence them by sequence.

     **GNOME supersession (#99):** Until a generation-matched `Hidden`, carry each still-required in-flight hide into independently nonempty replacement plans (including pointer warps). Recompute from current state and require fresh WAL success. An empty refresh must not renew a hide. Track in-flight generations separately from the failure budget: supersession alone never refreshes the budget. Retain lifetime-matched coordinator ownership if an earlier Stage B may have run before renewal failed.

     Fence ordinary and retry hides on lock, bridge replacement or disable even if the next diff is empty. When a client disappears, is remapped or is natively minimized, fence its pending packet and freshly solve for surviving intent. Resume interrupted current intent after unlock without spending a storage retry for interruption. A mixed packet may be superseded before Stage A: renew still-owned incoming shows in replacement plans and on the first unfrozen solve after a lifecycle fence. Use lifetime-matched coordinator ownership when compensating on disable; dispatch is not proof of native delivery.

     Carry conditional GNOME show metadata with the queued packet. Under the coordinator's stage lock, recheck lifetime-matched ownership after any previous Stage A prune. Drop a redundant unhide, preserving an independently required move without its unhide flag.

     **Silent owned show (#132):** An enabled replacement may carry an unchanged show while its geometry generation is still applying. Under the stage lock omit the entire conditional operation if that exact generation was already admitted on the authenticated stream. Focus reconciliation, warps and sibling retries cannot renew exhausted geometry, even after admission failure. Keep the WAL and restore intent: an independent move, lifecycle resumption or explicit disable can still require restoration.

     **Disabled GNOME refresh (#108):** A same-stream Hello can supersede an enqueued disable show before Stage A. Carry the authenticated connection epoch and explicit, unique minimized-and-owned handles in the internal snapshot event. Preserve pending disable responsibility across refresh; validate prior model, incoming PID/start and committed ownership. Fence before compensation, retain unresolved entries through serialized selective pruning, and renew only proven current shows. Do not restore an ambiguous legacy, replaced, or user-minimized client. Suspend across lock and resume after unlock refresh or grace; re-enable fences stale compensation and returns to normal layout/WAL gates.

     **Delayed hide and fast reconnect (#117, #118).** Keep committed recovery across enabled refresh too. Record the last accepted Stage B `(tx_gen, stream epoch)` separately from planned generations. A visible same-stream sample may precede that hide: retain responsibility but only renew on its exact delayed Hidden or fresh explicit owned evidence. Legacy/ambiguous evidence cannot confer authority. A new authenticated stream invalidates old feedback; its own unique minimized-and-owned sample, matching the pre-refresh client and committed lifetime, can authorize a *new* restore. Never replay the old command. Freeze across lock, invalidate on reversal, retire native user minimizes and missing/replaced clients separately.

     `PlatformBackend::dispatch_gnome_show` and `dispatch_gnome_hide` fail closed by default. Under the sender lock, validate Hello readiness and epoch, reserve capacity, then atomically compare the plan against the Brain fence. Success registers the generation and commits the reserved slot unconditionally; rejection leaves prior feedback valid. Admission is not delivery: keep GNOME recovery until a matching raw `FrameApplied` (not synthetic configure convergence), or definitive lifecycle/snapshot release. Recheck show generation, stream, lifetime and park sequence under serialized WAL staging. Fence before sampling ownership and publish the selective WAL snapshot even if memory was empty: a superseded disk write may finish late. One delayed full-refresh request per disable can obtain fresh evidence after a missing reply; spontaneous or requested same-stream visible samples alone are not delivery barriers.

**X11 WAL diagnostics (#200, #211).** Start the X11 daemon with
`AEROGRID_X11_WAL_TIMINGS=1` to include the last six async hide attempts in
`debug-windows --window-id ID`. `in_first32` marks membership in the first
32 hide targets. Each `x11_wal_us` line uses microsecond offsets from that
attempt's blocking-pool submission: `queue` is worker entry, `locked` is writer
lock acquisition, `rename` and `renamed` bracket atomic publication (including
its success flag), and `returned` records the writer result. `wait` starts
after any arrival barrier. Compare `verdict` with the later of `returned`
and `wait` for acknowledgement delay. `None` means not observed; a late
rename cannot change a deadline verdict. `hide_dispatch` marks Stage B hide
submission, not native completion. The Brain only reads a nonblocking snapshot
on request. These measurements do not participate in scheduling or recovery.

**KWin WAL diagnostics (#290).** `AEROGRID_KWIN_WAL_TIMINGS=1` on the Linux
KDE daemon, outside loaded measurements, enables a local bare `debug-windows`
JSON snapshot. Keep the last six async hide WAL submissions, not skipped
plans or prune writes. Capture the accepted-handshake serial at packet creation
and the first eight effective `(handle, tx_gen)` pairs after remapping, plus
total count. Report monotonic microseconds from submission; `submitted_us`
is relative to the oldest retained submission. Null means unobserved. Preserve
physical rename/result and writer return independently of timeout, WAL verdict,
Stage B currency and permission, entry to hide dispatch (`dispatch_us`),
and currency on return from hide dispatch.
Neither an ACK followed by supersession nor focus-only fallback proves a hide.

Bind actual translated insertion to the plan under the KDE state lock.
Every accepted handshake, including same-script replacement, changes the
serial; a mismatch breaks attribution. In-stream resync retains surviving
identities. Count offers only for retained commands in non-superseded polls;
record replay, eviction and capped ACK separately. Never infer delivery from
an ACK watermark or reconnect reset. Only authenticated, accepted batches can
provide a matching post-offer `WindowHidden` or `WindowGone` receipt. Preserve
historical generations through supersession; do not transfer receipts across
destruction, remap or ambiguous identity. A receipt is not native convergence.
Only exact unanchored bare IPC requests after authentication bypass the actor
in the local service handler, even with a full inbox. Enforce connection and
daemon read-only policy and mirror the enabled flag on each change. Reject
requests after shutdown. Use nonblocking snapshot
reads without bridge calls or layout flushes (`busy` on contention); the Brain
reads the handshake serial atomically, never the bridge lock. Bind only nonempty
translated hides; pre-handshake serial zero cannot establish delivery. Preserve
only projected failure samples outside benchmark checkpoints, before queries.
No timings govern policy.

**GNOME WAL diagnostics (#92).** The private L5 trace opts the GNOME daemon
into `AEROGRID_GNOME_WAL_TIMINGS=1`. Bare `debug-windows` snapshots the last
six submitted async writes locally before any RPC or layout flush, returning
`gnome_wal_us` with the same offsets but no target membership. Plans stopped
before WAL submission (e.g. Stage A rejection) are absent. Stamp `hide_dispatch` only after
backend admission of nonempty WAL-authorized hides. Neither a focus-only
success nor late publication counts. This is not evidence of native delivery.
An absent stamp alone cannot distinguish rejection from supersession or a
pending dispatch. Freeze failure observations before querying; retain only validated timing
lines and correlate by WAL sequence, not the compositor's clock.

For #249 the same query reads `gnome_hide` **after** sampling the six writer
rows. Independently retain the last eight GNOME packets with nonempty hides
at async coordinator entry, before Hello and stage-lock checks. Record only
plan, proposed WAL sequence, optional stream epoch, hide count and decision.
`pending` means no recorded decision (including a dropped future). Distinguish
`no_hello`, `shutdown`, `superseded`, `minimize_failed`, `stage_a_rejected`
and `stage_a_superseded` (no longer current, including shutdown at admission).
Set `submitted` on entering the WAL submission path, before publishing a timing
row; only the worker stamp proves execution. Both rings use nonblocking reads
and can independently report `busy` or evict rows. This is not an atomic join:
match plan and sequence; a decision can be newer than the timing snapshot.
No row proves nothing about Brain suppression, queue drops or unpolled work.
Never export client identifiers or free text. Validate both sections of a
single bounded reply separately; keep the existing timing-only parser limits.

Only this GNOME diagnostic adds offsets between `locked` and `rename` (#243, #281):
`dir_ready` after private-directory checks, `encoded` after serialization,
`opened` after successful exclusive temporary creation, `write_done` after the write/flush
attempt, and `closed` after dropping the file. Linux debug builds also record
`opening` immediately before exclusive creation, after path and options preparation.
A collision stops at `opening` (`encoded` in release), never `opened`.
The last two stamps do not imply successful I/O or durability. Read the writer
result separately. Never export paths, payloads or error text.

With GNOME timings enabled and no loaded collector, Linux debug daemons can
add `AEROGRID_GNOME_OPEN_SCHED=1` (#281). Only the observed GNOME writer
samples the worker counters described in #200 around exclusive creation,
including errors, outside the call timestamps. `open_sched=incomplete` means
sampling is in flight. `open_sched=complete` carries the same bounded fields
as #200, with `bracket_ns - pre_ns - post_ns` measuring the open attempt.
The pre-read contributes to `encoded` → `opening`, the post-read to `opened`
→ `write_done` on success. These probes can perturb deadlines. Compare
against unsampled runs; residual time cannot establish directory contention.
Never enable the probe on loaded workloads, plain writes or prunes.

For GNOME only, `submitted_us` is relative to the oldest retained submission
in that snapshot (#230). Add it to each attempt-local offset to compare
milestones within the snapshot. Eviction rebases the origin. Warning receipt
spacing in Shell cannot measure the daemon's retry or deadline spacing.
On same-stream refresh, sample the native and same-daemon WAL watermarks
before switching away again. Require newer observations of both original
clients and a newer journal, without waiting for pruning or probing via CLI
during convergence.

**X11 scheduler diagnostic (#200).** In the existing X11 Chrome manual dispatch,
`suite=x11-workspace-sched` adds accounting to the `x11-workspace` workload
(the same three-run limit, default features, 49-test gate and first-failure stop).
Only the daemon's exact `runtime_lock_test::blocked_reload_daemon` launcher
may count as ignored in workspace output; the private compositor runs it
separately (#191). All 49 X11 tests must pass with zero ignores or filters.
The runner reports the fixture temp parent's filesystem and selected flags,
plus the process's own cgroup v2 `cpu.max` (quota and period in µs, not an
effective limit across ancestors), once. Missing metadata is `unavailable`.
The L5 harness translates `AEROGRID_L5_X11_SCHED=1` into `AEROGRID_X11_WAL_SCHED=1`
only on its debug X11 test daemons. The private VSCodium runner also requests
these samples on its daemon with `--diagnostic-cli` (#185), and prints the
bounded trace only after a failure snapshot. No samples on plain writes, prunes or
loaded probes. When combining with #231/#243, keep this opt-in on the X11
`write_observed` path behind `export.is_none()`; never enable it on GNOME's
shared history or the loaded collector's physical `write_wal` path.

On that worker only, bounded `/proc/thread-self/{schedstat,status}` reads
surround, but are outside, the existing `rename`/`renamed` timestamps.
`bracket_ns` spans both samples and the call, including `pre_ns` and `post_ns`
sampling overhead. The `sched=complete` suffix reports nondecreasing counter
deltas: `cpu_ns`, runnable queue `rq_ns`, timeslices and voluntary/involuntary
switches. Missing, truncated or regressing counter groups are `unavailable`,
not zero. `sched=incomplete` is an in-flight observation, not a final result.
The counters are sampled at different instants and CPU accounting can lag;
the residual is unattributed, **not** a filesystem latency measurement.
Probes can themselves affect deadlines; compare against `x11-workspace`.
Only validated fields are retained in bounded failure logs, never raw proc data.

### 6.3 Dual Echo-Suppression FSMs (Geometry + Focus) & Circuit Breaker

For X11, match native viewability by marker as well as topology, transaction
and adopted process metadata. A geometry echo alone cannot release ownership.

#### A. Focus Echo-Suppression FSM (Unified `focus_gen`)
- Brain allocates a monotonic `focus_gen: u64` carried into `FocusOp` and mirrored to backend workers' `AtomicU64`.
- Only the first unexpired receipt matching both the pending generation and target may update native focus and start settlement. For KDE, a new request invalidates cached pre-command evidence; native observations and successful receipts still prevent unnecessary retries at the hard cap.
- `FocusExpectation { target: Option<WindowKey>, focus_gen, deadline: SimInstant, suppress_from_hiding: SmallVec<[WindowKey; 8]> }` stays active until **`ApplyOutcome::FocusApplied { focus_gen }` + `100 ms` settle** (hard cap `1200 ms`).
- Absorbs stale pre-command focus events and hide-induced OS focus hops (never blocking explicit mouse-down click activation via a `250 ms` `LeftMouseDown` click-intent grace window that preserves `suppress_from_hiding` for hidden apps); runs a single native-focus reconciliation check post-settle so a rapid `Cmd+Tab` never strands keyboard input offscreen. On `LeftMouseUp` with no active drag, clicking inside an inactive monitor's `work_area` focuses that monitor's `visible_workspace`.
- Every visible-layout/workspace plan arms `ffm_suppress_until = now + 100ms` requiring `>= 2px` pointer motion post-cooldown before FFM fires. FFM hit-testing checks `PointerHit` (suppressing `NonWindowUi` and unmanaged `OsWindow` overlays), `NativeFullscreen`, MRU floating windows, and `fullscreen_covers_all` tiling with `allow_nearest_fallback = false`, suppressed whenever `read_only`, `!enabled`, `left_mouse_down`, `UserManipulating`, `focus_fsm.expectation().is_some()`, or `active_tx.is_some()`.

#### B. Geometry Echo-Suppression FSM (Generation-Gated + `Hidden` State)
```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Applying : Brain emits SetFrame(tx_gen, req_rect)
    Idle --> Hidden : Workspace hides window
    Idle --> UserManipulating : Authoritative drag start OR (btn_down & focused & drift > eps)

    Applying --> Applying : Superseded SetFrame(tx_gen+1) [reset mismatch_count] OR intermediate echo
    Applying --> Settling : ApplyOutcome::Applied(gen == expected_gen) AND observed ~= req_rect
    Applying --> Clamped : ApplyOutcome::Clamped(gen == expected_gen) OR mismatch_count >= 2
    Applying --> Idle : ApplyOutcome::DroppedStaleEpoch OR ApplyOutcome::HandleRemapped
    Applying --> Hidden : Workspace hides window
    Applying --> UserManipulating : User drag/resize starts (cancel worker job)

    Settling --> Idle : quiet_window (50ms) elapses [clear Manageability::Clamped]
    Settling --> Applying : New SetFrame(tx_gen+1)
    Settling --> Hidden : Workspace hides window
    Settling --> UserManipulating : User drag/resize starts

    Clamped --> Applying : Desired req_rect changes > eps OR monitor/scale change OR explicit relayout OR unprompted shrink
    Clamped --> Hidden : Workspace hides window
    Clamped --> UserManipulating : User drag/resize starts
    Clamped --> Idle : Window transitions to Floating

    Hidden --> Applying : Workspace shows window (clears stale Clamped suppression!)
    Hidden --> Idle : Window destroyed / unmanaged

    UserManipulating --> Idle : Drag end / MouseUp / focus change / buttons==0 -> commit weights & snap-tile
```

- **Strict `tx_gen` Gating:** Drop `ApplyOutcome(gen)` with `gen < expected_gen`; tag `ApplyOutcome::WindowGone(WindowKey, PlatformWindowHandle)` so Brain ignores stale remapped handles. 8-slot `EchoLedger` retains superseded `req_rect`s + intermediate `Size→Pos→Size` cross-rects.
- **Coord-Space Tolerance & `ASYNC_CONFIGURE`:** $\epsilon = 2$ logical points (`Logical`, widened by $+\lceil \text{max\_scale} \rceil$ for GNOME XWayland windows where `is_xwayland == true`), or $\max(2, \lceil \text{scale\_factor} \rceil + 1)$ physical pixels (`Physical`). When `BackendCapabilities::ASYNC_CONFIGURE` is advertised, Brain widens `APPLY_SETTLE_DEADLINE_US` to `500 ms` (strictly greater than the Wayland reconciler's `250 ms` client-commit settle timer) so async `xdg_toplevel.configure` commits never trip spurious `Clamped` retries.
- **`settle_deadline` Circuit Breaker:** Separate `worker_acked` & `observed_matched`; bounded post-ack verify read; timeout expiry routes to `mismatch_count += 1` (1 retry, then `Clamped`). On multi-display macOS a first undersized readback at the exact target origin can still reflect the previous screen. Defer the existing retry until the original deadline, cancelling on a matching observation or superseding operation. Explicit clamps remain immediate.
- **Silent asynchronous GNOME and KDE moves (#123, #124):** Brain retries once at 500 ms. If that budget is exhausted with no observation for the current generation, enter `Idle` with no expected rectangle. This is neither successful settlement nor a clamp: preserve manageability and restore ownership. Invalidate the dispatch cache for the next independent layout intent; automatic sibling retries, focus reconciliation and inspection commands must not restart the budget. Coalesced geometry queued before the handle's current `Applying` generation is not evidence for it. Actual observations retain normal convergence and mismatch handling. A matching current-generation KWin geometry sample after the 250 ms bridge sweep can still settle an `Applying` move before Brain’s deadline.
- **Safe `UserManipulating`:** Authoritative OS drag brackets on Windows/GNOME/KWin; `left_button_down && focused && !hidden && |observed - expected| > ε` on macOS/X11, with focus-change & `pressed_buttons == 0` escape hatches.

### 6.4 Partial Failure & Screen-Lock Handling Matrix

The X11 timeout allowance in §6.2 is specific to a typed coordinator deadline.
The coordinator's timed wait starts after any arrival barrier. A ready
acknowledgement can win when both the timer and the result are ready on
the same poll. Once the wait returns a timeout, a late publication cannot
authorize that plan. Publication alone never dispatches a hide. Revalidate after
lock settlement, serialize writes by sequence, and fence writers on shutdown.
| Failure Mode | OS Signal | Brain / Worker Response |
|---|---|---|
| **Window vanished mid-apply** | `kAXErrorInvalidUIElement` / `BadWindow` / `BadMatch` / `ERROR_INVALID_WINDOW_HANDLE` | Per-window `ApplyOutcome::WindowGone(key, handle)`; ignored if `handle != window.platform_handle` (native tab remap!). Otherwise remove (with proactive `closed_windows_cache`), normalize, MRU focus repair, emit `tx_gen + 1`. |
| **WAL write error / timeout** | `PlanCoordinator` `WalResult::Err` or deadline (`50ms`/`250ms`) | Abort Stage B Hides (fail-safe: never hide without WAL coverage), emit `ApplyOutcome::WalFailed`, surface tray/CLI error. |
| **Clamped / min-size** | Post-settle divergence > $\epsilon$ | Trip circuit breaker → `Clamped`; exit on `req_rect` change, monitor/scale change, unprompted shrink, `Hidden`→show, or explicit `balance-sizes`/`flatten`/`layout`/`reload-config`. |
| **Access denied / UIPI** | Win32 `ERROR_ACCESS_DENIED` (5), macOS SIP/sandbox helper | Mark `Manageability::Unmanageable(AccessDenied)`, remove from tiling tree (no blank gap), log once, surface in `debug-windows`. |
| **Hung / slow app** | macOS `kAXErrorCannotComplete` with `elapsed >= 750ms`, Win32 `IsHungAppWindow` | Per-app worker isolates stall; backoff `1s → 2s → 5s`. **Never GC timed-out apps' windows.** Sub-750ms `kAXErrorCannotComplete` treated as transient startup error. |
| **Screen lock / Sleep** | macOS proactive `closed_windows_cache` + `com.apple.screenIsLocked`/`screensDidSleep`/`loginwindow`; Linux `LockedHint` + `PrepareForSleep` + `ScreenSaver.ActiveChanged` (§8.2–8.3); Windows `WTS_SESSION_LOCK`/`PBT_APMSUSPEND` | Freeze GC (`lock_frozen = true`) & ensure `pre_lock_world` snapshot exists. **3-way unlock merge:** `rearrange_monitors` → match surviving handles → prune absent handles after `1.5 s` settle grace. **Missed-unlock failsafe:** any live hotkey, IPC command, or non-lock focus clears `lock_frozen`, except on async X11 and async GNOME. Async X11 fences pending hides and requires an unlock event and full grace; relock cancels grace. On async GNOME (#133), fence all plans on lock, discard optimistic dispatch and clamp state but keep restoration ownership. Neither live activity nor a locked Hello authorizes layout or tray recovery. Resume only after unlock followed by an authenticated snapshot or `1.5 s` grace; relock cancels grace. |
| **Monitor hotplug mid-apply** | `CGDisplay`/`didChangeScreenParameters` / `RandR` / `WM_DISPLAYCHANGE` / `screensChanged` | Bump `topology_epoch`; workers emit `DroppedStaleEpoch` (`Applying → Idle`); debounce 50–250ms, run `rearrange_monitors`, re-solve layout. |

---

**Actor shutdown barrier.** Persist shutdown notification even without current subscribers. The actor owns its inbox receiver until loop exit; never close it while still dispatching work. External teardown sends the stop marker and awaits inbox closure, not an acknowledgment that can be abandoned during concurrent `SelectionClear`. Drain the coordinator separately before restoration and lock release.

## 7. macOS Backend Specification (`aero-backend-macos` — Target #1)

### 7.1 Crate Stack & Audited Raw FFI Surface
Unify strictly on **`madsmtm/objc2`** (`objc2 0.6`, `block2 0.6`, `dispatch2 0.3`, `objc2-foundation`, `objc2-app-kit`, `objc2-core-foundation`, `objc2-core-graphics`, `objc2-application-services`, **`objc2-audio-toolbox` + `objc2-core-audio`** [for `VirtualMainVolume` + device enumeration], `objc2-service-management`, `objc2-io-kit` `0.3`, `libc`):
- **Exactly 3 small audited `extern "C"` shims:**
  1. `_AXUIElementGetWindow(element, &mut cg_wid) -> AXError` (`#[link(name = "ApplicationServices", kind = "framework")]`).
  2. 9 Carbon HIToolbox functions (including `GetEventKind`) linked strictly via **`#[link(name = "Carbon", kind = "framework")]`** (NOT `HIToolbox`!): `GetApplicationEventTarget`, `InstallEventHandler`, `RemoveEventHandler`, `CallNextEventHandler`, `RegisterEventHotKey`, `UnregisterEventHotKey`, `GetEventParameter`, `IsSecureEventInputEnabled`. All callbacks wrap `std::panic::catch_unwind` and use Carbon modifier masks (`0x0100`/`0x0200`/`0x0800`/`0x1000`).
  3. `proc_name` + `proc_pidinfo(PROC_PIDTBSDINFO)` (`libSystem`, Secure Input culprit + anti-PID-recycling `process_start_time_us`).

### 7.2 3-Tier Threading, 2-Bucket AX Workers & Safe Signals
**Native child launch (#56, #196).** After Cocoa initialization, launch exec jobs and tray helpers with Darwin `posix_spawn`. A child-side hook would force fork and can crash in libSystem before the hook runs. Reset TERM, INT and PIPE and clear the child signal mask in spawn attributes. User jobs retain literal argv, their own PATH and environment, HOME working directory, null streams and separate process group. A process-wide reaper arms a kqueue SIGCHLD filter before launch and serializes registration with exact-PID nonblocking waits. Check immediately for fast exits, retain ownership after waiter cancellation and wake waiters outside locks. Refuse new launches before spawning if the 1024 slots are occupied. Tray workers wait for their own helpers directly. The watchdog still starts before GCD signal setup.

1. **OS Main Thread (`NSApplication::run()`, `MainThreadMarker`):** Owns `NSStatusBar` tray, `NSWorkspace` notifications, `NSApplication.didChangeScreenParametersNotification`, `NSDistributedNotificationCenter` (`com.apple.screenIsLocked`/`Unlocked`), `NSEvent` global monitors (**`leftMouseDown`**, `leftMouseUp`, `mouseMoved`), `NSPanel` Secure Input & Volume HUDs, Carbon hotkeys, and `NSRunningApplication::activateWithOptions(ActivateIgnoringOtherApps)`.
   - **Workspace menu and config editing.** The macOS-only local tray snapshot counts live workspace members by app, excluding unassigned windows. AppKit resolves icons lazily. Keep nonempty rows above a five-column grid of empty workspaces. Use a keyboard-accessible disclosure on the grid heading (submenu in fallback mode). Both paths respect enabled and read-only state. Bind each main-thread button to an immutable action and copy that action before dismissal. Disable both editing actions in read-only mode. Launch the config UI off the Brain as an isolated child before daemon initialization, reset signal handling, reap off-main and serialize sessions. Never inherit recovery handles. Rediscover the active file on open and save. Reject stale sources, missing explicit files and ambiguity. Edit the original TOML, validate with reload options and atomically persist beside the target preserving permissions and symlinks. Only seed absent defaults with exclusive creation. Request reload after a successful GUI save. Pass paths as data, never as shell code.
   - **Accessibility onboarding before runtime startup.** Only an untrusted interactive macOS app bundle opens the Accessibility pane and shows a movable, nonactivating drag panel. Unbundled launches retain the standard prompt. Trusted launches, recovery and `--no-ax-prompt` skip the panel. Before workers, IPC, WAL or the Brain start, the main thread may sample on-screen layer, PID and bounds for Settings placement for up to two seconds. Use AppKit visible frames and honor Reduce Motion. The preflight pumps events with bounded waits without nesting `NSApplication.run`. Retain the panel, source, bundle URL and drag session through drag completion, even on timeout or grant. Hold no mutable borrows across AppKit calls. A copy-only file URL drag never proves consent. Close or five minutes without approval exits with code 2. Only a fresh nonprompting trust check allows normal startup.
   - **Signals (Zero POSIX UB):** Block `SIGTERM`/`SIGINT` on all threads at startup; receive via GCD `dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL)` forwarding `Shutdown` into Lane 1 — never running ObjC/AX in a POSIX signal handler.
2. **Per-PID AX Worker Threads (`stack_size = 256–512 KiB` per tracked `pid_t`):**
   - Stack-owns `CFRetained<AXUIElement>`, `HashMap<CGWindowID, AxWindowState>`, `Vec<AxSubscription>` (`AXObserver`s on `CFRunLoopGetCurrent()`), and persistent `needs_eui_restore: bool`.
   - **2-Bucket Coalescing Mailbox (`Mutex<WorkerMailbox>`):** Bucket 1 (`Show`/`Move`, drained strictly first) + Bucket 2 (`Hide`), keyed by `CGWindowID` so latest op overwrites in-place (zero unbounded channels, zero intra-PID WAL blocking!), paired with version-0 `CFRunLoopSource` (`Arc` `retain`/`release` callbacks) and `stopped: AtomicBool` checked before `CFRunLoopRun()` and inside the perform callback before `CFRunLoopStop`.
   - Retries failed startup `AXObserverAddNotification`; reaps idle `.accessory`/`.prohibited` workers with 0 windows after `30 s`; tracks `.prohibited`/`.accessory` → `.regular` transitions.
   - **Kernel Process-Exit Watcher (`"pid-exit-watcher"`, `stack_size = 256 KiB`):** Single `kqueue` FD (`FD_CLOEXEC`, `Arc<OwnedFd>`) monitoring `EVFILT_PROC | NOTE_EXIT | EV_ONESHOT` for every active Per-PID worker (tagged with monotonic `worker_gen` in `udata` to prevent recycled-PID clobber). Supplements `NSWorkspaceDidTerminateApplicationNotification` so `.accessory`/`.prohibited`/non-LaunchServices helper processes (e.g., `com.valvesoftware.steam.helper`) and `SIGKILL` exits never leak corner-parked zombie windows into `WorldState` or `recovery.json`. `watch`/`unwatch` serialize under `PidWorkerPool.workers`; `ESRCH` triggers immediate cleanup outside pool locks; `EPERM` degrades to `NSWorkspace`/AX; `EVFILT_USER` (`EV_ADD | EV_CLEAR`) + `done_rx` provides bounded teardown in `shutdown_all`. `MacOsEngine::lifecycle_emit_lock` serializes `MacWindowCreated` / `WindowDestroyed` state updates and non-blocking event emission (with AX IPC outside the lock) while re-checking worker liveness inside the lock so dying workers cannot re-insert zombie handles.
3. **Tokio Runtime + 2-Lane Brain Actor + `PlanCoordinator`:** Hosts Brain, `PlanCoordinator`, UDS IPC, `subscribe` ring buffers, off-main `CGWindowListCopyWindowInfo` cache, and off-main `AXUIElementCopyElementAtPosition` FFM probes.

### 7.3 Hardened Upstream macOS Solutions
1. **5-Stage Classifier (`aero-classify::macos`, 137+ `ax-dumps/`):** Excludes `loginwindow`/`self_pid`; Stage 0 defers new windows while thread-safe **`CGEventSourceButtonState(CombinedSession, Left)`** is true; Stage 1 discards `_AXUIElementGetWindow == 0`; Stage 2 `CGWindowLayer` cache (2s TTL + `WindowDestroyed` eviction + Stage 5 bypass) enforces a **CI-verified No-Screen-Recording invariant** (read ONLY `kCGWindowNumber` + `kCGWindowLayer`, plus `kCGWindowOwnerPID`/`kCGWindowBounds`/`kCGWindowIsOnscreen` strictly during startup onboarding and WAL recovery fallback; never `kCGWindowName`/`kCGWindowOwnerName` or `ScreenCaptureKit`; L5 asserts `CGPreflightScreenCaptureAccess() == false`); Stages 3–5 carry full upstream popup/dialog heuristics, `AXUIElementCopyMultipleAttributeValues` per-slot `kAXValueAXErrorType`, `kAXTitleChangedNotification`, and `normalizeLayoutReason` + `validateStillPopups`.
2. **Atomic `experimental-native-tabs`:** Subscribes to `kAXMainWindowChangedNotification`, diffs `AxNativeTabGroupFingerprint` uncoalesced inside the per-PID worker corroborated by `AXMainWindow` / frame similarity (preventing false remaps on unrelated close+open), atomically transfers `AxWindowState` + real per-window `AXObserver` subscriptions + queued mailbox ops from `old_handle` to `new_handle`, emits `WindowHandleRemapped` (plus `ApplyOutcome::HandleRemapped` when interrupting an in-flight `SetFrame`, triggering Brain layout re-dispatch), and triggers Brain to remap all 8 internal tables + `closed_windows_cache` and schedule an off-Brain `PlanCoordinator::remap_handle_async` serialized under `stage_lock` with monotonic `wal_seq += 1` + `recent_remaps` plan rewriting (zero disk I/O on Brain!).
3. **Non-Blocking `AXEnhancedUserInterface` & `Size → Pos → Size`:** Startup `AXUIElementSetMessagingTimeout(system_wide, 1.0)`; hung-app backoff only when `kAXErrorCannotComplete` has `elapsed >= 750 ms`. Batch-scoped RAII EUI guard disables `AXEnhancedUserInterface` (if `true`) across a `SetFrame` batch (`Size → Position → Size`), restores on cancellation, `>= 100 ms` idle boundary, or clean shutdown; if restore times out on a hung app, sets `needs_eui_restore = true` (zero extra 2s stall!) and retries on the next wakeup/probe until it succeeds. Never sets `AXManualAccessibility = true`.
4. **Dock-Aware Corner Parking, Focus, Hotkeys, Volume & TCC:**
   - Carbon first presses retain the originating mode and registration token (`None` only at startup) after the engine generation check. Brain processes them in FIFO order with registration replies, rejecting stale identities before live-activity unlock or ordinal lookup. Fresh presses enqueue ordinary Lane 2 shells; repeat permits and repeat-only backpressure rules do not apply to first presses. A timed-out current mode switch reasserts the committed mode with a fresh token behind the pending AppKit work. Superseded replies cannot undo a tray escape.
   - **Park ownership (#54).** Carry the in-process discovery identity through the Brain and validate it alongside the journaled PID and process start time on the AX worker. Native tab remaps transfer the identity; destruction and rediscovery invalidate it. Ordinary non-exterior multi-screen carries of the same target and display epoch share a single write permit. Even when a newer generation overtakes a blocked AX call, a consumed permit cannot move the window again. These tokens are not serialized into the WAL.
   - **Ordinary multi-display hides away from the exterior right (#54).** A successful AX position write is provisional. Check ownership, mailbox generation, display epoch and shutdown immediately before the write and again after frame readback. Require the journaled origin and positive dimensions no larger than the restore frame for `Hidden` or `ParkSizeChanged`. Keep Zoom's zero offsets; a chrome clamp, asynchronous move or unavailable AX attribute is not evidence of the requested origin. Report `ParkUnconfirmed` for ambiguous readback, not destruction or visibility. Only the matching pending ordinary park may stop carrying that attempt into unrelated plans. Retain the original recovery record and logical workspace assignment; do not retry a potentially visible window, infer a new anchor or issue another AX write from the failure. A new display epoch or explicit show still follows normal planning.
   - **Experimental resize before parking.** Bound each temporary dimension by the original size, built-in work area and 1200×800 tested envelope. Verify the original or an exact intermediate before resizing. On topology changes re-anchor only an exact previously confirmed reduced park. A matching size alone does not establish ownership. Recheck generation, identity, epoch and shutdown before writes, read back the exact size before moving and require the complete target frame before acknowledging. On refusal or mismatch report an unresolved hide and retain the WAL. Roll back only a verified intermediate still at the original origin under current ownership. An interruption after shrink and before parking can leave a smaller visible window. Preserve visible windows during recovery. Keep watchdog lifetime unchanged.
   - Primary display by `origin == (0, 0)` (never `NSScreen.main`); `tiling_height_inset = 1`; `OptimalHideCorner` probes 3 exterior points (`±2px` / `10%`, diagonal `10×`) + lexicographically penalizes side-pinned Dock edges (`visibleRect` inset > 2px) + warns on all-corners-blocked 3-monitor layouts; one-point horizontal sliver (`0px` corner offset on both axes for `us.zoom.xos` `#527`). At startup measure the standard titled window frame minus content height on the main thread. The pure planner uses this immutable vertical inset, bounded by the work area with a one-point fallback, for the shared WAL and hide target. For multiple screens, allow one column only on the chosen screen (zero for Zoom) and no overlap elsewhere. For ordinary windows with a clear preferred lower corner on a horizontally interior screen or with dimensions exceeding the source work area, first try a clear bottom-right corner at the desktop’s maximum x. This keeps the one-column position independent of AppKit width changes and avoids parking on the removable middle panel. Keep the original restore rectangle. Keep a settled interior window on its source if the destination cannot fit its size. A multi-screen worker that observes a smaller frame at the journaled position away from the far-right edge reports `ParkSizeChanged` instead of `Hidden`. A current generation and epoch may request one distinct exterior target via the pure planner's `park_shrank` flag. An already shrunken window or one exceeding its source work area can shrink further while parking. Replan corner hides after a display change, carrying unacknowledged hides into superseding plans. Preserve the original restore frame, require fresh WAL success before each move and retain prior recovery ownership on renewal failure. Use position only. On the exterior right, exact origin alone is sufficient because width does not determine the visible column. If readback shows the exact x but a clamped y, reassert the journaled position once after rechecking ownership, mailbox, topology and shutdown. Never change the restore size or prolong recovery. On macOS the Brain uses the backend's increasing display epoch directly so an older hide cannot borrow the next epoch. This cannot prevent the OS from remembering a parked frame if the anchor display itself is removed. For other ordinary windows that fit vertically, prefer a clear lower corner then a clear upper corner on the source to prevent shrinking on a shorter screen. Otherwise prefer the source screen, then an exterior horizontal edge to limit exposure after a late resize, then the nearest safe corner by Manhattan distance from the original target. If none is safe, minimize exposed area. Journal the selected point before dispatch. Custom chrome may impose additional constraints. The native test computes the expected inset independently from each fixture window and checks both the journal and observed origin.
   - Unified `focus_gen` sequences `AXMain` + `AXRaise` strictly before Main-Thread **`target_ns_app.activateWithOptions(ActivateIgnoringOtherApps)`** (required on macOS 14/15+ for `LSUIElement = YES` daemons!), emitting `ApplyOutcome::FocusApplied { focus_gen }`. `FocusChanged` on a parked window (`!= last_known_native_focused`) switches workspace and unhides (`Cmd+Tab`/Dock); `reset_focus_to_desktop()` is a no-op with `last_known_native_focused` change-gating.
   - **Held resize on macOS.** The Mac profile marks only single additive or subtractive resize bindings repeatable. Carbon press dispatches immediately. A main-queue one-shot timer uses AppKit delay and interval with a 16 ms minimum interval, no catch-up and a 30 s safety limit. Each tick checks the registered key and exact command, option, control and shift state. Release, another shortcut, Secure Input, session lock, sleep, teardown and keymap replacement cancel the hold. Timers capture a press identifier, never a handler pointer. The in-process repeat event carries the original mode, binding registration token (none at startup) and a single-use permit revoked on cancellation or the next tick. The Brain drops stale, busy, locked, disabled, read-only or non-resize repeats before execution. Repeats never unlock a session or wait behind a pending transaction.
   - Carbon hotkeys inspect every `RegisterEventHotKey` `OSStatus` (Sequoia 15.0–15.1 `-9868` hint), support `IsoSection`, reject `fn`/`globe`, unregister-before-clear on reload, and expose a tray-menu escape hatch (`"Exit <mode> → main"` routed non-blockingly to Brain). **Secure Input detection:** Main-Thread debounced (`>= 250 ms`) `IsSecureEventInputEnabled()` probes triggered on `didActivateApplication`, `AXFocusedWindowChanged`, `LeftMouseUp`, and an active-only `1.5 s` clear timer (0 Hz when off/locked; never subscribes global `kAXFocusedUIElementChangedNotification` across Chromium/Electron apps!). Queries `IOConsoleUsers` via RAII `OwnedIoObject` (`IOObjectRelease`) on activation and active timer ticks, selecting the `kCGSSessionOnConsoleKey && kCGSSessionUserIDKey == geteuid()` entry (fallback `euid` match), resolving culprit name via `NSRunningApplication::localizedName()` → `proc_name`, and displaying a non-activating HUD while unlocked. Only Carbon clears Secure Input. If the reported process exited or its start time changed, show recovery guidance without attributing the pause to a reused PID. Update only when the owner or displayed state changes.
   - **Global `NSEvent` mouse monitors:** `LeftMouseDown` and `LeftMouseUp` (never keyboard masks — SAST-enforced!) convert `NSEvent::mouseLocation()` via cached `origin == (0,0)` `primary_screen_height` (refreshed on `didChangeScreenParametersNotification`). `MouseMoved` is dynamically reconciled on the Main Thread from `RuntimeBackendConfig.focus_follows_mouse` (throttled `>= 16 ms`, skipped during drags/open tray menus), feeding an off-main coalesced `AXUIElementCopyElementAtPosition` + `_AXUIElementGetWindow` probe emitting `PointerHit`.
   - **`volume [--no-gui]`:** Executed on a dedicated serial GCD queue (`io.aerogrid.volume`, max 8 backlog) using `objc2-audio-toolbox` + `objc2-core-audio` (`kAudioHardwarePropertyDefaultOutputDevice` != `0`, `kAudioObjectPropertyElementMain`): `VirtualMainVolume` → `ElementMain` `VolumeScalar` → `PreferredChannelsForStereo` → ch `1`/`2` fallback, independent `u32` `kAudioDevicePropertyMute` (`4` bytes), `6.25%` (`1/16th`) step with Bluetooth AVRCP quantization guard, unmute-on-up/set(`> 0`), NaN sanitization, and clean `OsError` on fixed-volume HDMI/DP.
   - **HUDs, 2× Retina Tray, `SMAppService` & Safe Scoped TCC Reset:** Both Volume and Secure Input `NSPanel` HUDs use `Borderless | NonactivatingPanel`, `hidesOnDeactivate = false`, `releasedWhenClosed = false`, `ignoresMouseEvents = true`, `canBecomeKey/Main = false`, `CanJoinAllSpaces | Stationary | IgnoresCycle | FullScreenAuxiliary` (strictly omitting mutually exclusive `Transient`, which raises `NSInvalidArgumentException` in AppKit), `orderFrontRegardless()` / `orderOut(None)`, monotonic dismiss-gen token, and focused-monitor placement via `NSScreen::screens` (never `NSScreen::mainScreen`). Text-only `NSStatusBar` title (one visible workspace per monitor in spatial order, separated by ` | `, focused name bold using UTF-16 ranges, accessible plain text, lazy `menuNeedsUpdate:` rebuild, `RefCell`-free callback discipline, `removeStatusItem` teardown). `SMAppService.mainApp` executes status-diff idempotently on an off-Main serial `Utility` queue strictly in bundled live writable mode (warning on `RequiresApproval` or outside `/Applications`). Scoped `/usr/bin/tccutil reset Accessibility <allowlisted-bundle-id>` (strictly `io.aerogrid.daemon[.debug]`, disabled unbundled) requires user confirmation and runs ONLY after clean 6-step shutdown restores 100% of hidden windows (`all_restored()`).

---

## 8. Linux Backend Specification (`aero-backend-linux-x11` & `aero-backend-linux-wayland` — Target #2)

### 8.1 Backend Auto-Detection, Session Startup & Zero-C-X11-Link Packaging
1. **Strict Backend Selection Order (Prevents Killing GNOME/KDE-on-X11!):**
   1. Explicit `--backend (x11|gnome|kde|mock)` / `AEROGRID_BACKEND`.
   2. Explicit `--display <d>` → **`aero-backend-linux-x11`** (never hijacks host GNOME/KDE D-Bus when testing against Xvfb/Xephyr!).
   3. Bounded (`<= 1 s`) Session D-Bus `NameHasOwner` probe (skipped cleanly when `DBUS_SESSION_BUS_ADDRESS` and `$XDG_RUNTIME_DIR/bus` are absent): `org.gnome.Shell` owned → **GNOME bridge** (Wayland & GNOME-X11, loads `[os.linux.gnome]` config profile); `org.kde.KWin` owned → **KDE Plasma 6 bridge** (Wayland & Plasma-X11, loads `[os.linux.kde]` config profile).
   4. `WAYLAND_DISPLAY` set without GNOME/KDE → exit `2` with actionable unsupported-compositor message.
   5. `DISPLAY` set → **`aero-backend-linux-x11`** (refusing `--replace` against `gnome-shell`/`kwin_x11` unless `--force`).
2. **100% Pure-Rust X11 (Zero `libxcb` / Zero `libxkbcommon` / Zero `dlopen`!):** `aero-backend-linux-x11` uses **`x11rb::rust_connection::RustConnection`** and queries the live X server keymap directly via `x11rb::protocol::xkb::use_extension` + `xkb::get_map(MapPart::KEY_SYMS | MapPart::KEY_TYPES)` decoded with pure-Rust **`xkeysym`** (fallback `xproto::get_keyboard_mapping` for minimal VNC). Pure-Wayland distros (GNOME 50/51) require zero X11 shared libraries, while X11 users get 100% live `setxkbmap`, `xkbcomp`, and `xmodmap` fidelity!
3. **Session Startup, Crash-Loop Protection, Audio & Tray:**
   - Standalone X11 ships `/usr/share/xsessions/aerogrid.desktop` (`set_login_item` no-ops with notice).
   - Wayland DEs ship `aerogrid.service` (`systemd --user`): `[Unit] PartOf=graphical-session.target`, **`StartLimitIntervalSec=60s`**, **`StartLimitBurst=3`** (strictly inside `[Unit]`, preventing infinite 5s crash-loops bypassing systemd's default 10s/5-burst window!), `[Service] Restart=on-failure`, `RestartSec=5s` (lets 3s bridge auto-restore complete deterministically before respawn). `set_login_item_async` NEVER passes `--now` (avoids self-`SIGTERM` on `start-at-login = false`!), systemd-escapes `%` → `%%` and quotes `ExecStart`, and bounds `systemctl --user` to 3s.
   - Tray: native `PanelMenu.Button` inside `bridges/gnome-shell/`, direct pure-`zbus` `org.kde.StatusNotifierItem` (big-endian ARGB32 `IconPixmap` + `NameOwnerChanged` watcher re-registration) + `com.canonical.dbusmenu` on KDE Plasma 6 (avoiding `Unlicense`-d `ksni`!), silent no-op on standalone X11.
   - **GNOME workspace menu.** Align optional workspace_window_counts and workspace_window_ids with workspaces. IDs are handles already supplied by Shell. Shell resolves tracked windows to application icons locally. Never serialize titles, process identity, app details or paths. Prefer counts when lookup fails or IDs exceed the line cap, then fall back to a flat menu. Old daemons omit the editor capability.
   - **GNOME config editing.** Only the authenticated current GNOME stream after Hello can request EditConfig, OpenAppRules, or AppSettings without a workspace payload. Require an active runtime and an enabled, writable, editor-capable snapshot (EditConfig and OpenAppRules remain allowed while paused). Keep the shared wire action parser and KWin input unchanged. The daemon admits one local dialog at a time and accepts no command, path or setting from the bridge. The user must explicitly save in Zenity or confirm an editor draft. As on Plasma an admitted local edit belongs to the user across lock, bridge restart or disable. Before replacing the source validate the active profile and recheck the original path, contents and symlinks. A disconnected bridge cannot initiate more edits.
   - **Plasma workspace and config menus.** Group occupied workspaces first. Resolve stable IDs against current state and restrict icons to theme names. Group empty workspaces in a submenu. Keep local config actions out of serialized bridge messages. Check the Plasma role, enabled state and read-only mode before dispatch. Run one editor off the Brain at a time. Edit a private draft, validate the active profile and recheck the source and symlink target before atomic replacement. Only request reload after a successful save.
   - **Plasma tray role (#168):** For SNI `Activate` and dbusmenu `Event("clicked")`, require the session bus's unique sender, freshly check `GetConnectionUnixUser(sender)` against the daemon effective UID, then compare `GetNameOwner("org.kde.plasmashell")` with that exact unique sender on the same bus. The final owner lookup is the admission point; no cached authorization, fallback to PID, watcher or host-prefix matching. Fail closed on missing identity, lookup error or 500 ms total timeout. This trusts the current same-user bus role, not executable identity: a same-user process acquiring a vacant role has that authority. Third-party panels and separate connections cannot activate actions. Public menu reads remain available. The KWin bridge's only tray-shaped input is the modal overlay's `ExitModeToMain`.
   - **Wayland Quit:** GNOME `Quit` from the authenticated Shell connection after `Hello` or a Plasma-authorized `Quit` latches a single daemon shutdown request independently of the bounded startup FIFO. Bound initial watcher registration so a stalled watcher cannot hold a published Quit. Require SIGTERM and SIGINT registration before binding IPC. A pending Quit preempts FIFO attachment (even during sustained overflow), IPC startup and submission of startup commands. Stop the actor, drain the coordinator and delegate to the same single bounded restore under `s.lock` as signal shutdown. KWin must count unresolved owned hides in `RestoreSummary.failed`. Retain the WAL on missing or failed confirmation. Read-only Plasma permits only authenticated Quit, skipping restoration and preserving the journal.
   - Linux `VOLUME_CONTROL` (`aero-backend-linux-common`, wired into X11, GNOME, and KDE): zero-FFI PipeWire/PulseAudio runner invoking `wpctl` (`-l 1.0`, `0.0625+`/`0.0625-`) with automatic `pactl` fallback on `NotFound` OR non-zero exit (Rust-side `0..=100%` clamp), always forcing `LC_ALL=C`/`LANG=C`, unmuting on `Up` / `Set(> 0)`, bounded to `1.0 s` on a dedicated off-worker serial queue (max backlog 8 — never blocking `aero-x11-worker`!).

   - **KDE deployment:** Reinstall and reload the matching KWin bridge before using this release. Older scripts can falsely report zero failures; there is no version negotiation for that reply. A missing initial handshake, timeout, or replacement snapshot discarding an outstanding restore is unconfirmed: preserve recovery evidence and leave any surviving script's disconnect fallback active. Subscribe before watcher registration and bound each attempt off the startup path. Never cancel startup after tray export. Do not seed shortcut replay in read-only mode. At terminal restore, deactivate the replay cache and invalidate queued binding generations under the same lock as snapshot preparation. Serialize best-effort shortcut cleanup behind any in-flight registration within the restore deadline.

   - KWin desktop pinning begins only on an active runtime configuration. Terminal `RestoreAll` and the disconnected recovery timer release desktop pinning and the modal overlay before restoring owned hides.

### 8.2 Linux X11 Backend (`aero-backend-linux-x11` — 100% AeroSpace Parity)

**Minimize fence (#136).** X events can run before an already submitted layout.
Prepare a distinct nonzero random token before the grab, verify the current marker under a server grab,
transfer focus before unmapping, set checked iconic/hidden properties, and
check actual map state. Unmap only a mapped client, recording the exact echo
sequence, and verify unmapped. Replace `_AEROGRID_WINDOW_LIFETIME` with a
checked write and exact readback under that grab. Update tracked state before
release. Fail closed on unverifiable identity; never acknowledge a partial
handoff or run old operations after an ambiguous replacement. Reject stale
Stage A/B and focus independently before mutation; continue siblings and use
the existing focus fallback before hiding an outgoing focused window. Direct
disabled/read-only restore keeps the new epoch. No IPC, disk access or event
delivery under the grab. A lost write acknowledgement is reconciled by exact
marker readback; if that too fails or the handoff aborts after unmapping,
quarantine native mutations for that adoption. Never authorize a map from
uncertain state. Preserve the iconic state of a previously visible client
without a journal (the user requested minimize); retain the old WAL for a
workspace-hidden client. Real destruction/re-adoption resolves quarantine.
Cancel deferred maps (including a 4096-event scan deferral) on minimize and
withdrawal, even when a synthetic withdrawal predates the adoption boundary.
Suppress `FocusApplied` on failed native lifetime verification (#146). Park
focus before hiding the outgoing focused client; otherwise leave focus alone.
If minimize interrupts the client's native drag, release the pointer and emit
`BridgeDragCancelled` before grabbing the server, even if verification later
fails. Never commit the interrupted drop (#149).
Genuine new MapRequest adoption replaces any previous valid marker
with a fresh token, unlike startup/takeover adoption. Route maps of existing
clients by tracked ownership before inspecting mutable window type or struts.
Ignore fullscreen while minimized, including stale RPC results; only explicit activation may restore.
Treat recovery retirement completion (or proven token mismatch/absence) as
positive acknowledgement. Keep bounded retry state until then; a matching
conflict must still block the entire WAL-dependent hide batch.

**Dependent hides (#155).** While an earlier minimize retirement is pending,
defer that handle's next hide before staging geometry, ownership or WAL entries.
Track the current successor token, not a cached hide. Independent siblings
can still hide. Count overlapping retirements per handle and check both new
and carried hides. After the last attempt, retain its receipt until success
or until the coordinator releases its last reference. Dropped work is not an
acknowledgement: terminal failure only permits a fresh ordinary solve, still
subject to the exact-token WAL conflict check. Coalesce releases into a timer
solve, preserving unrelated retry budgets. Revalidate the current successor
and live layout after thaw; discard obsolete intent on reversal, destruction,
another minimize or disable. Keep retirement bookkeeping bounded even when
admission fails.
On reaching the map verification scan limit, defer rather than discard the
request. Coalesce by XID, cancel on destruction (even before the adoption
boundary), and revalidate after the FIFO drains with a fresh server grab.

1. **ICCCM §2.8 Ownership, Bind-First `--replace` & Clean Shutdown (`C4`/`C5`/`H4`):** Mapped 1×1 `WindowClass::INPUT_ONLY` offscreen `wm_check_win` (`x = -1, y = -1`, `override_redirect = true`) so `reset_focus_to_desktop()` can call `SetInputFocus(POINTER_ROOT, wm_check_win, fresh_ts)`. Real server timestamp via zero-length `PropertyNotify`, `WM_S{screen}`, `--replace` `DestroyNotify` wait (5s). Validate socket policy and attempt non-blocking `IpcServer::bind` first: on success sweep WAL before `SubstructureRedirect`; on errors other than `AddrInUse` fail without evicting the live WM. On `AddrInUse`, `X11Backend::claim` acquires `WM_S{screen}` so A yields on `SelectionClear`, broadcasts `MANAGER` and selects `SubstructureRedirectMask | SubstructureNotifyMask` (catching `BadAccess`). Bind IPC with bounded 5s retry and replay leftover WAL on that connection before `start_claimed`. Revalidate ownership under `GrabServer` and use `QueryTree` as the sequence boundary for old lifecycle notifications. Adopt `VIEWABLE` clients and retain already marked, iconic, EWMH-hidden clients as native-minimized for pager activation. Unowned iconic clients stay unmapped until a genuine `MapRequest`. Fence each request under a checked server grab: reject a queued subsequent destruction for the same XID, preserve unrelated FIFO events, and fail closed if 4096 buffered events prevent verification. Never delete a replacement WM's root properties on `SelectionClear`. Standalone `SIGTERM`: stop Brain → `wait_in_flight_idle()` → fence disk publication → reconcile durable and in-memory entries → checked teardown and root cleanup → watchdog `b'C'` only on verified success before releasing `s.lock`.
2. **Full Event & Error Loop:** Single-threaded X11 I/O worker calling `wait_for_event_with_sequence()` + 64-bit `BTreeMap<u64, PendingOp>` correlating async `BadWindow`/`BadMatch`/`BadAccess`/`BadValue`. Handles `MapRequest` (map `DOCK`/`DESKTOP`/overlays; classify via `aero-classify::x11`; unminimize via Brain rather than bypassing it), `ConfigureRequest` (honor for `Floating`; reject for `Tiling`/`Fullscreen` + mandatory **ICCCM §4.1.5 synthetic `ConfigureNotify`**), and auto-hiding dock `UnmapNotify` strut removal.
3. **ICCCM/EWMH, Struts, Fullscreen/Minimize & DPI:** Bulk `atom_manager!`; `_NET_SUPPORTING_WM_CHECK`, dynamic `_NET_SUPPORTED`, `_NET_CLIENT_LIST*`, `_NET_ACTIVE_WINDOW`, desktop arrays (`_NET_NUMBER_OF_DESKTOPS`, NUL-terminated `_NET_DESKTOP_NAMES`, `_NET_CURRENT_DESKTOP`, cached per-window `_NET_WM_DESKTOP`) synced to sorted `LogicalWorkspaceName`s; incoming `_NET_CURRENT_DESKTOP`, `_NET_WM_DESKTOP` (re-asserting authoritative desktop on `0xFFFF_FFFF` / out-of-bounds), `_NET_CLOSE_WINDOW`, and `_NET_ACTIVE_WINDOW` (`source == 2` routed through Lane 2 `ExternalActivateWindowRequested` so hidden/minimized windows map before focus; `source == 1` sets `DEMANDS_ATTENTION`, cleared on `FocusIn`); **publish `4 * N`-cardinal `_NET_WORKAREA` strictly on single-monitor setups and delete/omit `_NET_WORKAREA` on multi-monitor setups** (matching i3). Root-relative `_NET_WM_STRUT_PARTIAL` against RandR 1.5 `get_monitors(root, true)` (60ms hotplug debounce); `Xft.dpi / 96.0` into `MonitorInfo { coord_space: Physical, scale_factor }`. All 4 ICCCM §4.1.7 focus models with monotonically advancing real timestamps (100ms Globally Active fallback), `WM_DELETE_WINDOW` / `kill_client`, `_GTK_FRAME_EXTENTS` shadow compensation (`border_width = 0`), ignore terminal `size_increment` when tiling. Real `set_native_window_state_async` (`SetFullscreen` & `Minimize`) and `WM_CHANGE_STATE(IconicState)`: on X11, `NativeFullscreen` windows hide/unhide via `X11Unmap` + WAL on workspace switch and resize cleanly to monitor `rect` (`StackMode::ABOVE`, no CSD shadow expansion), while `Minimize` shares one focus-before-unmap helper pushing `ignore_unmap_seqs` strictly when transitioning from mapped → unmapped.
4. **Hiding, Focus-Before-Unmap, `_NET_WM_MOVERESIZE` Drag & Input:** `UnmapWindow` + `WM_STATE = IconicState` + `_NET_WM_STATE_HIDDEN`. **Always transfer native focus to incoming visible window (or `wm_check_win`) BEFORE `UnmapWindow` on an outgoing focused window.** Never select `StructureNotifyMask` on client windows; `ignore_unmap_seqs` absorbs real (`server_generated()`) echoes while synthetic (`!server_generated()`, `XWithdrawWindow`) and `DestroyNotify` always unmanage. Dynamic `NumLock`/`ScrollLock` discovery; per-mode `XGrabKey` resolved from **`logical_key`** via pure-Rust XKB Group-0 `GetMapReply` + `xkeysym` (reloaded on `MappingNotify`/`XkbMapNotify` and live `use_physical_preset` config reload; `held_keys` timestamp-guarded and cleared on `FocusIn(UNGRAB)`/`FocusOut(GRAB)`); `GrabButton(Button1)` exclusively on unfocused windows (raising clicked floating windows) + unconditional RAII `AllowEvents(REPLAY_POINTER, event.time)` + `flush()`; `EnterNotify` filtered strictly on `mode == NORMAL && detail != INFERIOR && seq > last_warp_seq && active_drag.is_none()`. Interactive drag-to-resize & drag-to-swap via EWMH `_NET_WM_MOVERESIZE` (directions `0..=8` + cancel `11`; no unconditional `Alt/Super+Button` root grabs): gates on `wm_active`, `button <= 5`, non-hijack of another window's active drag, `GrabPointer(CURRENT_TIME)` + immediate `QueryPointer` button-down verification + `16px`-outset pointer containment *before* touching focus or raising, visible-coordinate tracking (`_GTK_FRAME_EXTENTS`-safe), 16ms trailing-edge live configure, button-filtered `ButtonRelease` emitting `UserDragEnded { pointer: Some(pt) }`, and full ungrab/restore on cancel/unmap/destroy/hide/fullscreen/RandR/teardown without clobbering `GeometryState::Hidden`.

**X11 session events (#283).** After adoption, poll the shared Linux watchers
in one cancellable Tokio task. Connect to each local Unix bus independently;
neither is a startup prerequisite. Serialize source-mask changes and FIFO
delivery using the Brain clock origin. Stop both watches before Brain shutdown.
These are live signals, not an initial lock-state probe: `LockedHint` requires
login1 to resolve the daemon PID to a session. Wake clears only the sleep bit.
Subscribe to login1 `PropertiesChanged` for `org.freedesktop.login1.Session`
before PID lookup. Keep this sender-scoped rule across owner changes. Read
sleep, owner and lookup messages in bus order; never wait for the session
reply to process sleep. During the 1 s lookup, retain the last two distinct
hint transitions per path (first 64 paths, up to 512 bytes each); replay only
those matching the exact PID path
from the current unique owner and request serial. Discard unresolved hints
on timeout or owner change and resolve again for each new owner.
While frozen, `debug-windows` reports `x11_session: locked` or `x11_session: grace`.
Loss of a service or bus is not proof of unlock: keep any active bit until an
explicit release. If the bus itself disappears or a replacement service cannot
release the original source, restart AeroGrid after unlocking.

### 8.3 Linux Wayland Backend (`aero-backend-linux-wayland` + DE Bridges)

Offline upgrade only. Disable the old service and both old desktop bridges, confirm window restoration and exit of the old daemon and watchdog, then log out. Never enable both generations together. Use distinct new D-Bus names, shortcut component and GNOME socket.

Shared `#![forbid(unsafe_code)]` async-configure reconciler (`250 ms` client-commit settle ceiling < Brain's `500 ms` `ASYNC_CONFIGURE` deadline) + `aero-classify::wayland` (orthogonal `{ base_decision, is_fullscreen }`, empty KDE `activities == []` = all activities, Plasma 6 overlays/KRunner/internal windows, `0`/`INT_MAX` size hints, GNOME `is_attached_dialog`, Firefox PiP, `.desktop` suffix stripping) + `first-frame` settling queue (newly created windows only, `250 ms` fallback) + Linux lock watcher subscribing to `org.freedesktop.login1.Session` `LockedHint` (`PropertiesChanged`), `PrepareForSleep`, `org.gnome.ScreenSaver.ActiveChanged`, and `org.freedesktop.ScreenSaver.ActiveChanged`.
- **Wayland lock ordering (#30).** Poll the session and optional system bus watchers in one Tokio task. Each mask transition, synchronous unlock hook and event delivery completes before either watcher applies the next transition. This preserves observation order without assuming a global clock across buses. A disconnected watcher must leave the other running.
- **Atomic Disconnect/Unlock Resync (`BridgeReconnected`):** Bridge EOF/disconnect NEVER emits `WindowDestroyed`. On bridge `Hello`/reconnect (e.g., after GNOME screen-lock `disable()`→`enable()`, `> 3 s` auto-restore, or KWin script reload), the backend diffs `live_handles` against previously tracked windows, emits `PlatformEvent::BridgeReconnected` so Brain clears `hidden_handles`, `last_dispatched_*`, and `GeometryEchoFsm` (unconditionally re-hiding inactive workspaces with `skipNextEffect` and pruning windows closed while locked), and immediately replays cached `(mode, CompiledKeymap)`, `TrayMenuState`, and `RuntimeBackendConfig` independent of Brain's dirty-diff. On `SessionUnlocked` while disconnected, marks `refresh_pending = true`.
- **Fullscreen & External Unminimize Contract:** Wayland `ShowAndMove` targeting a natively fullscreen window restores only a bridge-owned hide without mutating `move_resize_frame`/`frameGeometry` and emits `ApplyOutcome::Applied`; external unminimize of a handle in `hiddenByAerogrid` emits `PlatformEvent::ExternalActivateWindowRequested` (switching workspaces cleanly instead of dropping the event).
- **GNOME minimize notifications:** A readable duplicate preserves confirmed ownership. An unreadable external notification may be a delayed echo or a user restore. Release ownership and pending echoes rather than undo a later user minimize; do not report an unobserved state. This differs from an unreadable setter result without a notification, which retains registration-scoped evidence for recovery.
- **Minimize ownership (#89):** GNOME Hello and both KWin snapshots report `hidden_by_aerogrid` per window alongside the compositor minimize bit. Acquire ownership only on a successful bridge minimize, retain it across repeated hides, and never let stale show, focus or recovery commands restore a user minimize. The backend excludes owned hides from native minimization. When ownership is reported for the full snapshot, Brain reconciles user minimization before fullscreen in the single reconnect layout batch, preserving tiling/floating restore kind. Legacy snapshots without ownership still support initial adoption and unminimization but cannot infer a new user minimize for an existing window.

- **GNOME reconnect (#118):** Serialize decoded frame delivery against authenticated stream replacement, cancel the old writer and replay cached active/inactive state in sender order. Fast reconnect can cancel the three-second recovery timer with workspace hides still owned. Use §6's guarded per-client restoration, not global recovery on inactive config (which also occurs in read-only mode). No bridge wire change.
- **GNOME replay ordering (#142, #148):** On first Hello or explicit reconnect, enqueue runtime config, tray and bindings under the same sender lock as live cache updates before publishing `BridgeReconnected`. Release that lock before callbacks. The bounded writer expands the admitted keymap and physical preset; only successful live admission registers an RPC. A full or closed sender preserves the prior mode and map for rejected foreground commands, but retains desired background updates for reconnect. Ordinary same-stream refresh does not replay.
- **GNOME pressure correction (#161):** A rejected background main/ungrab or full corrective replay after foreground failure sets one lease-local retry bit. After ordinary dequeue, recheck the epoch and append the committed map at the FIFO tail under the sender lock, using a replay receipt, never completing the failed RPC twice. Keep retrying on dequeue if capacity is stolen. Successful binding admission, newer desired background state or retirement supersedes the bit. A later foreground timeout or rejection after admission must re-arm it if correction again encounters a full queue.
- **GNOME binding replay receipts (#144):** Track one admitted `(token, mode)` per stream. First replay uses zero, subsequent replays use `2^52..2^53` (exclusive upper bound, distinct reply type from title probes). Live binding tokens use `1..2^52`. The extension echoes token and mode unchanged. Only a matching first reply consumes the receipt; only failed non-main replay requests modal exit. Successful live admission or stream retirement invalidates the receipt; queue rejection and ordinary refresh do not. Check freshness under the sender lock at reply consumption and again at Lane 1 reduction (§6.2).
- **GNOME live RPC replies (#154):** Match each admitted token to its reply kind and, for bindings, its exact requested mode on both success and failure. Ignore mismatches without consuming the request. Under the sender lock, remove each match once; stream retirement fails each remaining request once with `BridgeDisconnected`.

**KDE modal capture (#310).** Capture bare keys only after the current popup owns keyboard focus. Disarm before hiding. On loss of focus, close, timeout or reconnect, retire the pending request or exit the admitted mode once. Delayed replies must not restore a superseded keymap. Resolve a popup key only against its admitted registration token and mode, including when the key follows the acknowledgement in the same batch. Exclude the internal overlay from managed windows without excluding unrelated untitled clients.

#### A. GNOME Shell ESM Bridge (`bridges/gnome-shell/`, GNOME 46–51, EGO-Compliant)

- **Confirmed recovery (#166):** Snapshot owned window lifetimes and recheck ownership before unminimizing. Count only confirmed live minimized-to-visible transitions, including a synchronous notification followed by an exception. Destruction is neither a restore nor a failure. Report all remaining live ownership in `RestoreSummary.failed`, including refusals and replacement hides. `RecoverWindows() → u` returns the count only on complete success; otherwise return a D-Bus error. Retain the journal on failure and retry only still-owned hides.

- **Configure evidence (#123):** Arm each non-fullscreen GNOME move without an initial observation. At 250 ms remove the expectation and emit `Applied` only with a real readback or geometry sample, including divergent frames. Silence leaves the 500 ms Brain deadline in charge (§6.3 B). KDE retains its initial target fallback pending [#124](https://github.com/accolver/aerogrid/issues/124).
- **Listener recovery (#129):** Retry transient UDS accept errors with cancellable exponential backoff (25–500 ms, reset on accept), preserving the authenticated session until a replacement passes fresh peer verification. On EOF, replacement, invalid listener or shutdown, retire the owning epoch exactly once: clear outbound and configure state, release restore waiters, cancel the gesture and fail pending RPCs without destroying windows. A racing bindings send may report failure only if it wins removal of its pending token.

- **Legacy probe pressure (#119):** Give `FetchTitles` liveness checks a separate FIFO (4096 distinct IDs including 256 active; warn and defer excess to the next lifecycle snapshot). Share one writer fairly with normal commands. Start the 1.5 s deadline only after a complete write. Retry once on timeout; a late matching null for the retry permits one last fresh check on demonstrated transport progress. Never destroy on timeout or late evidence. Keep late second tokens within the same bound, outside the active slots. Coalesce newer reports during an active query into one follow-up if still live. Use process-unique exact tokens, invalidate all stages on lifetime changes, and cancel both stream halves before installing another session. No forced refresh: preserve unrelated configure and disable/restore tracking.
- **Window lifetime (#109):** A throwing `ShowAndMove` is not evidence of destruction. Keep recovery ownership through unminimize and leave configure settlement to observations/deadlines. Unmanaged or absent entries report `WindowDestroyed`, independent of outstanding generations. Older bridges also sent `WindowGone` on transient failures: verify those ambiguous reports via bounded, connection-local `FetchTitles` requests (unique JS-safe tokens, 1.5 s deadline). Only an explicit null for the single queried ID confirms absence; an empty title is live. Invalidate probes on Hello, creation, destruction or disconnect. Serialize incoming dispatch with connection replacement so a retired reader cannot destroy a replacement window.
- **Outbound overflow (#86):** Finish the in-flight NDJSON line using `GLib.Bytes.new_from_bytes` for short writes. At 256 waiting frames retain only ordered token replies (including token zero) and `ExitModeToMain` notifications; suppress further ordinary events and actions until those controls drain. Backpressure the command reader at 255 waiting frames (each synchronous command produces at most one reply), reserving the final slot for modal exit and coalescing only adjacent exits. After overflow, fence new commands until the writer samples current windows and monitors and starts `Hello(is_reconnect: false)` on the same stream, cancelling manipulation without a drop, binding replay or gesture serial reset. Never replay lost hotkeys. An unencodable recovery snapshot fails the stream; never truncate authoritative state or reset reconnect backoff and the restore deadline before initial snapshot encoding succeeds.
- **EGO-Compliant `"user"` Session Mode (NO `unlock-dialog`!):** Omit `"session-modes"` from `metadata.json` so EGO review & `shexli` pass cleanly without lock-screen rejection. `disable()` executes **unconditional, synchronous full teardown**: disconnect all window/display/workspace signals **strictly before** un-minimizing `hiddenByAerogrid` (preventing spurious events during lock), destroy `PanelMenu.Button` (`destroy(); = null`), clear every `allowKeybinding(name, NONE)` before `ungrab_accelerator(action)`, `Main.popModal(this._modalGrab)`, unexport `/org/aerogrid/GnomeBridge`, cancel `Gio.Cancellable` & timers, close `aerogrid-gnome.sock`, AND unconditionally un-minimize `hiddenByAerogrid` with `Main.wm.skipNextEffect(actor)` (guarded on `win.minimized && actor !== null`). `Gio._promisify` runs strictly at top-level module scope.
- **Authenticated Bounded IPC & Crash Recovery:** Rust binds `$XDG_RUNTIME_DIR/aerogrid/aerogrid-gnome.sock` (`0600`) strictly **after** `IpcServer::bind` holds `s.lock`, via a dedicated `#![forbid(unsafe_code)]` `BridgeSocketGuard` (`rustix::fs` `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, never touching `s.lock`). Authenticates every connection via `UnixStream::peer_cred()` (`uid == geteuid()`, `pid > 0`, `pid != self_pid`) matched against a **fresh** `org.freedesktop.DBus.GetConnectionUnixProcessID("org.gnome.Shell")` call, tagged with monotonic `conn_epoch`. Extension reads fixed **`64 KiB` chunks via `Gio.InputStream.read_bytes_async` into a strict `1 MiB`-capped `Uint8Array` accumulator** (NEVER `Gio.DataInputStream.read_line*`, which has no max-line cap and risks `gnome-shell` OOM!). On socket EOF persisting **`> 3 s`**, extension auto-restores `hiddenByAerogrid`, pops modals, and ungrabs accelerators. Exports `/org/aerogrid/GnomeBridge` (`org.aerogrid.GnomeBridge.RecoverWindows() -> u`) directly on GNOME Shell's own bus (`org.gnome.Shell` — zero separate bus name squatting!).
- **`compat.js` & Window Ops:** Isolates GNOME 46–51 differences: `Mtk.Rectangle`, `getMaximizeFlags(win)` (`get_maximize_flags()` / `maximized_horizontally|vertically` properties on 46–48; `get_maximized` presence selects the legacy unmaximize signature only), safe `unmaximize(win)` (`flags === 0 || !win.get_compositor_private()` guard + `set_unmaximize_flags(flags)` on 49+ preventing partial edge-tile stuck states & Mutter 49–51 `SIGSEGV`!), and `(global.stage.context?.get_backend?.() ?? Clutter.get_default_backend()).get_default_seat()` (NEVER `global.context.get_backend()`!). Uses `get_frame_rect()`, pins non-sticky windows to workspace `0` + snaps `active-workspace-changed` back to `0` while `wm_active`, marks `is_xwayland = (get_client_type() === Meta.WindowClientType.X11)`, uses `pendingMinimizeOps` per-window counter map + `Main.wm.skipNextEffect(actor)`, filters `grab-op-begin`/`end` to managed `MOVING|RESIZING_*` ops emitting `global.get_pointer()` on drop, and passes microsecond `GLib.get_monotonic_time()` to `virtualPointer.notify_absolute_motion`.
- **Hotkeys & `Main.pushModal`:** Canonical `<Control><Alt><Shift><Super><GdkKeysym>` formatter + explicit `Meta.KeyBindingFlags` (`NONE` repeatable, `IGNORE_AUTOREPEAT` one-shot) + `action !== Meta.KeyBindingAction.NONE` guard + `Main.wm.allowKeybinding(name, Shell.ActionMode.NORMAL)` (always cleared to `NONE` before `ungrab_accelerator(action)` and in `disable()`). Observe `notify::shortcuts-inhibited` on `Meta.Window` (not `Meta.Display`). Modal mode mounts a `reactive: true` `St.Widget` in `Main.layoutManager.uiGroup`, verifies `Clutter.Grab` seat state before emitting `ModalAck { ok }`, masks `LOCK_MASK | MOD2_MASK`, gates repeats via `Clutter.EventFlags.REPEAT`, dismisses on outside clicks, and arms a `500 ms` local `Escape` failsafe. Failed background modal transitions fall back `active_mode` to `"main"` via typed `BgRpcKind` (never misattributed as `start-at-login` warning).
- **First-frame admission (#127):** Track each new lifetime immediately for title probes and unmanaged cleanup. Initial, reconnect and same-stream `Hello` (including overflow recovery) sample all eligible entries immediately, excluding only never-admitted pending entries. Existing usable windows at enable and minimized or owned clients remain eligible; a visible zero-sized client encountered during enable follows new-window settling. Never withdraw an admitted lifetime for a later zero frame. For a new visible client require positive frame dimensions and either first frame or the 250 ms fallback. If geometry is still empty, admit on subsequent usable position/size notification without polling; minimization also ends the wait. Retired callbacks cannot act on replacement entries. Commit eligibility once before workspace pinning or attempting `WindowCreated`, including offline and under backpressure. Suppress reentrant geometry during publication: creation samples the post-pin frame, and a dropped delta is covered by the next snapshot. No extra focus commands or layout retries.

#### B. KDE Plasma 6 KWin Bridge (`bridges/kwin-plasma6/`, Plasma 6.0–6.6+)

**Steam Friends.** KWin reports the main Steam client and Friends List as normal `steam` windows. Default only the exact `steam` / `Friends List` pair to floating in Stage 2. Do not match title substrings or change explicit layout overrides.

**Chromium extension dialogs.** KWin can report an extension as a normal, resizable window. A 32-letter app ID alone cannot distinguish it from a PWA. At KDE backend startup, index only extension directory names in standard native and Flatpak Brave, Chrome, Chromium and Edge profiles (`Default`, `Profile N`). Use bounded no-follow directory traversal off the Brain, with a 250 ms wait limit and ordinary classification on missing evidence. Never read extension files or expose the index over IPC. Use the same immutable browser/package/profile-specific index for initial, reconnect and live classifications. A match defaults to floating in Stage 2 only, preserving hard exclusions, native fullscreen and `on-window-detected` layout overrides. This identifies extension-owned top levels, not popup intent. Disabled or stale directories may remain; restart the daemon to refresh the index after installation or removal.
- **Late direct readback:** After silent expiry, forward the first offered current-generation `FrameApplied` as `LateConfigureReadback`. Only a matching `Applying` generation and rectangle before Brain's deadline can settle. This neither renews the bridge timer nor synthesizes pointer activity or another `Applied` outcome.
- **Configure evidence:** Dispatch supersedes the prior expectation. Only the first non-superseded `PollCommands` offer starts a non-fullscreen move's 250 ms timer, with no initial observation. Emit `Applied` on convergence or with an actual divergent frame on expiry; silence leaves Brain's deadline in charge. Replay cannot renew the timer. Serialize expiry publication with snapshots and batches. Handshake, destruction and `RestoreAll` retire expectations; in-band resync preserves live generations and deadlines independently of ACK pruning. Fullscreen uses direct readback.
- **Capture order:** `WindowGeometryObserved.tx_gen` is an optional JS-safe integer. The bundled script stamps each signal at the frame write (0 before the first write or after handshake). This orders buffered samples, not native commit serials. Legacy scripts omit it and retain delivery-time attribution. Reject pre-offer and mismatched frames before observation. Preserve the generation through `PlatformEvent::ConfigureGeometryObserved` into Brain's coalescing lane, including while a newer plan awaits dispatch. Keep the latest show/hide generation through silent exhaustion for `WindowGone`; clear on replacement, destruction or remap.
- **Pure `X-Plasma-API=declarativescript` (`metadata.json` with nested `KPlugin.Id: "aerogrid"`, `contents/ui/main.qml`, `import org.kde.kwin as KWin`):** Uses PascalCase **`KWin.Workspace.*`** and dedicated `KWin.DBusCall` objects (`pollCall`, `pushCall` 16ms frame-coalesced, and serialized `cleanupCall` for 3s disconnect recovery).
  - Enumerate existing windows through the QML list property `KWin.Workspace.windows`. Only the standalone JavaScript recovery script uses `workspace.windowList()`; that method is absent from the declarative wrapper in KWin 6.3.
  - KWin windows outlive script reloads. Retire each registration on window removal and disconnect its exact signal handlers. On script destruction, invalidate queued callbacks and deferred focus before disconnecting listeners, then restore hidden clients while their window references remain available.
  - Snapshot registration and ownership before any native setters, including flag repairs during recovery. A setter may synchronously replace a sibling or change the handshake, so fence the original generation, live window, snapshot floor and daemon epoch before publishing hide or release evidence. Never let a recovery pass consume a newer hide installed by a repair.
  - A reconnect can reuse the saved flags object and the same numeric hide generation. Stop a recovery pass, including manual flag repair and `RestoreSummary` publication, when its starting script lifetime, snapshot floor or daemon epoch changes. On epoch replacement discard unsent layout and recovery receipts before stamping another batch, preserving native lifecycle and grab events. A teardown pass starts with the script already retired and may still return manual access.
  - KWin desktop pinning begins only on an active runtime configuration. Terminal `RestoreAll` and the disconnected recovery timer release desktop pinning and the modal overlay before restoring owned hides.
  - Fence recovery, deferred modal focus and each asynchronous disconnect cleanup step against reconnect, even if an already-issued poll succeeds without changing the epoch or snapshot floor. Keep the cleanup slot until its outstanding reply arrives so a stale callback cannot consume a newer cleanup's state.
  - Admit live shortcut updates under the same lock as snapshots: reserve the registration generation, publish the mode and keymap, and enqueue the overlay transition together. A later snapshot can supersede a registration only with the current cache. Keep D-Bus work outside this lock.
  - At terminal `RestoreAll`, fence further binding and runtime updates, clear cached bindings and native dispatch, mark the cached runtime inactive and invalidate queued shortcut replays under the snapshot admission lock. Serialize daemon-side cleanup behind any registration already in progress. Restoration and cleanup share one absolute deadline; an early restore reply must not shorten the time available to unregister shortcuts.
  - **KWin show receipts (#177):** With `KWIN_SHOW_RECEIPTS`, retain `WaylandMinimize` recovery entries through disable, reconnect, Stage A submission, poll ACKs, geometry settlement and `WindowGone`. Carry pending native shows into superseding plans and topology changes. Restore surviving tracked targets with fresh generations even on disabled reconnect, without moving already visible clients. Preserve prior hidden intent on failed re-hide. Only a floor-negotiated, numbered, authenticated `FrameApplied` with explicit `restored_hide` (the original hide generation) for the latest offered unhide can confirm visibility. Check the live QML registration, window object, daemon epoch, generation, absence of owned minimize and saved skip-flag readback after native writes. Missing or rejected feedback leaves evidence intact. Keep geometry settlement independent of visibility.
  - Retain the original flags and latest successfully applied hide generation on the live registration after release so a superseding show can report a verified release. A successful repeated hide replaces the token, never the original flags. A failed repeat leaves the prior token intact; a mismatch retains the journal. Never infer this token after replacement. Keep failed flag repair separate from authority to unminimize, retry on subsequent show and bounded disconnect recovery, and preserve user minimization. Only a fenced native removal retires a registration; snapshot omission and classification changes are not proof. A definitive removal can match tracked identity after `WindowGone` has removed the model node.
  - Match the monotonic UUID handle, current Brain generation, pending show/topology, process identity and newer WAL sequence under serialized staging. A new hide invalidates the pending release. Only successful journal replacement retires tracking; definitive destruction of the matching registration can also release it. No bulk prune or synthetic geometry acknowledgement substitutes for native evidence.
  - At shutdown a nonempty KWin journal requires per-window UUID and hide-generation proof in the current numbered `RestoreSummary.releases` after offering `RestoreAll`; an empty replacement script cannot certify earlier hides. Fence outstanding renames and require a verified on-disk match to this writer's sequence, daemon PID and exact entries before unlink. Serialize retirement behind an outstanding hide commit. On a failed re-hide retain the previous journal independently of assumed visibility and allow one automatic retry after 100 ms, preserving unhide intent on a switch back.
  - KWin keeps its own retry budget per continuous hide intent. An authenticated in-stream FullSnapshot emits the internal KWinFullRefresh event, preserving delayed and spent budgets for matching handles with the same PID and process start. Interrupted attempts are re-solved with fresh authorization. A handshake still resets the budget. After a current WAL failure, schedule a fresh solve after 100 ms. Only if that retry itself misses the coordinator acknowledgement deadline, allow one final fresh solve after 500 ms (#290). A timely write or join error on the retry exhausts the budget. Neither a late publication nor a late acknowledgement authorizes dispatch. Every attempt requires a new, timely WAL commit. Carrying an in-flight attempt across supersession preserves its budget. Unrelated refreshes and earlier sibling deadlines cannot spend it. Commit the KWin tracking generation only at the final Stage B dispatch decision; a superseded disk write alone never changes release authority. An unmatched disk image fails shutdown verification. A `WindowGone` for an older command cannot remove a newly staged hide. Retain pending shows across interactive drag; a current native release with an older hide token stops redundant show retries but cannot prune. A failed prune keeps the tracked entry for renewed proof on reconnect, another show or definitive retirement. Run the shutdown disk fence off the async worker.
  - Carry an optimistic hide whose generation has not reached Stage B into an independently necessary successor, including a queued storage retry. A rolled-back hide remains subject to its deadline and budget. If the first hide was canceled before staging, current offered show feedback can retire the provisional show request only when the coordinator has no tracked entry. This never prunes the WAL.
- **QML-Safe `s -> s` `PollCommands` (`&self` Lock-Free Waiter) & Fresh D-Bus-PID Auth:** `zbus` service `org.aerogrid.KWinBridge` declares **all `#[zbus::interface]` methods with `&self`** (short-lived `Arc<Mutex<KWinBridgeState>>`, never held across `.await`, avoiding `zbus` `&mut self` write-lock deadlocks!) and authenticates every call via fresh `GetConnectionUnixUser(sender) == geteuid()` AND `GetConnectionUnixProcessID(sender) == GetConnectionUnixProcessID("org.kde.KWin")` (NixOS-safe & KWin-restart-safe!). Pure QML-native string signatures avoid QV4 `i`/`d` vs `t` and `QDBusArgument` mismatches:
  - `PollCommands(s request_json) -> s response_json` (JSON encodes `bridge_instance_id`, `daemon_epoch`, `last_ack_seq`, `next_seq`, `superseded`, `resync_required`, `commands`), backed by a 256-entry `VecDeque` replay buffer, instant oneshot supersession, and a **12 s** server-side heartbeat ceiling (`<` KWin's 25 s `DBusCall` timeout!).
    - At admission, cap each acknowledgement at the highest sequence already offered to this script in a non-superseded reply (including resync). Queuing a command does not offer it. A full reconnect resets replay and offers fresh config at a new sequence. Every accepted poll supersedes earlier waiters, even after wakeup or a same-script reconnect. Recheck the poll generation under the replay lock before taking a delayed reply. Publish accepted event batches and reconnect snapshots serially, outside the replay lock.
    - KWin sends optional `batch_seq` (1 through 2^53−1) per serialized `PushEventBatch`, independent of gesture identity. Retry the identical payload at most three times, keeping later events separate. Within an authenticated script and daemon epoch, acknowledge a retry of the latest accepted sequence without repeating any effects. Reject older sequences and unnumbered batches after opt-in. Gaps are valid after abandoned calls.
    - A reconnect poll reserves a fresh `batch_floor` from the same counter (0 through 2^53−1). At snapshot capture discard prior queued and retry data; preserve later events and ownership of any outstanding D-Bus call until its callback. Fence all batches through the floor under the publication lock, including never-received calls. Reject missing or non-increasing floors for the same numbered script. A new script ID has its own sequence space. Legacy scripts omitting both fields retain legacy behavior; explicit null is invalid.
    - Losing a drag boundary or window destruction (2048-event queue eviction, rejected push or exhausted retries) blocks further pushes and requests one numbered snapshot on the next poll cycle. Do not interrupt the existing long poll or retry abandoned actions. Keep pushes blocked through snapshot acceptance; a new loss after capture requires another snapshot. Ordinary command feedback loss must not trigger a reconnect loop.
  - Only a complete monitor/window snapshot can replace the active script. Retire replaced script IDs for the daemon lifetime (1–128 bytes per ID, 4096 replacements, then require daemon restart rather than evicting IDs). Superseded polls return no commands; scripts back off before retrying.
  - `PushEventBatch(s batch_json) -> b` (`1 MiB` payload & `4096` event cap). After caller verification, accept only the current script instance and daemon epoch. Order publication with handshake replacement, never holding the state lock while delivering events or awaiting a poll. The bridge waits for its initial epoch, discards obsolete feedback on daemon replacement and sends a fresh snapshot. A rejected batch is not replayed under a new identity.
  - `WindowHidden` and refused-hide rollback require the same live registration, transaction and uninterrupted saved flags across native setters. External restore releases ownership even if the user immediately minimizes again.
  - Fence restore and flag release against replacement too. A nested hide on the same window inherits the original user flags under fresh ownership. A retired restore must not report a frame, alter a successor's generation or consume its recovery state.
  - `ShowAndMove` captures registrations, generations and hide owners before the first setter in the batch. Revalidate after restore, desktop pinning, untile, unmaximize and frame assignment. Only the frame write carries the new geometry generation; never acknowledge a superseded move. Script teardown or a new handshake also fences remaining commands in the poll reply.
  - Reconcile the native minimized state before acquiring hide ownership and after writing skip flags. A user minimize before the bridge minimize setter wins even when its notification is deferred.
  - `RestoreAll` snapshots each original owner and generation. On live refusal expose the saved skip flags for manual access while retaining the hide for retry or external restore. Count all outstanding owners, including successors, as failures at reply time; only zero failures permits clean-shutdown WAL removal. On teardown return manual access even without a future retry.
  - Capture focus identity before any hides. Across deferral and activation require the same script, snapshot floor, latest focus generation and live window registration. Acknowledge only exact native `activeWindow` readback (including explicit null for desktop); unresolved non-null identities in either direction are not desktop requests or receipts.
  - Disable, restore (including disconnect) and in-band full snapshots invalidate pending layout focus independently of batch numbering. `FocusApplied.internal_id` is required: a window UUID or explicit JSON `null` for desktop, as already emitted by the supported Plasma bridge. Omission rejects the whole batch with `InvalidArgs` before admission; the corrected batch can reuse its sequence.
- **Exact Plasma 6 `org.kde.kglobalaccel` `zbus` Contract (Avoids KDE Bug #524700 `SIGABRT`!):**
  - 100-key Qt6 encoder (`'A' = 0x41`, `Shift=0x0200_0000`, `Ctrl=0x0400_0000`, `Alt=0x0800_0000`, `Meta=0x1000_0000`, `Keypad=0x2000_0000`), refusing bare non-Function keys when `!kde_modal_overlay`, inspecting `setShortcutKeys`'s returned `a(ai)` for conflicts, and validating `globalShortcutPressed(s, s, i64)`.
  - **Held resize and gaps:** Use KDE’s `globalShortcutRepeated(s, s, i64)` after a matching press, without a timer. Accept owner changes only from the bus daemon and shortcut events only from the current KGlobalAccel owner for the AeroGrid component. Publish repeat eligibility, mode and registration together, including reconnect replay. A replacement registration requires a fresh press. Ignore signals received on the shared connection at or before that action’s `setShortcutKeys` reply, even if delivered to the listener later. Cancel unclaimed repeats on release, owner change or map replacement. Route repeats through `HotkeyRepeat` so Brain rejects stale, locked or busy input and rechecks `is_relative_resize`. Ordinary presses still work without repeat signals.
  - Register dynamic user chords under `"aerogrid"`: `doRegister(as)` → **`setShortcutKeys(as actionId, a(ai) keys, u 0x6 /* SetPresent | NoAutoloading */)`** with **every `(ai)` element padded to exactly 4 ints `[qt_key_combo, 0, 0, 0]`** (prevents `KF6 < 6.8.0` `SIGABRT` crashing `kwin_wayland`!) → `getComponent("aerogrid") -> o` → subscribe `globalShortcutPressed(s, s, x)`.
  - **Serialized teardown:** Exclusive Rust recovery, startup, mode transitions and shutdown use `getComponent("aerogrid")` → `Component.shortcutNames()` → serialized `unregister("aerogrid", action)` per name → `Component.cleanUp()`. `cleanUp()` alone skips `isPresent` grabs. Use `_k_session:<32-hex server GUID>:1.23:mode-main-id-1` for every registration, including before the first poll. KDE excludes session actions from persistence. The GUID separates bus lifetimes and the registering connection's unique name (`:1.23`) cannot be reassigned within one lifetime.
  - **Disconnect authority ([#269](https://github.com/accolver/aerogrid/issues/269)):** After 3 s, QML enumerates the default context and checks `org.freedesktop.DBus.NameHasOwner` once per unique owner. Only a single boolean `false` authorizes unregistering that owner's exact actions. Never issue component-wide `cleanUp()` from QML: replacement registration may precede a poll reply or occur independently. Skip unknown/legacy names. Repeat discovery every 5 s after a completed pass, even an empty one, independently of window retries; a hung daemon retaining its connection is not proven dead. Exclusive Rust startup cleanup handles persistent entries from previous bus lifetimes.
  - Keep general recovery fenced by `snapshotFloor`. Shortcut cleanup instead captures script lifetime, disconnected state, connection identity and daemon epoch. A failed poll advances the floor but proves neither replacement nor owner death. Pause between calls while polling; resume after failure. Cancel on acceptance (including the same epoch), supersession or teardown; a superseded script stays disarmed until accepted. Keep the one outstanding call's slot through its callback, coalescing a later watchdog request until it drains. A paused continuation without a call can retire immediately.
  - Omit `POINTER_WARP` and `POINTER_QUERY`. Enable `MODAL_SINGLE_KEYS` when `[os.linux.kde] modal-overlay = true` (`RuntimeBackendConfig.kde_modal_overlay`), driving a frameless QML overlay (filtering `window.internalWindow === true` from managed windows, `500 ms` `ModalAck` focus timeout, restoring `preModalWindow` via `Qt.callLater()` on exit/focus-loss).
- **KWin output priority (#237):** Keep `Workspace.screens` enumeration and monitor IDs stable. On KWin 6.3+, debounce `screenOrderChanged` with the same 250 ms timer and mark the first live output in `Workspace.screenOrder` as primary by object identity. If the property is unavailable or no entry matches, use the first screen when present.

**Cross-output `ShowAndMove` ([#242](https://github.com/accolver/aerogrid/issues/242)).** KWin 6.3.6 [selects the frame-callback output by requested center](https://github.com/KDE/kwin/blob/v6.3.6/src/window.cpp#L3529-L3533) but [defers a resized window's position until client commit](https://github.com/KDE/kwin/blob/v6.3.6/src/xdgshellwindow.cpp#L263-L285). On an idle destination, GTK can ACK the configure yet wait indefinitely for [a frame callback on that output](https://github.com/KDE/kwin/blob/v6.3.6/src/scene/workspacescene.cpp#L259-L281). The bridge may issue **one synchronous position-only write** before the unchanged final write. This is an actuator workaround, not a second layout, generation or focus operation.

Capture the daemon epoch and management state at batch entry. A change to either stops the batch. Hides require active management and the original per-window attempt, including for later siblings. Disabled `unhide` requests may restore owned hides, repair flags and renew proof for an already visible client without repositioning it. Loss of move permission stops positioning but does not cancel flag restoration. A failed flag repair leaves a repair obligation, not authority to unminimize; stop that move before staging or reporting. Only a verified release on the current attempt can add `restored_hide` to the final readback.

For #351, raise the rounded width of an authorized resize to the ceiling of KWin’s finite positive minimum width if necessary. Keep the requested origin. Use this effective rectangle for both preliminary geometry selection and the final write, but retain the original offer for settlement. Destination staging must clear the 18-pixel size guard against both rectangles.

1. **Eligibility after preparation.** After owned restore, desktop pinning, untile and unmaximize, copy the live `frameGeometry` (`F`) and the ordinary rounded final rectangle (`T`). Require finite coordinates and finite positive dimensions, changed position **and** size, and an authorized move and resize. Use logical `QRectF` values throughout. The provisional rectangle `P` has origin `(T.x + (T.width − F.width)/2, T.y + (T.height − F.height)/2)` and **exactly** `F.width, F.height` (no intermediate rounding or scaling). Require an actual position change from `F` to `P`.
2. **Prove the output of each write.** For each of `F`, `T` and `P`, compute its actual finite center `(x + width/2, y + height/2)`. Require exactly one live `Workspace.screens` geometry containing it (left/top inclusive, right/bottom exclusive) and require `KWin.Workspace.screenAt(Qt.point(cx, cy))` to return that same object by identity. Require `output(F) !== output(T)` and `output(P) === output(T)`. Never infer membership from a name, index, nearest output, top-left or cached topology. Missing/throwing APIs, invalid geometry, gaps, overlapping hits or a wrong-center stage (including oversized frames) disqualify staging. Use the ordinary single write when still authorized. An oversized frame may extend beyond the destination **only** with a proven center. In the red case, putting `628×784` at `(1288,8)` centers it at `y=400`, outside `[0,400)` and possibly on a third output below. Centering on `T=(1288,8,624,384)` gives `P=(1286,−192,628,784)` centered at `(1600,200)`.
3. **Exclude false convergence.** `KWinBridgeState::tolerance_for` uses 2 logical pixels for native clients and `2 + max_scale_ceil` for XWayland (maximum scale ceiling clamped to 1…16). `AsyncConfigureTracker::observe` accepts **all four** rounded component differences ≤ tolerance. Require at least one **rounded size** difference between `F` and `T` strictly greater than **18** for destination staging, conservatively covering either classification and an older backend topology. Otherwise use the ordinary write, optionally preceded by the source pulse below. A position difference alone is insufficient: an immediate post-final readback may still show the provisional size. Do not change tolerances, offer/expiry deadlines, retries or the wire format.

   **Small resizes (#258).** Never leave a small-delta intermediate on the destination awaiting commit. For an already visible, tiled, unfocused move (no hide release) between horizontally adjacent, aligned, equal 1× outputs, a separate synchronous **damage pulse** may precede the ordinary write. Require integral `F` and `T` fully inside their respective outputs, width of `F` ≥128, and a rounded size change of 1…18. Move `F` horizontally just 32 pixels across the seam, retaining its size, y and proven **source** center membership; then write `F` again. Both preliminary origins must lie outside the worst 18-pixel tolerance. KWin 6.3.6 [damages old and new bounds on position change](https://github.com/KDE/kwin/blob/v6.3.6/src/scene/item.cpp), so the destination can serve the pending callback after `T` switches the requested output. This requires neither client-type inference nor a persistent geometry filter.

   Require exact native readback after each preliminary setter, unchanged authority, output identities, scale and no intervening gesture. Stop on lost authority without compensating writes. Require a positive offered generation. Keep the generation high-water mark for ordering, but stamp non-gesture geometry during the pulse with the unmatched initial generation `0`, including delayed adjustments after abort and successor preparation, even for same-generation replay. Suppress only matching synchronous echoes. A refused return must expose a still-authorized divergent frame, never synthesize an application receipt.

   Clear this registration-local fence at a fresh handshake, native gesture start or genuine final write. If a failed pulse left a nonexact frame within 18 rounded pixels of a subsequent non-restore **offer** (including a move-only retry), continue to exclude that **identical** prewrite frame from both settlement inputs until an actual native change. This prevents a deferred retry from crediting a snapped preliminary adjustment. Focus selects eligibility at entry only: a later activation must neither strand the window across the seam nor trigger focus repair. Preserve ordinary restore receipts, final evidence, deadlines and retry policy.

4. **Authority across reentry.** Before the batch's first mutation capture the script lifetime, snapshot floor, disable/restore fence (`focusFence`), window and registration identities, previous generation, saved hide owner and per-registration operation identity. Claim a fresh object token for each accepted attempt, including same-generation replay; nested show/hide or replacement invalidates the outer attempt even if numeric generations coincide. Never restore a predecessor token. Check authority before and after **every** native mutation (including individual restore/flag setters, pin, untile, unmaximize and both frame writes), before remaining siblings and before reporting. Require unchanged fences, live script and registration, same tracked non-deleted window and operation token, expected generation and uninterrupted ownership appropriate to that step. Only the original owned restore may clear its hide. Before writing either frame require active management, move/resize permission for the attempted operation, no native or requested fullscreen, interactive move/resize, minimize or hide owner. Recheck live output identities before the final staged write; a topology replacement during preparation cannot authorize a stale continuation. Preserve existing fullscreen restore-only and move-only paths. Losing authority, a throwing setter or a superseding operation stops that attempt without further writes, rollback, deferred work, stale `FrameApplied` or changes to successor state. Do not activate, raise or alter stacking.
5. **Geometry evidence.** Assign the offered `tx_gen` immediately before the first frame write. Scope a registration-local preliminary marker to that attempt's `P` setter only; clear it in `finally` **only if still owned**. Suppress only the matching synchronous preliminary `frameGeometryChanged` echo for that same live attempt and rectangle. Never mute a sibling, successor, external change, gesture, final setter signal or asynchronous callback. Revalidate after `P`, then write the original `T` synchronously under the same generation. Only a still-current final setter may produce one `FrameApplied`, using actual live readback, never the requested rectangle. A still-provisional divergent readback remains real configure evidence, not success. Preserve subsequent `WindowGeometryObserved` capture and ordinary settlement.

**Acceptance before shipping.** Exercise production QML deterministically with fractional sizes, negative origins, a third output below, gaps/overlaps, stale or missing `screenAt`, unchanged size/position, rounded deltas 1, 2, 3, 18 and 19, synchronous signals, deferred commits and setter refusal/throw. Inject same-generation reentry, newer show/hide, sibling replacement, disable/re-enable, restore, floor change, teardown, permission loss, fullscreen, manipulation and user minimize at mutation boundaries. Verify exact write order, no stale continuation or receipt, marker cleanup and genuine callback delivery. On private KWin 6.3.6 compare ordinary and staged GTK moves onto an idle 1× and 2× secondary and back; require two fresh observations of exact frames, logical membership, UUIDs, flags and focus. Retain the original #242 red and run the separate #28 occupied-disable, disconnected SIGKILL restoration and re-enable checks without relaxing geometry.

- **Window Mgmt, Focus & Direct `zbus` Tray:** Classify via `aero-classify::wayland`, filter `internalWindow === true` and non-current non-empty `activities`, keep `currentDesktop = desktops[0]` while `wm_active` and pin non-sticky windows via `window.desktops = [desktops[0]]`, clear `window.tile = null` **and** `window.setMaximize(false, false)` before writing rounded `Qt.rect(...)` to `window.frameGeometry` (NEVER non-`Q_INVOKABLE` `window.moveResize(...)`!), round `clientArea` floats, debounce `screensChanged` + `virtualScreenGeometryChanged` + dock geometry changes by `250 ms`. Hide by saving `{ skipTaskbar, skipSwitcher, skipPager }` per `internalId` (bijectively mapped to `PlatformWindowHandle` in Rust) before setting `minimized = true` + `skip* = true`, restoring saved flags on unhide/3s disconnect recovery; focus via `Qt.callLater()` with `!win.deleted && !win.minimized` guard; tray via direct pure-`zbus` `StatusNotifierItem` + `com.canonical.dbusmenu`.

---

## 9. Windows Backend Specification (`aero-backend-windows` — Target #3)

### 9.1 Threading, Normalized Set-1 Scan-Code `WH_KEYBOARD_LL` & Event Capture
1. **Thread 1 — Dedicated Keyboard Hook Thread (`THREAD_PRIORITY_HIGHEST`) + Thread 1b — Dedicated Mask-Key Injector (`THREAD_PRIORITY_HIGHEST`):**
   - Thread 1 runs ONLY `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` + `GetMessageW` — zero COM, zero tray, zero WinEvents, zero `RefCell` borrows across Win32 calls (uses `Cell`/copy-out state).
   - **Windows `KBDLLHOOKSTRUCT` Normalizer → 16 KiB `ArcSwap<ModeKeymap>`:**
     - **Complete European `AltGr` Protection:** On `VK_LCONTROL` with `(scanCode & 0xFF00) == 0x0200`, record `altgr_lead_in` (do NOT set `ctrl`); when the paired `VK_RMENU` arrives immediately after, set `altgr_active = true` and **do NOT set `alt`** until `VK_RMENU` keyup (so `{ [ ] } @ | \` typing on DE/FR/ES/Nordic keyboards NEVER triggers `alt-7/8/9/0/q`!).
     - **Self-Healing Modifiers (Clear-Only):** On non-modifier `KEYDOWN` with any local modifier bit set, verify via lock-free `GetAsyncKeyState(mod_vk)` (~100 ns) and **only clear** stale bits whose MSB is `0` (never set bits from `GetAsyncKeyState`, since `VK_LCONTROL` reports pressed during `AltGr`!); zero mask on `EVENT_SYSTEM_DESKTOPSWITCH`, `WTS_SESSION_UNLOCK`, `WTS_REMOTE_CONNECT`.
     - **Hardware Set-1 Scan-Code Normalization:** Handle Windows's inverted `0x45` (`ext=1 → NumLock`, `ext=0 → Pause`), normalize `Alt+PrintScreen (0x54) → PrintScreen (0xB7)`, `Ctrl+Pause (0xC6) → Pause`, `0x56 → PhysicalKey::IsoSection`, keep `RShift` at `0x36`, extract `0xE0xx` prefixes cleanly without blind `& 0x7F` truncation, and pin zero-scancode `MapVirtualKeyExW` fallback to fixed **US-ANSI `HKL(0x00000409)`**.
   - **Repeat Policy, `LLKHF_INJECTED` & Off-Hook `0xE8` Mask Injector:** Skip self-injections solely via CSPRNG `AERO_INPUT_TAG` in `dwExtraInfo` (preserving PowerToys/Kanata/AutoHotkey); 256-bit `held_keys` gates OS key-repeat strictly to repeatable bindings; 256-bit `suppressed_keys` swallows matching orphan `KEYUP`s. On suppressed `Win`/`Alt` chords, wake **Thread 1b** (lock-free event, `< 100 µs` wakeup — zero hook reentrancy and zero sibling-hook `LowLevelHooksTimeout` stall!) to inject unassigned **`0xE8` (configurable `[os.windows] mask-key-vk`) KeyDown + KeyUp** tagged with `AERO_INPUT_TAG`. Optional `[os.windows] hotkey-backend = 'register-hotkey'` fallback.
2. **Thread 2 — Win32 Message Pump + STA COM Thread:**
   - Hidden top-level window (`WS_OVERLAPPEDWINDOW`, never `ShowWindow`, NOT `HWND_MESSAGE`) handling `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`/`SPI_SETWORKAREA`, `WM_DPICHANGED`, `WM_POWERBROADCAST`, `WM_WTSSESSION_CHANGE`, `TaskbarCreated`, **`WM_CLOSE`** (clean shutdown), and **`WM_ENDSESSION`** (`ENDSESSION_CLOSEAPP` → full recovery vs OS logoff → fast exit).
   - 6 narrow `SetWinEventHook` ranges (`WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS`) + `EVENT_SYSTEM_DESKTOPSWITCH`; 3-instruction callback into a bounded coalescing ring buffer (`OnceLock`).
   - **UIPI-Safe Zero-IPC Title Reads:** Use **`GetWindowTextW`** guarded by `pid != self_pid` as the primary foreign-window title reader (reads `win32k` kernel cache directly — zero cross-process IPC, never hangs on hung apps, works across UIPI on elevated High-IL windows!). Reserve off-thread `SendMessageTimeoutW(WM_GETTEXT, SMTO_ABORTIFHUNG, 100)` only as an optional fallback for custom classes reporting empty kernel titles.
   - Tracks `IsZoomed` deltas on `LOCATIONCHANGE`, 5s `IsWindow` reaper (paused during screen lock / 0 windows), `ThreadBound<TrayIcon>`, and `Local\AeroGridDaemon-SingleInstance` mutex (`S:(ML;;NW;;;ME)`, `bInheritHandle = FALSE`, acquired **only after** `--watchdog`/`--recover-only` CLI branching!).

### 9.2 4-Stage Opt-Out Window Classifier (`aero-classify::win32`, `win32-dumps/` Tested)
The pure classifier consumes a snapshot, never an HWND. The backend bounds UTF-16 acquisition, checks identity and obtains desktop membership on the root owner. Brain owns hydration deadlines. `Ignore` denies **initial adoption** only: on refresh, suspend an existing binding on transient exclusion (disabled modal owner, tiny/hidden/minimized frame, desktop switch, lock); re-evaluate on change. Only confirmed destruction or identity replacement removes it. Self-hide evidence must match the current window generation and the specific operation; a self cloak covers only the APP bit, never SHELL or INHERITED. `Other` wins even over self evidence. `Unknown` allows discovery but blocks mutation until desktop membership is confirmed.

1. **Stage 1 (Ignore):** `!IsWindow`, `!IsWindowVisible` (unless `self_hidden_hwnds`), `DWMWA_CLOAKED != 0` (unless `self_cloaked_hwnds`), **`IVirtualDesktopManager::IsWindowOnCurrentVirtualDesktop(GetAncestor(hwnd, GA_ROOTOWNER))` returning definitive `Ok(FALSE)`** (fail **open** on `Err(_)` so fresh/elevated/owned windows are never falsely dropped!), `WS_CHILD | WS_DISABLED`, `WS_EX_NOACTIVATE`, `WS_EX_TOOLWINDOW && !WS_EX_APPWINDOW`, `WS_EX_LAYERED && WS_EX_TRANSPARENT`, `GW_OWNER != 0 && !WS_CAPTION`, or `<= 1px` utility windows.
2. **Stage 2 (Noise Class Blocklist via `RealGetWindowClassW`):** Shell (`Progman`, `WorkerW`, `Shell_TrayWnd`, `Windows.UI.Core.CoreWindow`, `Xaml_WindowedPopupClass`, `XamlExplorerHostIslandWindow`, `MultitaskingViewFrame`), IME/menus (`IME`, `MSCTFIME UI`, `tooltips_class32`, `#32768`), Chromium helpers (`Chrome_RenderWidgetHostHWND`), WSLg/RDP (`OPContainerClass`, `IHWindowClass`).
3. **Stage 3 (UWP / WinUI 3 / Electron Hydration):** For `ApplicationFrameHost.exe`, resolve child PID via `EnumChildWindows` + `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW`. Support WinUI 3 (`WS_EX_NOREDIRECTIONBITMAP`). Route `EVENT_OBJECT_NAMECHANGE` through Brain's 500ms `TitleHydrationState::Unhydrated` gate.
4. **Stage 4 (Tile vs. Float vs. Fullscreen):** Native fullscreen → `!IsZoomed && frame.outset(1).contains(rcMonitor)` OR (`QUNS_RUNNING_D3D_FULL_SCREEN` scoped to `hwnd == GetForegroundWindow()` covering monitor); Default Float → `owner != 0 && IsWindowVisible(owner)`, `WS_EX_DLGMODALFRAME`, `!WS_THICKFRAME`, or splash screens; else `Tile`.

`WS_CAPTION` requires both bits. Match real class names ASCII-case-insensitively, including secondary taskbars and Snap assist overlays. A hosted CoreWindow child provides metadata independently of its own exclusion; accept only a verified distinct child of the frame host and never replace the frame's PID/start time for native operations. Missing child information falls back to host metadata. Splash requires explicit backend evidence, never just an empty title. Preserve the base tile/float decision independently of fullscreen. Use nonempty physical half-open rectangles and widened arithmetic; reject spanning windows, iconic windows and unavailable monitor data for fullscreen. D3D may override zoom only for exact or larger foreground coverage, without tolerance.

### Native Windows implementation gates (v0.6.0)
- **Pipe identity (§5):** Before writing, also verify server session and process-token user/Medium-or-higher integrity against a live pinned server process. Fail closed on unverifiable peers; authenticated sessions never retry v1.
- **Input (§9.1):** Reset held/suppressed, pending mask generation, modifiers and AltGr on unlock, reconnect and desktop switch. Cancel stale masks on release; pass ambiguous AltGr sequences through. Require captured local, RDP and remapper traces before enabling suppression.
- **Placement (§9.3):** Clear Snap only for confirmed arranged non-iconic, non-zoomed windows. Invalidate both passes on identity, plan or topology change. DPI-unaware windows use physical frame verification rather than waiting for a DPI change; the 600ms cross-DPI deadline overrides §6's generic 500ms.
- **Shell (§9.4):** No undocumented vtable dispatch without an explicitly verified build/interface pair; a probe alone is insufficient. An unsupported cloak may only fall back to a separately journaled operation. If identity, restoration evidence or journal support is unavailable, skip the hide.
- **Operations & packaging status:** Rotating daemon log at `%LOCALAPPDATA%\AeroGrid\aerogrid.log`; startup WAL recovery sweep on launch; `IVirtualDesktopManager` coexistence active while `IApplicationView::SetCloak` stays build-gated to verified builds (`19045`, `22000`, `22621`, `22631`, `26100` — unverified builds such as `26300` fall back conservatively); auto-hide taskbar edge inset (`ceil(2.0 * scale_factor)` px), foreground D3D fullscreen check, borderless `SetFullscreen` toggle, `start-at-login` `HKCU\...\Run` toggle, `"Open Config"` tray action, `USERPROFILE` exec CWD fallback, and `AllowSameVersionUpgrades="yes"` in both WiX installers. Per-user/portable builds ship unsigned with `uiAccess="false"`; CI audits portable staging + manifests and `.github/workflows/windows-package.yml` builds tagged/manual MSI + portable ZIP artifacts.

### 9.3 Geometry, Per-Monitor DPI v2, DWM Shadow Borders & Encapsulated Two-Pass Moves
- **DPI Setup:** `PerMonitorV2` manifest + runtime `SetProcessDpiAwarenessContext` accepting `ERROR_ACCESS_DENIED` and asserting `AreDpiAwarenessContextsEqual(..., PER_MONITOR_AWARE_V2)`; populates `MonitorInfo { coord_space: Physical, scale_factor: effective_dpi / 96.0 }`.
- **Guarded DWM Shadow Insets:** Compute `ShadowInsets = DWMWA_EXTENDED_FRAME_BOUNDS - GetWindowRect` ONLY when `!IsIconic && !IsZoomed && IsWindowVisible && dwm_cloaked == 0 && ext.w > 0 && ext.h > 0`, clamped to `0..=ceil(24.0 * scale)`, with provisional re-measure for zero-inset `WS_THICKFRAME` windows.
- **Per-Window `SetWindowPos` & Win11 Snap Hygiene:** Reject `BeginDeferWindowPos`; clear Win11 Snap arranged state via `SetWindowPlacement(SW_SHOWNORMAL)` on adoption; detect `SPI_GETWINARRANGING`/FancyZones at startup; `SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)` + `SetWindowPos` (`SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS`; `SWP_NOSENDCHANGING` defaults OFF; `SWP_FRAMECHANGED` only on style/maximize change).
- **Encapsulated Cross-DPI Pass 1 → Pass 2:** Fully encapsulated inside `aero-backend-windows` before emitting `ApplyOutcome::Applied` (never on `SWP_ASYNCWINDOWPOS` return!): Pass 2 triggers on `GetDpiForWindow == dst_dpi` (150ms fallback + 350ms verify re-measuring `ShadowInsets`; Brain raises cross-DPI `settle_deadline` to `600 ms`).
- **Monitors & Auto-Hide Taskbar:** `QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS)` + EDID (duplicate-serial fallback); pause topology sync across `PBT_APMSUSPEND` → `PBT_APMRESUMEAUTOMATIC` + 250ms debounce; shrink auto-hide taskbar edge by `ceil(2.0 * scale_factor)` px.

### 9.4 Workspace Hiding, Virtual Desktop Coexistence, Focus Unlock & Zero-Privilege `0x2000` Child De-Escalation
- **Build-Gated `IApplicationView::SetCloak` + `ITaskbarList2` + `IVirtualDesktopManager` (`v0.6.0` Complete):**
  - Exact `RtlGetVersion` build/interface allowlist + startup dummy-HWND self-probe.
  - Bundle `IApplicationViewCollection`, `ITaskbarList2`, **AND `IVirtualDesktopManager`** inside `ComShellClients` recreated atomically by `ComInit::with_retry` on `TaskbarCreated`, `RPC_E_DISCONNECTED`, and `0x800706BA` — **shipped in `v0.6.0`** with full HWND re-sync and `ignore_cloak`/`ignore_hide` counters.
  - Query `IVirtualDesktopManager::IsWindowOnCurrentVirtualDesktop(GA_ROOTOWNER)` (fail-open for discovery only). After Explorer bulk-uncloaks, re-cloak only after confirming `Current`, fresh identity, generation and continuing hide intent. Retry `GetViewForHwnd` (2× 25ms); prefer journaled `minimize` over destructive `SW_HIDE` for Electron/tray apps.
- **Anti-Cheat-Safe Focus Unlock:** Try `SetForegroundWindow(hwnd)` first; invoke `AERO_INPUT_TAG` zero-delta `SendInput(INPUT_MOUSE)` only on failure & non-fullscreen-game. Empty workspace focuses `GetShellWindow()`.
- **Two-Tier UIPI & Zero-Privilege Child De-Escalation (`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`):**
  - Query foreign PIDs via `PROCESS_QUERY_LIMITED_INFORMATION`; non-`ui_access` portable/Scoop builds check `TokenElevation` and gracefully skip elevated windows.
  - Official WiX v5 MSI (`--features ui_access` in `%ProgramFiles%\AeroGridDaemon\`, `0x2010` IL, zero UAC prompts): stamp `S:(ML;;NW;;;ME)` on ALL kernel objects. Spawn `exec-and-forget` / `exec-on-workspace-change` children via **Raymond Chen's `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` pattern**: open `explorer.exe` (`GetShellWindow()` PID) with `OpenProcess(PROCESS_CREATE_PROCESS, FALSE, explorer_pid)` (requires **zero special privileges** from `0x2010`, unlike `CreateProcessWithTokenW` which fails `1314` without `SeImpersonatePrivilege`!) and call `CreateProcessW(EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP, bInheritHandles = FALSE)` with `STARTUPINFOEXW` carrying `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS = &hExplorer`. Child inherits Explorer's clean **`0x2000` / `TokenUIAccess = 0`** token while preserving custom `lpEnvironment` and `argv`! *(If Explorer is mid-restart, brief bounded retry then fail-closed; if enterprise EDR blocks `PROCESS_CREATE_PROCESS`, fall back to `IShellDispatch2::ShellExecute` / non-`uiAccess` `aerogrid.exe` trampoline with an explicit diagnostic.)*
- **Windows `VOLUME_CONTROL` (`v0.7.0`):** Standard Win32 CoreAudio COM (`IMMDeviceEnumerator` → `IAudioEndpointVolume`).

---

## 10. Security Threat Model & 2-Phase WAL 4-Layer Crash Recovery

### 10.1 Threat Matrix & Concrete Mitigations
| Threat | Attack Vector | Mitigation |
|---|---|---|
| **Socket squatting / `/tmp` symlink TOCTOU / UNC NTLM leak** | Pre-created `/tmp` socket, or `AEROGRID_SOCKET=\\evil.host\pipe\x` | macOS: `getpwuid_r` `~/.local/state/aerogrid/s.sock` (fallback `_CS_DARWIN_USER_CACHE_DIR`, `0700` leaf `O_NOFOLLOW`, `fchmodat`). Linux: `$XDG_RUNTIME_DIR` → `/run/user/<uid>` → `$XDG_STATE_HOME`. Windows: Named Pipe instance #0 `first_pipe_instance(true)` + SDDL `D:(A;;GA;;;<SID>)S:(ML;;NW;;;ME)` + reject non-`\\.\pipe\` `AEROGRID_SOCKET`. |
| **Untrusted local IPC / `v1` downgrade / Tokio token poison / secret leakage** | `v1` downgrade bypassing session token; spoofed server stealing token; `ImpersonateNamedPipeClient` across `.await`; `--read-only` dumping env secrets | Hard-reject `v1` & `--compat-tmp-socket` when `require-session-token = true`; **mutual peer auth** (server & CLI verify peer UID/SID; Windows reads 4-byte version first, verifies via non-`async` `!Send` `RevertGuard` + `OpenThreadToken(OpenAsSelf=TRUE)`, CLI checks `GetSecurityInfo` owner SID before writing); Linux Wayland bridges verified via D-Bus `GetConnectionUnixProcessID`; explicit `--read-only` allowlist forbidding `list-exec-env-vars`, `trigger-binding`, `run-callback`. |
| **IPC & parser DoS** | 4 GiB frame, `((((...))))` stack overflow, `trigger-binding` cycle, 64 stalled RPC readers, slow `subscribe` reader | `1 MiB` request / `16 MiB` response caps, 5s read **AND write** timeouts, max AST depth `64`, max recursion `16`, max 1024 cmds/tx, per-subscriber 256-slot `RingBuf + Notify` dropping oldest. |
| **Shell injection, FD inheritance & `0x2010` IL leakage** | Untrusted title in shell string; leaked IPC/pipe FDs; `uiAccess` children running at `0x2010` | Zero string interpolation (env vars `AEROGRID_*` only); `CLOEXEC` / `bInheritHandle = FALSE` / `POSIX_SPAWN_CLOEXEC_DEFAULT`; detach children (`setsid` / `CREATE_NEW_PROCESS_GROUP`) + reaper; Windows `ui_access` spawns children via `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` on `explorer.exe` (`0x2000`, `TokenUIAccess = 0`). |
| **Regex DoS on window titles** | Backtracking regex on crafted webpage title | Rust `regex` crate (linear $O(n)$ guarantee). |
| **Torn journal / recycled handle / visible-window clobber** | Partial crash write, recycled HWND/CGWindowID/XID, or crash-after-unhide | 2-phase atomic `O_EXCL` temp + `rename` WAL with BLAKE3 torn-write checksum (OS `0700`/SID ACLs form tamper boundary); verify `os_boot_id` + dead `daemon_pid` + `(handle, pid, process_start_time)` on **all 3 OSes**; macOS idempotent read-before-restore + persisted `visible_rect` clamping. |

### 10.2 2-Phase WAL 4-Layer Crash-Recovery Architecture (All 4 Backends Covered!)

On default startup, reject an unreadable, invalid or nonempty legacy recovery journal. Keep old state untouched. Explicit WAL paths are isolated. Finish recovery with the previous version before upgrading, using the same home and state settings. An empty journal does not prove the old manager exited.


Client/RPC minimize ends **workspace recovery ownership**, not management.
Server-side marker replacement (even if its reply is lost) is the commit point:
before it, the previous WAL remains
authoritative; after it, even death before Brain delivery or failed journal
pruning cannot remap the now user-owned iconic client. Serialize explicit
retirement after prior hides, matching old token, handle, PID/start and WAL
sequence. Persist before forgetting; use bounded retries on queue pressure or
transient failure. On exhaustion retain evidence and fail conflicting hides
closed. Never relabel the old entry with the new token. Preserve each A→B→C
handoff in causal order; exact previous-token matching also fences reuse.
Old plans already staging can publish only the invalidated token, and the
retirement runs behind them. Retry each failed/drop independently with fresh
WAL sequence numbers and bounded SimClock deadlines, never by replaying a
minimize or reusing a newer lifetime's ownership.

1. **Layer 1 — 2-Phase Page-Cache Atomic Write-Ahead Log (`recovery.json`):**
   - **X11 replay (§6, §8.2, #46):** PID/start cannot identify a recycled XID. Bind each native adoption to `_AEROGRID_WINDOW_LIFETIME` (four random CARDINAL/32 words, checked write and exact readback). This protects against accidental reuse, not a malicious X client copying the value. Missing or malformed proof never authorizes a hide. Carry the token via `X11WindowCreated`, `X11UnmapMarked` in both operation and WAL, and per-plan show identities through an additive backend dispatch hook. Compare originating, tracked and native tokens under a short RAII server grab before mutation. Never wait for disk, IPC or WAL under that grab. Match show and destroy receipts to the same lifetime; never merge unresolved lifetimes.
   - On live replacement claim WM ownership, then acquire the socket lock and reconcile the old WAL on the WM connection **before** adoption. Never infer ownership of an unrelated iconic window. Verify replay identity through mutation and require checked `VIEWABLE`, including cleanup. A matching marker allows a PID-less survivor. Retire vanished windows or confirmed different lifetimes. Retain ambiguous hidden legacy `X11Unmap` records, missing/malformed evidence and failed mappings. A cached `SelectionClear` result cannot certify late entries it did not verify. Refuse startup with exit 2 if the old journal remains after replay. A private temporary name collision must never unlink the other writer's file.
   - **X11 shutdown and watchdog fence (#35):** Register SIGTERM/SIGINT before serving IPC. Pipe EOF and `s.lock` acquisition do not prove that X has processed the dead WM's disconnect. Only the standalone watchdog waits for root `all_event_masks` to lose `SubstructureRedirect`, outside server grabs, with one 500 ms polling budget for the journal (not a timeout on individual X RPCs). Recheck under each entry grab before mutation. On timeout, query failure or a new redirect, retain unresolved evidence. Never rely on `WM_Sn` alone: a redirect can exist without a selection owner.
   - **X11 release evidence:** Stage A submission, geometry echoes and bulk cleanup cannot release an `X11Unmap` record. The X worker checks `MapWindow` and queries `VIEWABLE` on the same connection. Match the pending transaction, topology and adopted process identity; serialize release after the original hide and persist before forgetting. A new hide invalidates earlier observations. Renew verification on subsequent shows. Only an ordered end of management (including ICCCM withdrawal) or verified minimize handoff (§8.2) may retire the corresponding lifetime without map evidence. During replay skip already viewable controls and withdrawn windows. PID/start checks cannot distinguish same-process XID reuse across a crash.
   - Paths: macOS `~/Library/Application Support/io.aerogrid/recovery.json`; Linux `${XDG_STATE_HOME:-$HOME/.local/state}/aerogrid/recovery.json`; Windows `%LOCALAPPDATA%\AeroGridDaemon\s<session-id>\recovery.json` (`FILE_SHARE_READ|DELETE` + bounded rename retry).
   - **2-Phase Lifecycle:** (1) `PlanCoordinator` awaits `< 0.2 ms` page-cache atomic `write` + `rename` WAL **before** dispatching Stage B Hides (fail-safe: aborts hides if WAL fails); (2) after Stage A Show succeeds (including show-only plans & `enable off`), issues a non-blocking follow-up WAL prune removing newly visible windows.
     For X11 retries only (§6.4), the serialized writer may freshly acknowledge
     an existing atomic publication. Reject closed or stale requests first.
     Require a known publication by this writer and verify the sealed on-disk
     journal against the full recomputed payload, including every identity,
     restore rectangle and monitor; only sequence and update time may differ.
     Otherwise publish normally. On reuse advance the logical writer fence,
     retaining the physical generation for recovery. Equal-sequence prunes
     remain physical writes. Memory alone never authorizes a hide.
   - **CornerPark evidence:** Queue submission is not completion. Before Stage A record the pending `(handle, tx_gen, topology_epoch)` on the tracked entry. Replace it on subsequent moves and invalidate it on re-hide, destruction or remap. Only prune on matching AX readback fully inside a current work area, rechecking under the serialized coordinator lock; keep ambiguous frames (including straddling displays) for idempotent recovery. Blanket prunes cannot release corner entries. Persist before forgetting. Fresh recovery accepts an applied or clamped write only when the observed frame passes the live, non-parked visibility test. Missing live topology, ambiguous identity or incomplete enumeration must preserve recovery evidence. Refuse startup over unresolved or unreadable recovery data rather than replacing it with a fresh journal.
   - Schema: `{ schema_version, daemon_pid, os_boot_id, wal_seq, updated_at_ms, monitors: [{ display_id, visible_rect }], entries: [{ handle, pid, process_start_time, restore_rect, parked_corner_pos?, hide_method, taskbar_removed }], blake3_hex }`. Zero window titles stored.
2. **Layer 2 — Platform-Native Out-of-Process Watchdogs & Wayland In-Compositor Auto-Restore:**
   - **Windows readiness gate:** No hide before authenticated readiness from the retained watchdog process. On watchdog loss, cancel pending hides, block new hides and initiate restoration immediately.
   - **macOS (TCC-Safe Zero-AX Pipe Monitor!):** Dedicated signed `AeroGrid.app/Contents/MacOS/aerogrid-watchdog` (crate `aero-watchdog`, `setpgid(0, 0)` via `process_group(0)`, immune to `killall AeroGridDaemon`, **zero AX, zero AppKit, zero Tokio!**). Parent attaches a `CLOEXEC` stdin pipe (`Stdio::piped()`) and writes `b'C'` ONLY when `restore_all_windows_blocking` returns `failed == 0`. On `EOF`, watchdog acquires non-blocking `flock(<resolved_lock_path>)` (with bounded SMP retry checking zombie-aware `is_unix_pid_alive`, exiting if a restarted daemon holds it!) and launches **`/usr/bin/open -g -n -W <canonical_enclosing_app_bundle> --args --recover-only --watchdog-holds-lock [--wal-path <p>]`** (derived from `canonicalize(current_exe()) -> ../../..`, never `-a`/`-b`; sibling `aerogrid-daemon --recover-only --watchdog-holds-lock` in unbundled dev), holding `s.lock` with a bounded 10s wait cap until recovery finishes — spawning a **self-responsible** `AeroGrid.app` process whose `CFBundleExecutable` directly satisfies `TCC.db` while still enforcing Guard 1 boot-ID verification and live-socket refusal (manual `--recover-only` without `--watchdog-holds-lock` acquires non-blocking `s.lock` itself to serialize against live daemons and prevent zombie/recycled-PID false refusals)! Inside `--recover-only`: minimal `NSApplication::sharedApplication()` check-in, `proc_pidinfo` `process_start_time_us` check, parallel per-PID `_AXUIElementGetWindow`, and **idempotent read-before-restore** (read live `AXPosition`+`AXSize`; apply `Size → Position → Size` + EUI guard ONLY if actually near `parked_corner_pos` or `< 50%` area onscreen or clipped `< min(40, dim)px`, clamped against persisted `visible_rect`, fallback `CGDisplayBounds` with `top += 40` notch/menubar inset!). If daemon startup hits `EWOULDBLOCK` on `flock` and `s.sock` returns `ECONNREFUSED`/`ENOENT` (watchdog recovering), daemon retries `flock` up to `3 s`.
   - **Linux X11:** Inherited-pipe `--watchdog` (`setpgid(0, 0)`, single-threaded `FD_CLOEXEC` pipe) acquiring non-blocking `flock`, connecting to `$DISPLAY`, verifying surviving XIDs via `get_window_attributes`, calling `map_window` + `WM_STATE = NormalState` + removing `_NET_WM_STATE_HIDDEN`.
   - **Linux Wayland (GNOME & KDE):** Do **NOT** spawn the X11 `--watchdog` on Wayland; instead, both `bridges/gnome-shell/` and `bridges/kwin-plasma6/` run an in-compositor **3-second disconnect grace timer** restoring `hiddenByAerogrid`, restoring saved `skipTaskbar`/`skipSwitcher`/`skipPager`, popping modals, and ungrabbing shortcuts (KDE only unregisters confirmed orphan actions per §8.3), paired with `aerogrid-daemon`'s aborting panic hook and `systemd --user` `RestartSec=5s`.
   - **Windows:** `aerogrid-daemon.exe` branches on `--watchdog` / `--recover-only` **before** acquiring `Local\AeroGridDaemon-SingleInstance`. Spawn via **`ShellExecuteExW`** (STA COM, **`SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI`** when `TokenUIAccess == 1`; `CreateProcessW` otherwise) with `--watchdog --parent-pid <pid> --parent-creation-time <u64>`. Scope WAL, recovery lock and restricted per-launch ready/clean events to the same user and session. Verify `GetProcessTimes` on the retained parent handle before signaling ready; wait before initializing COM. On parent death skip recovery on shutdown or verified clean exit; otherwise serialize startup and recovery under the same session mutex, handling abandonment. Initialize a pumping STA for recovery.
   - **Windows journal extension:** Before mutation persist exact hide method (cloak, minimize or explicit hide), original visibility, iconic and taskbar state, operation generation and a random per-HWND lifetime marker also attached to the live window. Never infer taskbar removal from cloak. Require matching boot/session, HWND, PID, creation time and marker even for same-process handle reuse. Read live state first; reverse only attributable changes (including taskbar removal), never blanket-show or re-add tabs. For explicit hide, require originally visible, still hidden and matching hide evidence; restore without activating or changing the original show state. Confirm completion within a bounded deadline before pruning the matching generation; retain unresolved records. Test termination before/after each sub-operation, after show before prune, Explorer restart and concurrent sessions.
3. **Layer 3 — In-Process Clean Shutdown & Safe Panic Hooks:**
   - Clean shutdown (GCD signal source on macOS, `signal-hook` thread on Linux, `WM_CLOSE` / `ENDSESSION_CLOSEAPP` / tray Quit on Windows) calls `restore_all_windows_blocking(>= 1500ms)` from an `ArcSwap` flat handle snapshot, emitting clean-exit sentinel **only when `failed == 0`**.
   - **Wayland runtime shutdown (#191):** Keep the unserved IPC server or returned session guard through the final 500 ms Tokio shutdown budget. After actor closure and the independent writer fence, a detached configuration read can only report to the old closed mailbox. Timing out the wait does not cancel that read; exit the process with the original daemon status.
   - **GNOME shutdown (#165):** Share one deadline between `RestoreAll` and the `FenceAndRecoverWindows(daemon_pid: u) -> u` fallback. Only a matching successful FIFO UDS summary or a successful fenced D-Bus count (including zero) authorizes journal removal. Before counting, Shell retires the current socket or pending connect, including decoded commands paused by backpressure, then resumes normal reconnect after recovery. Reject nested calls during command execution or recovery and late calls targeting a different socket peer PID, retained across disconnects. Never downgrade terminal fallback to an older bridge's unfenced `RecoverWindows`; keep that entry point for standalone `--recover-only`. Without confirmation, report zero restored and `max(1, entries.len())` failed: the shell may own hides absent from the coordinator snapshot.
     Bound the fallback task itself, including connection setup, by that deadline and cancel it on backend shutdown (#184). Use a disposable nonblocking Unix connection to the same session bus (filesystem or Linux abstract socket, verify the original server GUID before recovery); fail closed on unsupported transports. This avoids uncancellable blocking connects and keeps partial writes off the shared bridge connection. Cancellation cannot retract a delivered request; late replies never authorize journal removal.
   - **Wayland ownership handoff (#183):** Retain `s.lock` through actor stop, stage drain, bridge restoration, writer finalization and backend teardown. Close publication admission at actor stop: reject queued writes and discard staged files before rename. A rename already admitted under the writer mutex can still complete; `finish()` must join it off-Brain even after a plan timed out. The last published journal at that barrier is the recovery evidence, not the coordinator's potentially empty snapshot. Remove it only after both successful finalization and confirmed complete compositor restoration. Read-only sessions skip restoration and removal. Bound the shutdown sequence; if it stalls, terminate with ownership held rather than release the lock to a successor or wait indefinitely in runtime teardown. Drop the last backend reference before normal handoff so GNOME unlinks its socket and requests client cancellation; release KWin's service name and close the session bus connection. GNOME client EOF can follow unlink; it is not a restoration acknowledgement.
   - `std::panic::set_hook`: macOS/Linux X11 log backtrace, leave `recovery.json` intact, and abort cleanly to Layer 2 watchdog (zero worker self-deadlock!). Windows spawns a fresh dedicated STA thread (500ms budget), leaving `CleanExit` unsignaled on partial failure so `--watchdog` finishes recovery.
   - **KWin durable receipts (#177, #183):** At the single writer barrier consume the last published sequence once. A successful restore only permits removal of a verified journal with this daemon's PID, the same nonzero sequence, and exactly the entries supplied to restoration. Preserve an earlier daemon's journal and any unmatched late rename, even after an explicit empty reply.
4. **Layer 4 — Startup Sweep & Thin-CLI `aerogrid recover-windows`:**
   - Startup sweep restores surviving `recovery.json` before initial enumeration (ignoring prior-boot legacy `io.aerospace-rs/recovery.json` when both boot IDs are known and differ). On macOS reject parking without a process start time. When `AXWindows` omits a window or returns an error during recovery, lazily consult a complete `CGWindowListOption::OptionAll` snapshot (reading only `kCGWindowNumber`, `kCGWindowOwnerPID`, `kCGWindowBounds`, and optional `kCGWindowIsOnscreen`; `kCGNullWindowID == 0` is benign while any unparseable non-zero window entry fails closed): confirm absence, recycled PID ownership, or already-visible non-parked frames (`CornerPark`, or onscreen `MacMinimized`/`MacMinimizePending`) before marking `failed`. Destruction cleanup is serialized behind prior parks, checking the journal sequence, process identity and absence from a complete all-window (including offscreen) WindowServer inventory. A missing AX window alone never proves closure. If shutdown cannot drain AX workers, abort while still holding the socket lock and watchdog pipe so no late park can race a clean handoff. On macOS `.app` launches, startup errors are appended to a private `0600` bounded `~/Library/Logs/AeroGrid/startup.log` (`O_NOFOLLOW`) and surfaced via `NSAlert` strictly after releasing `s.lock`, `s.sock`, tray, and Carbon hotkeys (offering a safe-default `"Quit"` vs `"Archive & Start"` escape hatch for incomplete/corrupt regular `recovery.json` files).
   - `aero-cli` (`aerogrid recover-windows`) never links OS-windowing/D-Bus crates:
     - **macOS:** Resolves exact bundle path from `canonicalize(current_exe())` (fallback `/Applications/AeroGrid.app` → `~/Applications/AeroGrid.app`, or sibling `aerogrid-daemon` in dev) and executes **`open -g -n -W <exact_bundle_path> --args --recover-only --status-file <state_dir>/recover-<pid>.json`**, reading the `0600` status JSON to print results and propagate real exit code `0 | 2` (`AXIsProcessTrusted()` checked inside `AeroGridDaemon --recover-only`).
     - **Linux (X11, GNOME, KDE):** Invokes `aerogrid-daemon --recover-only`, which resolves target backend first and enforces Guard 2 (`s.sock` live check + `s.lock` acquire, honoring `--force`) unconditionally even if `recovery.json` is absent: X11 remaps `HideMethod::X11Unmap` WAL entries; GNOME invokes `org.gnome.Shell` `/org/aerogrid/GnomeBridge` `org.aerogrid.GnomeBridge.RecoverWindows()`; KDE writes a unique `0600` `O_EXCL | O_NOFOLLOW` temp `.js` in verified `0700` `$XDG_RUNTIME_DIR/aerogrid/` using Plasma 6 `workspace.windowList()` → `org.kde.KWin /Scripting loadScript(path, unique_name) -> id` (checking `id >= 0`) → `/Scripting/Script<id> run()` → `stop()` → `unloadScript(unique_name)` + unlink + 3-step `kglobalaccel` cleanup. `aerogrid install-bridge` similarly delegates via direct sibling `aerogrid-daemon --install-bridge` (embedding bridges via `include_str!`, refusing symlinks, and writing non-clobbering conflict backups).
     - **Windows:** Invokes `aerogrid-daemon.exe --recover-only --status-file <path>` (via `ShellExecuteExW` with `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI` + `WaitForSingleObject` on `uiAccess` installs, direct `CreateProcessW` on portable installs) and propagates status JSON + exit code.

---

## 11. Build, Signing, Packaging & Distribution Pipeline

Before switching to the new bundle identifier, turn off the old login item and quit the old manager. Reauthorize Accessibility and opt in to login startup again. Update external scripts explicitly. Never overwrite an upstream AeroSpace installation.


For the v0.2.0 GitHub prerelease only, distribute a universal ad-hoc signed
Mac app in a DMG with a detached GPG signature over the cross-platform
SHA-256 manifest. Disclose the absence of Developer ID and notarization.
Keep Gatekeeper enabled and omit the Homebrew cask. The standard release
pipeline below applies to general availability.

| Platform | Architectures | Signing & Trust | Distribution Artifacts | Critical Packaging Invariants |
|---|---|---|---|---|
| **macOS** | `aarch64` + `x86_64` (`lipo` universal **before** signing) | Apple Developer ID Application + Hardened Runtime (**strictly inside-out `/usr/bin/codesign`** with reverse-DNS `--identifier io.aerogrid.{watchdog,cli}`, NEVER `--deep`, NO `app-sandbox = false` entitlement!) + `/usr/bin/ditto` zip + `/usr/bin/xcrun notarytool --keychain-profile` + `/usr/bin/xcrun stapler staple/validate` on **`.app` FIRST**, then `/usr/bin/hdiutil` `.dmg` → sign → notarize → staple `.dmg` | `AeroGrid.app` (containing `AeroGridDaemon`, zero-AX `aerogrid-watchdog`, `aerogrid` CLI) inside signed/stapled `.dmg`, Homebrew Cask (`uninstall quit: "io.aerogrid.daemon"`, state-only `zap` preserving `~/.aerogrid.toml`, zero quarantine hacks) | `LSUIElement = YES`; expanded `otool -L` audit banning all 10 GUI/Audio/IOKit/SM frameworks from `aerogrid-watchdog` & `aerogrid` CLI; Team ID Designated Requirement preserves TCC across upgrades; warn on `SMAppService` `RequiresApproval` or running outside `/Applications`. |
| **Linux** | `x86_64`, `aarch64` | GPG-signed repos/tarballs; [offline release preflight](tests/e2e/linux-package/README.md#release-only-preflight-201) before distribution; EGO (`shexli`, `"user"` mode) & KDE Store compliance | `.deb`, `.rpm`, AUR `PKGBUILD`, Nix Flake + `/usr/share/xsessions/aerogrid.desktop` + `systemd --user` unit (`StartLimitIntervalSec=60s`, `StartLimitBurst=3`, `RestartSec=5s`) + `bridges/{gnome-shell,kwin-plasma6}` | Zero `libxcb`/`libxkbcommon` link (100% pure-Rust `x11rb` + `xkeysym`); pure-Rust `zbus`; `metadata.json` shell-version list (`46–51`) strictly matches CI-verified containers. |
| **Windows** | `x86_64`, `aarch64` | Authenticode + RFC3161 SHA-256 via **Azure Artifact Signing** *(or approved fallback CA — **SignPath Foundation** OSS signing or **SSL.com eSigner / DigiCert KeyLocker** OV cloud HSM — verified before `v0.6.0`!)* | **Dual Artifacts:** (1) WiX v5 `.msi` (`--features ui_access`, `%ProgramFiles%\AeroGridDaemon\`, WinGet); (2) Portable `.zip` (**without** `ui_access`, Scoop) | Mandatory `ui_access` split; sign `.exe`s before `.msi`, then sign `.msi`; MSI `start-at-login` uses verified Logon Task / shell-launcher preserving `TokenUIAccess == 1` (cleaned on uninstall); WiX pre-`InstallValidate` graceful stop + `WM_CLOSE` (waits up to 2s for `--watchdog` exit). |

---

## 12. 5-Layer Verification Plan & Calibrated Performance Budgets

### 12.1 5-Layer Verification Pyramid

X11 lifetime cases: L4 stale viewability and destruction with identical
PID/start and shutdown writer fencing; L5 real PID-less adoption and restart,
same-process XID recycling, malformed markers, partial prune, interrupted
`--replace`, untouched controls and exact geometry after recovery.

**Desktop L5 isolation and evidence:** Run the macOS crash scenario only in a dedicated disposable Aqua login. An isolated IPC path does not limit AX enumeration; never use a personal desktop, edit existing documents or toggle system audio during the crash test. A separate AppKit fixture reports its own native IDs and frames. On Linux use a private session bus, HOME and XDG paths, native Wayland clients and an independent compositor observer. Require real adoption and tiled frames, matching per-window journal entries **and** observable parking/minimization before SIGKILL. Require fresh restoration observations without restarting the daemon. Only macOS watchdog recovery must clear the WAL automatically; Wayland's compositor timer cannot edit the daemon journal. Retain diagnostics on failure.

| Layer | Target Crates / Scope | Execution Environment | Cadence & Budget | Key Assertions |
|---|---|---|---|---|
| **L1: `proptest` State-Machine Invariants** | `aero-core` | `ubuntu`/`macos`/`windows` (no GUI) | Every PR (`256` cases, `< 5s`); Nightly (`10,000` cases) | Random 50–500 op streams (lifecycle, tombstones, `PendingTransition`, tree ops, shrink/saturation `resize`, monitor hotplug, lock/unlock). Asserts **`I1`–`I10`**, exact zero-overlap pixel partitioning (incl. odd gaps & mixed DPI), determinism, and `closed_windows_cache` restoration. |
| **L2: Golden Snapshots, Upstream Ports & Dump Corpora** | `aero-core`, `aero-config`, `aero-cli-args`, `aero-ipc`, `aero-classify` | All 3 OSes (no GUI) | Every PR (`< 30s`) | All ~49 ported upstream suites in parallel; `insta` snapshots; offline classifier replay against **137+ `ax-dumps/`**, **`x11-dumps/`**, **`wayland-dumps/`**, **`win32-dumps/`**; 5-profile `[os.*]` matrix; JS/QML `eslint` + GNOME `shexli`. |
| **L3: Upstream Differential Oracle** | `aero-config`, `aero-core`, `aero-cli-args` vs. `nikitabobko/AeroSpace` | Hosted macOS with pinned Swift 6.4.3 toolchain (`.build/` + shallow `a35cf19` checkout cached by commit + patch + `Package.resolved` SHA) + offline Rust self-check on Linux/Windows | **Every PR touching core/config/CLI (`< 60s`)** & Nightly | Minimal SHA-256-verified patch (`tests/differential/upstream-a35cf19.patch`: `Package.swift` `DifferentialOracle` product/target, `MonitorInfo.swift` multi-monitor override, `Monitor.swift`/`Workspace.swift`/`focus.swift` scenario-reset helpers, `DifferentialOracleEntry.swift` `OracleWindow` `setAxFrame` recorder + JSON runner, and `Sources/DifferentialOracle/_main.swift`); feeds raw TOML + CLI argv + `layoutWorkspace()`, diffs full canonical JSON against §1.3 allowlist with **bidirectional** check (fails if an allowlist ID is stale). |
| **L4: Adversarial `MockPlatformBackend` + `SimClock` + `cargo-fuzz` + SAST** | `aero-daemon`, `aero-ipc`, `aero-config`, `aero-cli-args`, `bridges/*`, `.github/workflows/*` | All 3 OSes (no GUI) | Every PR (`< 25s` mock + SAST + `60s` fuzz smoke from `v0.1.0`); Weekly/Nightly deep SAST & `15m/target` fuzz | Echo storms, rapid `tx_gen` resizes, suspended `ShellTransaction` concurrency, focus ping-pong, `min_size` clamps, `Hidden`→show unclamp, WAL error fail-safe, mid-apply `WindowGone` & tab remap, hung apps, UIPI `AccessDenied`, `v1` token-downgrade, 4 GiB frame, `((((...))))` depth cap, stalled `RingBuf` subscriber; **SAST (`cargo xtask security`, CodeQL v4 `rust`/`actions`, Opengrep `.semgrep/aerospace-security.yml`, `cargo-deny`/`cargo-audit`, Gitleaks, `zizmor`)**. |
| **L5: Real-OS E2E Harnesses** | Full daemon + CLI + OS APIs | • **Linux X11 (Every PR, ~60s):** `Xvfb + RANDR + XTEST` dual-monitor (`xrandr --setmonitor`) + `x11rb` dummy clients<br>• **Linux Wayland (PR on `bridges/` & Nightly, ~4m):** Prebuilt GHCR containers (`dbus-run-session`, LLVMpipe) running `gnome-shell --wayland --headless --virtual-monitor 1920x1080 --virtual-monitor 1280x720` (latest stable PR; **GNOME 46 [Ubuntu 24.04]–51 + Rawhide nightly**) & `kwin_wayland --virtual --output-count 2 --width 1920 --height 1080` + virtual input injectors (`Clutter.Seat.create_virtual_device` / `kglobalaccel` D-Bus)<br>• **macOS (Nightly/Pre-release):** Self-hosted Apple Silicon Tart VM (auto-logged-in Aqua GUI, SIP **enabled**, TCC granted **only** to `AeroGrid.app` via pre-authorized CI cert, **`CGVirtualDisplay` dual-monitor helper**, native Cocoa fixtures, asserting `CGPreflightScreenCaptureAccess() == false`, `kill -9` & `killall AeroGridDaemon` TCC recovery, zero visible-window clobber)<br>• **Windows:** (a) hosted `windows-latest` PR smoke (Named Pipe SDDL, **Low-IL/AppContainer rejection**, **`SECURITY_IDENTIFICATION` SQOS + 4-byte pre-read + High-IL auth**, `first_pipe_instance` loop, **`AEROGRID_SOCKET=\\127.0.0.1\pipe\x` UNC rejection**, **`--watchdog`/`--recover-only` mutex coexistence**, manifest checks); (b) nightly interactive test-signing VM (`IddSampleDriver` 100%/150% multi-DPI, DWM/COM cloaking, `explorer.exe` kill+restart, Virtual Desktop switch, `TerminateProcess` watchdog); (c) Secure-Boot Release VM verifying real Authenticode MSI **`TokenUIAccess == 1`**, **`exec-and-forget` child `IL == 0x2000 && TokenUIAccess == 0` + custom env vars**, **logon autostart `TokenUIAccess == 1`**, **elevated-window watchdog uncloak**, and WiX upgrade/uninstall. | PR (X11 + Win smoke + latest Wayland) & Nightly (Full 3-OS) | Real tiled geometries within `1px` tolerance, struts, CSD/DWM shadow math, cross-DPI two-pass moves, modal hotkeys, `--replace` yield, `kill -9`/`TerminateProcess` WAL + watchdog recovery. Commercial apps (`Chrome`, `VS Code`, `JetBrains`, `Steam`, `Zoom`) validated on a documented physical-hardware pre-release checklist. |

### 12.2 Calibrated Performance & Resource Budgets
- **CLI cold-start + IPC round-trip (`aerogrid workspace 2`):** `< 5 ms` p95 (Unix UDS & Windows Named Pipe).
- **Brain actor synchronous transaction (reduce + normalize + layout + diff):** `< 0.5 ms` p99 (≤ 100 windows).
- **WAL atomic page-cache write (Stage B gate):** `< 0.2 ms` p99.
- **End-to-end hotkey → OS apply dispatch:** `< 16 ms` p95 (macOS Carbon, X11, GNOME, KDE `zbus` `kglobalaccel`, Windows `WH_KEYBOARD_LL`).
- **Windows `WH_KEYBOARD_LL` callback execution:** `< 5 µs` p99 (zero `SendInput` on hook thread; telemetry warning > `10 ms`; OS eviction floor ~`300 ms`); dedicated `0xE8` injector wakeup `< 100 µs`.
- **Idle CPU:** **`< 0.1%`** (zero tight polling sleeps; coarse maintenance timers suspended during screen lock or 0 managed windows).
- **Calibrated Private Memory Budgets (50 windows / 15 apps):**
  - **Linux (X11 / Wayland daemon):** `< 15 MB` PSS/RSS.
  - **macOS (`AeroGrid.app`):** `< 40 MB` `phys_footprint` (256–512 KiB AX worker stacks & 30s idle helper reaping).
  - **Windows (`aerogrid-daemon.exe`):** `< 45 MB` Private Working Set.

#### X11 loaded hotkey measurement (#32)

For the loaded XTEST population below, start at daemon backend ingress: the resolved `KeyPress`'s `HotkeyTriggered.at`. Carry the original timestamp through queueing, including the repeat path; never substitute logical Brain time. Stop at **return** from the first nonempty Stage A show dispatch. Separately report ingress to **return** from the final authorized nonempty Stage B hide dispatch (including the WAL gate). Use checked integer microseconds since the exact shared X11 `started_at` monotonic origin for both returns. These are dispatch calls, not proof of backend queue acceptance, worker execution or physical keyboard latency. Require independent native map/focus convergence, journal and recovery checks.

Extend the bounded loaded artifact below with single-assignment return observations for the actual `(plan_id, wal_seq)` attempt. Require still-current authority at both returns for measurement only. Reject overflow, reversed times, duplicates, missing or superseded evidence, focus-only fallback, suspended or no-op transitions and failed native checks. Require all 400 alternating XTEST switches (25 shows and 25 hides each); per direction report n=200, nearest-rank p95 (rank 190), maximum and counts at or above 16,000 µs. Gate first dispatch strictly `< 16000 µs`; final dispatch is diagnostic only. No added clock reads when disabled.

#### GNOME loaded workspace chords (#32, proposed)

**Matched runs.** Select the workload independently of telemetry: `AEROGRID_GNOME_LOADED_CHORDS=1` requires the private GNOME GTK `AEROGRID_BUDGETS=loaded` runner. Run twice in fresh sessions on the same host with the same locked release binaries, fixture, bindings, observer, probes and deadlines. Set `AEROGRID_MEASURE_LOADED=0` for the uninstrumented control (strip inherited daemon export settings; no collector, extra timing reads or artifact) and `=1` for the measured run (private daemon export only). Disable both WAL histories and GNOME tracing before Shell starts in **both** runs. Reject `loaded-live`, modal, gesture, mixed-output, fault-injection and other concurrent scenarios. With the workload off, preserve the existing GNOME IPC-only schedule, KDE and X11 controls and artifact expectations.

Force `AEROGRID_GNOME_TRACE=0` and both `AEROGRID_{GNOME,X11}_WAL_TIMINGS=0` before private installation. Reject WAL collision, minimize refresh and experimental overrides. Strip runner selectors and inherited probe settings from the daemon environment. Only for measured GNOME chords pass `AEROGRID_GNOME_CHORD_TIMINGS=1` alongside the fresh `AEROGRID_LOADED_TIMINGS` path. Only this combination enables the GNOME return clock, slots and private v2 schema. Keep loaded exports and validators at v1 outside this mode and the explicit KWin service variant below.

Pre-map 50 GTK windows from 15 processes on the single 8016×800 output. Keep setup IPC `1`, adoption, idle, process probes, two IPC warmup `2,1` pairs and 100 scored IPC `2,1` pairs exactly as below. Before clean SIGTERM append **100 native `2,1` pairs** in each run, no native warmups, retries, replacement CLI switches or discarded outliers. Require 405 ordered workspace transactions (205 IPC, 200 hotkey) in the measured export, 202 hide intents and 202 matching Phase 1 attempts including warmups, and exactly 200 hotkey dispatch observations. Select the expected schedule from the runner, never from observed counts. Setup emits no packet. Every `2` hides 50 with a new sequence; every `1` shows 50 under a new plan ID reusing the preceding sequence, with no Phase 1 write. Validate every transition before scoring.

**Input and settling.** Use the independent frame observer, with the modal fixture's private-session guards: canonical owner-only disposable root and isolated HOME/XDG/keyfile settings, private bus and display, verified Shell D-Bus owner, expected PID and headless, virtual-monitor, no-X11 command line. Fail closed before creating a Clutter virtual keyboard or injecting outside that session. Require both chords free before daemon launch, then distinct non-`NONE` Mutter actions (evdev + 8, MOD1), direct one-shot `main` bindings `alt-2 = 'workspace 2'`, `alt-1 = 'workspace 1'` and normal Shell state without overview, modal or grab. A successful bindings reply alone permits warnings. Recheck ownership, actions and readiness before each request. Use only fixed evdev Left Alt (56) plus 3 or 2 respectively, monotonic Clutter timestamps and reverse release in `finally`. Never invoke bridge handlers or `trigger-binding`.

After connection, wait up to 5 s for actual registration, pin both action IDs and reject any change until shutdown. Recheck in Shell at injection. Only dismiss overview at startup. Require a single observer enable per private session (persistent generation marker), strictly increasing event timestamps and explicit sticky injection errors, including failed releases.

Allow one atomic, serial-numbered request outstanding. Publish its receipt only after release, in a subsequent observer tick. Reject duplicate requests, skipped or regressing serials, observer restart or lost children. For each chord require two distinct, increasing, post-injection 100 ms observer frames carrying that receipt and satisfying the same expected state; count the first matching frame once, reset the streak on a mismatch, and never count a reread. Compare the original 50 native IDs, PIDs, titles and exact frames, all minimized with no fixture focus on `2`, all restored with original focus on `1`. Keep the existing bounded 5 s native waits, journal check before CLI probes (exact daemon, generation and hidden set or empty prune), logical membership, workspace and focus checks, and memory sampling before advancing. Keep existing IPC checks. Allow roughly 60–100 s extra for injection, settling and verification, with a 480 s outer timeout only for this workload. Never pace by blind sleeps or extend daemon deadlines.

In both runs require successful SIGTERM exit within 10 s. Before tearing down clients, poll up to 5 s (including the bridge's 3 s disconnect timer) for a frame newer than the post-exit baseline: all 50 original windows visible at original frames, both actions back to `NONE`, journal absent.

**Measured interval and authority.** Start at the authenticated GNOME backend's decoded `HotkeyTriggered.at`; preserve it through queueing. Use checked integer µs from the same daemon `clock_origin` for the return, never Brain logical time, Clutter time or observer timestamps. Stop immediately on return from the first **accepted nonempty** backend dispatch for the transaction:

- `2`: Stage B `dispatch_gnome_hide`, after the matching Phase 1 ACK and authorization, including the WAL wait; no Stage A.
- `1`: Stage A `dispatch_gnome_show`, before subsequent focus or Phase 2 pruning; require 50 actual unhides after the locked conditional-show recheck, no hides.

The coordinator's 16 ms arrival barrier requires **both** shows and hides in the same plan. Neither direction qualifies. Reject mixed or partial plans; do not bypass, subtract or retune the barrier. This measures daemon ingress through queue acceptance, excluding injection, Shell processing and inbound transport before ingress, compositor execution, convergence and later validation. Report request/receipt, sampled convergence and probe costs separately; do not subtract overhead or claim physical-key latency.

**Continuity.** The hotkey message carries no epoch. Observe GNOME snapshots and `BridgeDragCancelled` at daemon event intake **before** eager hotkey handling or deferred Lane 1 reduction. From startup until actor stop require exactly one initial Hello and zero cancellations (conservatively invalid in this drag-free fixture, not a unique disconnect signal). A second Hello invalidates even on the same epoch: queue pressure can discard events and trigger refresh. Capture the intake epoch at hotkey enqueue; reject pending/unreduced Hello or disagreement with Brain's epoch. Require a single nonzero epoch across all 200 enqueues, actual packets and accepted dispatches. Only the backend verifies ready sender and matching epoch under lock; cached Brain state is not proof of connectivity. Test batched Hello/hotkey ordering and between-chord replacement without changing event ordering.

**Packet evidence.** Preallocate 256 non-recycled single-assignment slots independent of WAL jobs. Only a packet built during an active classified GNOME hotkey workspace transaction reserves one, before enqueue. Bind transaction ordinal, plan ID, WAL sequence and epoch. Separately count unexpected packets outside the scheduled workspace transactions from the first IPC switch (ordinal 2) through actor stop, including show-only retries with no WAL attempt; require zero. A replacement cannot repair a missing return.

Record actual show, `unhide=true` and hide counts after locked recheck and remapping. Require respectively `(50,50,0)` or `(0,0,50)` for `1` or `2`. Observe whether the existing admission callback ran and succeeded, backend acceptance, then current authority: timestamp immediately at backend return **before** checking `current_plan` and shutdown. Require all for success. Distinguish refusal, failed admission and supersession; never infer show success from absence of a hide rejection. Finalize early exits explicitly (missing Hello, restore-only, superseded, minimize failure, filtered/partial/mixed, blocked WAL or rejection). Only authorized nonempty hides may complete a hide sample; empty/focus-only Stage B must neither qualify nor touch a completed show slot. Preserve actual scheduling, admission, compensation and shutdown regardless of observation failures.

Private v2 extends v1 with mandatory `dispatches` (even if empty), `capacities.dispatches=256`, `overflow.dispatches=0`, Hello, cancellation and unexpected-packet counters, and sticky invalid-publication status. Require exactly 200 unique ordinal/packet joins with matching epochs, counts, admission evidence, status and checked return µs against transaction ingress. Reject duplicate publication, overflow, reversed clocks and unfinished snapshot. Retain bounded sanitized ingress and dispatch rows with unscored failure diagnostics under the same snapshot and privacy rules below.

**Decision.** Require both complete runs and clean restoration. Apply existing CLI and resource checks, using the uninstrumented run for resource claims. Compare external request-to-first-matching-frame upper bounds, CLI timings and memory across runs; the second frame confirms settling only. Separately apply the Brain and WAL gates below to measured IPC and hotkey populations (per origin: 100 Brain samples each way, 100 hide writes to `2`, none to `1`). Per native direction report `n=100`, nearest-rank p95 (95th), maximum and count `>= 16000 µs`; require p95 strictly `< 16000 µs` each. Preserve failures unscored. Verify both real schedules, isolation guards, stale receipts and frames, epoch changes, filtered shows, authority loss during return, WAL deadline with focus fallback, incomplete export and exact rank/threshold boundaries before relying on results.

#### KWin loaded registered service dispatch (#32, proposed)

**Scope.** Exercise stock Plasma 6 `org.kde.kglobalaccel.Component.invokeShortcut(action, "default")` on registered actions. It looks up a name and emits `globalShortcutPressed`; it bypasses key recognition. Its signed `x` timestamp is X11 application time or zero, not a Wayland monotonic service origin. Measure **resolved daemon ingress → backend dispatch return** only. Neither the caller's clock, D-Bus reply nor sampled frames time this interval. Physical input, matching, inbound delivery, queue acceptance, KWin execution and rendering remain separate. No additional service benchmark or clock protocol.

**Matched selection.** Only `AEROGRID_KWIN_LOADED_SERVICE=1` in the private `kde` GTK `AEROGRID_BUDGETS=loaded` runner selects this workload. Reject malformed selectors, other backends, `loaded-live`, `AEROGRID_KWIN_SHORTCUT`, `AEROGRID_KWIN_PRIORITY`, reload, modal, GNOME chords, fault injection, experimental overrides and concurrent scenarios. Apply the GNOME pair's isolation and matched release conditions above. Run in fresh sessions with `AEROGRID_MEASURE_LOADED=0` then `=1`. Before installation in both runs unset `KDE_FULL_SESSION`, `KDE_SESSION_VERSION`, `KDE_SESSION_UID`, `XDG_CONFIG_DIRS`; force `AEROGRID_GNOME_TRACE=0` and both WAL histories off. Use the 480 s outer limit only for this pair; revalidate headroom after #206 without extending daemon deadlines.

Strip inherited telemetry and runner selectors from daemon input. Only the measured `LinuxKde` profile with both a fresh private absolute `AEROGRID_LOADED_TIMINGS` path and `AEROGRID_KWIN_SERVICE_TIMINGS=1` enables service records. No collector, artifact or additional daemon timing reads or atomics in the control. Preserve all unselected schedules, exports, validators and defaults, including GNOME-only flags. Implement only after approval against the final GNOME base.

**Private registration.** Before daemon launch verify the canonical owner-only disposable root, isolated HOME/XDG, `dbus-run-session` parent of the launcher, system bus routed to that private session bus, private Wayland socket, expected live sibling virtual `kwin_wayland` PID, arguments and single 8016×800 output. Never invoke on a logged-in desktop. Use one persistent Gio connection in both runs. Subscribe to bus-authenticated `NameOwnerChanged`, connection closure and component presses before resolving `org.kde.KWin` and `org.kde.kglobalaccel` on that connection. Pin each unique owner separately even when identical; verify both bus PIDs against the sibling. Address service calls only to the pinned unique name without auto-start. Drain the bounded observation stream through ordered round-trip fences before requests and at completion. Fail on loss/reacquisition (even by the same owner), disconnect, overflow, gaps or changed identity through cleanup.

Require no prior `aerogrid` actions and both Alt+2 and Alt+1 free. At preflight and release, accept only `getComponent` returning `org.kde.kglobalaccel.NoSuchComponent` or a component with empty `shortcutNames("default")`. Independently require `globalShortcutAvailable((ai), "") → true` for each padded sequence (Gio argument tuple `((ai)s)`, not `a(ai)`). Other lookup failures are not absence. Private KWin 6.3.6 preflight with #246 binaries (`88f2f47`) observed an absent component before launch and a persistent empty `/component/aerogrid` immediately after exit; both forms are valid.

Use the two direct `main` bindings above and normal §8 registration (`doRegister`, `setShortcutKeys` with `0x6`). Check live mode, config path and both parsed `config --get mode.main.binding.alt-<digit>` results as at `a65ffa0`. Within 5 s of connection resolve `getComponent`, require exactly two distinct `mode-main-id-*` names in `default` and map by actual `shortcutKeys` readback, independent of enumeration order: exactly one `[134217778,0,0,0]` for Alt+2 and `[134217777,0,0,0]` for Alt+1. Both keys must now be unavailable. Empty keys during registration are not readiness. Readback alone cannot prove daemon subscription or active-map publication.

Pin path and mapping; recheck owners, process liveness, registration and expected source state before each invocation and after settling. Allow one outstanding invocation; arm observation before calling because the signal can precede the reply. Require a normal reply and exactly one `org.kde.kglobalaccel.Component.globalShortcutPressed` on the pinned path from the pinned owner with body `(ssx)` = `("aerogrid", expected_action, signed_timestamp)`. The probe observed `0` both ways. Reject extra, missing, mismatched or repeated deliveries; no overlay, direct bridge events, `trigger-binding`, CLI substitutes or retries.

**Schedule and independent checks.** Reuse the GNOME loaded fixture, adoption, idle and process probes, setup IPC `1` (no packet), two warmup and 100 scored IPC `2,1` pairs. Append 100 registered service `2,1` pairs without warmups before termination. Require **405 ordered transactions** (205 IPC, 200 hotkey), **202 hide intents and 202 corresponding Phase 1 attempts**, **200 service dispatch returns** in the measured run. Select expectations from the runner, never observed counts.

Pin the independent `observer.qml` instance from adoption. In this mode replace last-record `latest()` sampling with one incremental byte cursor on the original `shell.log` inode. Read bounded chunks, consume each complete `AG-FRAMES:` line once, retain a bounded unfinished tail and catch up through idle, IPC, service and post-exit checks. Reject rotation, truncation, malformed or oversized records, instance change or any sequence other than the next integer. Do not discard intermediate reports.

Drain to a pre-call fence and verify the source state. At invocation return capture the log end offset. Exclude any line starting before that fence, including a trailing fragment completed later. Within 5 s require two consecutive matching 100 ms reports starting at or after the fence; reset the streak on mismatch. Require the original 50 IDs, titles, PIDs, exact frames and output. On `2` all minimized, all three skip flags true and no fixture focus; on `1` all visible with original flags (including seeded `skipPager`) and original focus. No bridge ACK substitutes for either report.

**Journal contract by integration base.** Require `recovery.json` absent before the first warmup hide. The one initial snapshot advances internal sequence 0 → 1 without writing an empty prune; the first hide must be **`H = 2`**. Never learn a baseline from the first file. Before CLI probes verify the current daemon PID, exact generation and exactly the 50 original `(handle, PID)` `WaylandMinimize` entries on every `2`, including warmups. Enforce the following recurrence independently in the harness and `loaded_timings.py`; reconcile every observed hide generation with its packet and Phase 1 ACK in the measured export. The `1` **packet** has a new plan ID and reuses `H`; its settled **journal** is separate evidence. Fix one validator to the reviewed source revision. Never select by observed generation, accept both contracts at runtime or fall back after timeout.

- **Pre-#206 only** (`c18ee2e` through GNOME candidate `a65ffa0`): KDE immediate Phase 2 bulk prune must leave an empty journal at exactly `H`; next hide `H + 1`.
- **After #206** (receipt path `695f3d3`; #214/#207): replace that assertion. Retain each entry until matching native release proof. The first settled `1` must have an empty journal at a **strictly newer** generation than `H`. For this fixed 50-window run with one confirmation per handle and no other generation changes, require exactly `H + 50`; next hide `H + 51`. The generic #214 minimum alone is insufficient here. Wait up to 5 s for completion; partial, stale or unexplained generations never qualify. Advance only on successful settlement; rechecking that same state requires no further increment. Verify stale-generation negative controls and the actual integrated writer/bridge before enabling this gate.

The **202 Phase 1 attempts** are hide submissions only (2 warmup + 100 scored IPC + 100 service). Receipt-authorized `confirm_show` → `prune_wal` writes are Phase 2, outside the attempt population, WAL percentile and dispatch interval. At #206's per-window granularity require 50 successful release prunes per restore (10,100 across 202 restores). Generation allocation precedes coordinator verification and write success. In the measured run count only verified successful prunes for distinct pending handles of that hide, with bounded aggregate evidence, and independently check the empty journal in both runs. Neither `H + 50` nor sampled files alone prove 50 successful writes. A failed prune or missing proof invalidates settlement.

Verify focused workspace, unchanged logical membership/handles, restored focus and memory before advancing. Require clean SIGTERM exit within 10 s in both runs. At exit fence the log and immediately check action release and both keys free on the original service, without retry or a grace period for disconnect recovery. Keep clients, observer and compositor alive for up to 5 s afterward; require a fresh post-fence report with full restoration, journal removal and release still true. No harness cleanup may satisfy these checks.

**Authority and evidence.** In `run_wayland_daemon_async` determine the measured opt-in once **before** `KdeBackend::start`, so the initial snapshot cannot escape observation. Only then allocate a bounded Wayland-owned witness shared by `Arc` between KDE startup and the later daemon loaded store. Use an internal opt-in start path, preserving existing constructors, `PlatformBackend`, wire formats and dependency direction. No calls from backend into Brain. Reuse `a65ffa0`'s compact queued identity, optional fast path and duplicate-publication checks, not its GNOME admission callback. Only classified service-hotkey packets reserve dispatch slots at creation, before enqueue, including shows without a WAL job. The 200 service packets consume 200 of 256 non-recycled slots; IPC consumes none. Expose only immutable slot identities and single-assignment backend evidence keyed by exact plan ID, never a mutable “last dispatch”.

Observe exactly one authenticated KWin snapshot at the backend and one corresponding `BridgeReconnected { gnome: None }` at intake, reduced before switches. Track daemon epoch, live bridge ID and snapshot generation under the existing state lock. A same-ID snapshot poll or pushed `FullSnapshot` also invalidates. From first snapshot through actor stop, latch faults at their source: owner/stream loss, replaced or absent bridge, stale/superseded poll, resync, buffer eviction, re-offer of an already offered command, rejected or duplicate event batch, or missing translation. Compare actual offered sequences to the previous offer frontier before updating it. Ordinary first delivery, ACK pruning, parked polls and empty heartbeats are not replay; `poll_generation` advances on every admitted poll. Never cache a Brain Hello as proof of backend authority. Preserve scheduling, locking order, replay, admission and compensation policy.

At the KGlobalAccel listener record the resolved binding ID, original `at` and active generation before handing off each event. Match these once, in order, at hotkey enqueue and require the scheduled `main` binding and literal workspace command. Reject missing, extra or unconsumed observations, pending snapshots, and any QML `HotkeyTriggered` at its separate source, even if the ID matches. Use the same fixed 256-entry bound; keep binding IDs internal. Observation failure invalidates measurement only.

Use preallocated counters and sticky fault bits. At the common actor handoff linearize a one-way freeze of continuity evidence **before** `RestoreAll` or backend teardown. Atomically seal the fault state; any overlapping unfinished witness, missing handoff or incomplete slot invalidates the run. Do not block the Brain, wait for telemetry or clear a recorded failure. Expected teardown disconnects cannot mutate the sealed interval. Keep the independent bus/observer checks running through cleanup. This freeze is separate from the existing late worker publication cutoff and final off-Brain export after backend and socket-guard release.

Preserve the live-owner-checked, component- and active-action-resolved `HotkeyTriggered.at` through enqueue. Bind each service transaction to its actual ordinal, plan ID, WAL sequence and stable bridge generation, independent of WAL jobs. Require continuity across ingress, packet creation, dispatch and return. Count unexpected packets from ordinal 2 through actor stop, including unsolicited show-only retiling; require zero. In `brain/runtime.rs` set the measured KDE return origin from the same `started_at` passed to the backend. Use checked integer µs. In the non-GNOME coordinator branches timestamp immediately on return from the corresponding nonempty backend call, before testing `current_plan` and shutdown:

- `2`: Stage B `dispatch_hide_with_focus_lifetime` → KDE `dispatch_hide_and_focus`, 50 authorized hides after the matching timely Phase 1 ACK, no shows. Include the WAL wait.
- `1`: Stage A `dispatch_show_with_lifetimes` → KDE `dispatch_show_and_move`, 50 actual unhides after staging, no hides, before later focus or pruning. No WAL job is needed to publish this return.

Under the existing KDE state lock, after handle-to-UUID translation and immediately before `push_command`, bind the actual batch counts to the same dispatch slot, plan and bridge generation. Require exactly 50 distinct translated fixture UUIDs, all `unhide=true` for `1` or all hides for `2`. Export counts and validity only. Coordinator input counts and a void return cannot establish this: KDE filters missing handles. The synchronous call includes replay-buffer insertion and any waiter notification, without waiting for `PollCommands` serialization, transport or execution. This check establishes batch contents, not queue acceptance.

Neither plan takes the mixed arrival barrier. Reject partial or filtered batches, missing handles, restore-only, suspension, no-op, authority loss and supersession even during dispatch. A blocked WAL finalizes the hide as `blocked_wal` with null return before any focus-only fallback. Focus-only calls never qualify or overwrite a show. Neither later success nor replay repairs evidence.

**Private artifact.** Extend the common v1 fields with `version=2`, `backend=kde`, `capacities.dispatches=256`, `overflow.dispatches=0`, `snapshots=1`, `continuity_faults=0` (sticky bit mask), `unexpected_packets=0`, `invalid=false` and `dispatches`. No GNOME-only fields. Require hide admission `dispatched`. Each service transaction has `ingress_us`; each dispatch has `ordinal, plan, seq, bridge_gen, shows, unhides, hides, dispatched, current, status, return_us`. Require 200 unique ordered joins, one stable positive generation, exact translated counts, both booleans true, status `returned`, checked non-reversed timestamps and no overlap. Reject inconsistent, duplicate, missing, unfinished or overflowing evidence. On the #206 base only, add per-hide attempt `release_prunes=50` from the bounded successful-release accounting above. Enforce exact types and keys in `loaded_timings.py`; extend `save_failure` to retain bounded sanitized KDE v2 diagnostics unscored, not raw bus payloads or the full frame log.

**Decision.** Require both runs clean. Apply the existing CLI and resource gates (control for resource claims), and the common Brain and WAL gates separately for IPC and service hotkeys. For each service direction report `n=100`, nearest-rank p95 (95th), maximum and count `>= 16000 µs`; both p95 values must be **strictly below 16000 µs**. Verify selector isolation, registration conflicts and release, transient owner loss, same-ID replay, stale frames, rejection of the opposite base's prune generation, unexpected packets, supersession at return, focus-only fallback, incomplete export and rank/threshold boundaries before scoring.

#### Linux loaded Brain and WAL measurement contract (#32, proposed)

Use the locked release binaries and existing 50-window / 15-process fixtures. Enable only by private daemon environment in the loaded probes; no public CLI, config, IPC, backend or journal changes. Keep the default path free of measurement storage and extra clock reads. Disable both `AEROGRID_{X11,GNOME}_WAL_TIMINGS` histories and set `AEROGRID_GNOME_TRACE=0` **before** compositor setup; retain native observers. Pass the opt-in explicitly to the daemon in `linux-x11/idle.py` (sanitized environment) and `desktop.py`. Use the existing clean SIGTERM paths in `linux-x11/loaded.py` and `wayland_budgets.py`; leave SIGKILL/recovery tests unchanged.

**Intervals (monotonic elapsed ns, daemon only).**

- **Brain:** classify the original parsed, unanchored single `Shell::Cmd(Workspace)` targeting literal 1 or 2 at Lane 2 activation. Separate IPC, X11 XTEST, GNOME Clutter and KWin registered service `Hotkey` populations; exclude other shells, hooks as independent samples, setup queries and background work. Start on first entry to `step_active_transaction` after taking the transaction, before stepping frames. Stop immediately after final `emit_layout_plan_inner(false)` and `publish_state_diff_events()`, before reply construction. Include synchronous reduction, normalization, layout, diff and plan enqueue; exclude parsing, queue delay, async execution and IPC delivery. Mark first entry explicitly: count suspended transactions and resumed entries separately, never time continuations or bridge waits. A required switch that suspends cannot satisfy coverage.
- Capture the actual packet's `(plan_id, wal_seq, hide_count, show_count)` at `dispatch_built_plan` within that entry. Distinguish no packet, show-only, other non-hide and hide-bearing plans; never infer a plan from the last ID or a changed sequence (shows can reuse a sequence). Flag multiple packets as ambiguous. Record every hide-bearing packet independently, including retries outside the transaction, so a dropped packet cannot disappear from the denominator.
- **WAL:** in `PlanCoordinator::start_wal`'s blocking worker, after preparation and cancellation checks, time only the ordinary `wal.write_wal(&doc)` call from immediately before entry through return, before status recording or error formatting. Include writer lock wait, sequence check, serialization, temporary file creation/write/flush/close and atomic rename. Exclude document construction, scheduling, arrival barrier, acknowledgement, dispatch and Phase 2 pruning. This is page-cache publication, not durable storage latency.
- Join by plan **and** sequence. Record physical outcome/duration, `await_wal_stage_async` verdict and actual hide admission separately, including early exits before submission, supersession after ACK and Stage A rejection. Require current, authorized nonempty hide dispatch: GNOME must accept the hide batch; X11/KDE expose dispatch only, verified independently by native checks. Focus-only success is not admission. Retain every completed successful physical duration in diagnostics even after deadline, supersession or rejection; neither late success nor a successful retry repairs an invalid run.

**Ownership and export.** Before actor spawn, the Linux shutdown owner retains a collector independent of handle, coordinator and backend lifetimes. Preallocate fixed bounds (1,024 workspace records, 2,048 hide intents and 2,048 attempts per run), with sticky overflow counters; never overwrite. Brain appends locally without blocking, allocating, formatting or I/O. Pre-establish a one-shot sender in the actor and receiver in the outside owner. Move the actor buffer exactly once in the common `run_actor_loop` epilogue on both `StopWithoutRestore` and autonomous shutdown (including inbox EOF), **before** destroying the inbox receiver that releases `tx.closed()`. Do not request the buffer in the stop message.

Reserve a unique non-recycled slot before each blocking submission. Share its lifetime with the worker; publish immutable identity, worker completion and coordinator verdict/admission independently via single-assignment cells. Count missing submissions against intents. `wait_in_flight_idle` fences the stage lock, **not** detached writers. Do not join, poll or delay shutdown for telemetry. After normal restoration and lock release, take one nonblocking snapshot (`try_recv` and published cells only); mark any absent handoff or unfinished field invalid, never default to success. In `serve_x11_until_shutdown` preserve WAL finish, restore/join and watchdog ordering on both branches; in `run_wayland_daemon_async` preserve restore and backend teardown before `drop(socket_guard)`. Export once off-Brain after those paths, including restoration status; no telemetry dependency in recovery. Forced kill has no required export.

Write a single versioned private artifact (fresh exclusive mode `0600` file in the fixture's private directory). Numeric fields and fixed enums only: backend, daemon PID, restoration/handoff status, capacities, counts, overflow and exclusion reasons; ordered transaction ordinal, origin, target, outcome, plan kind and packet identifiers/counts; hide intents and attempt ordinal, identifiers, worker status, verdict, admission and elapsed ns where measured. No raw inputs, names, paths, handles or error text. Require complete, unique, current-run data after daemon exit; missing, truncated or inconsistent export invalidates measurement.

**Coverage and decision.** Reconcile the exact ordered input schedule before excluding setup/warmups from percentiles. Validate all attempts, including excluded phases. Reject failed commands, missing/duplicate/ambiguous transitions or attempts, preparation/write/join errors, cancellation, deadlines, supersession, rejected hides, unfinished records, overflow, bad native/focus/journal checks or unclean restoration. Preserve failure evidence; never publish a passing subset.

- X11: exclude setup IPC `1,2,1` and the 400 read controls. No discarded switch warmups. Require 400 alternating `2,1` CLI switches then 400 XTEST switches, 200 per direction per origin, each hiding 25 windows with its own Phase 1 write.
- GNOME and KWin `loaded`: exclude setup IPC `1` and two warmup `2,1` pairs. Require 100 further pairs per compositor: 100 Brain samples each direction, 100 Phase 1 writes hiding 50 on `2`; `1` restores without a hide write. Keep `loaded-live` separate. No-plan setup is permissible; no-plan measured switches are not.
- Per backend, origin, direction and metric, report `n`, nearest-rank p99 (one-based `ceil(99n/100)`), maximum and threshold exceedances. Compare integer ns strictly: Brain `< 500000`, WAL `< 200000`; require full counts, never pool directions or treat zero expected writes as a percentile. At 100 samples p99 is the second largest. Retain individual runs and failures with revision, host/load and filesystem. These are workload-specific empirical gates, not all actor events or hotkey-to-apply latency.
- Calibrate back-to-back clock reads and bounded record publication separately; compare matched opt-in/off release runs for latency and memory impact. Report overhead without subtraction; use uninstrumented controls for resource claims. Test deterministic first-entry/resume and plan attribution, both actor exits, worker completion before/after verdict and snapshot, no submission, rejection, overflow and export failure; test harness schedule joins, missing data and exact threshold/rank boundaries. Run clean loaded Xvfb CLI/XTEST, GNOME and KWin end to end with native and journal validation.

---

## 13. Detailed Versioned Roadmap (`v0.1.0` → `v1.0.0`) & Risk Register

### 13.1 Milestone Breakdown (macOS → Linux → Windows)

- **`v0.1.0` — Pure Core, Config, Shell & Mock Foundation:**
  - `aero-core` (`SlotMap`, `I1`–`I10`, tombstones, `PendingTransition`, 3-subpass normalization, DPI-aware proportional `tiles`/`accordion`, symmetric water-filling `resize`, exact `FloatingFocusProjection`, Geometry & Focus Echo FSMs with `SimInstant`), `aero-config` (all 26 root keys, `[]` swallow preserved, 5-profile `[os.*]`, sequential `mode.<name>.unbind`, dual keymaps), `aero-cli-args` (core command AST, exact shell grammar, depth caps, `%{format-var}`), `aero-ipc` (hardened Unix UDS `v1`/`v2`, ring-buffer `subscribe`), `aero-cli`, `aero-daemon` (2-lane Brain actor + `PlanCoordinator`), `MockPlatformBackend` (`aero-platform`) + `SimClock`, and day-1 `cargo-fuzz` harnesses.
  - *Exit Gate:* L1, L2 (ported upstream core/config/wire tests), L4 adversarial fault injection, and `cargo-fuzz` smoke green on macOS, Linux, and Windows CI.
- **`v0.2.0` — macOS Alpha (First Live OS):**
  - `aero-classify::macos` (all 137+ `ax-dumps/` green across all CI OSes); minimal `AeroGrid.app` (`LSUIElement = YES`, inside-out local dev signing via `cargo xtask bundle-macos`) + `AXIsProcessTrustedWithOptions` startup gate (`--backend macos`, `--no-ax-prompt`, `-psn_*` tolerance).
  - `aero-backend-macos` (`objc2`, 2-bucket coalescing per-PID AX workers with 256–512 KiB stacks, 1s timeout + 750ms discrimination, batch `AXEnhancedUserInterface` with `needs_eui_restore` + `Size→Pos→Size`, `tiling_height_inset = 1`, Dock-aware corner parking + Zoom quirk, Stage 0 `CGEventSourceButtonState` tab-drag deferral, Carbon hotkeys + `OSStatus` checks + `IsoSection`, unified `focus_gen`/`FocusApplied` + `ActivateIgnoringOtherApps`, `Cmd+Tab` unhide, `move-mouse`, proactive `closed_windows_cache`, GCD signal shutdown, 2-phase WAL + zero-AX `aerogrid-watchdog` [`posix_spawn` pipe] → `/usr/bin/open -g -n <canonical_bundle> --args --recover-only` with idempotent read-before-restore + `--status-file`), core live commands.
  - *Exit Gate:* Daily-drivable single/multi-monitor macOS; all 137+ `ax-dumps/` pass; zero echo storms on Safari/Chrome/VS Code/Ghostty; `kill -9` & `killall AeroGridDaemon` restore 100% of hidden windows without clobbering visible windows.
- **`v0.3.0` — macOS Beta (Drop-In Upstream Parity):**
  - Full 45-command parity (incl. `volume [--no-gui]` via `objc2-audio-toolbox` `VirtualMainVolume` + `NSPanel` HUD, `debug-windows`, `macos-native-*`, `eval`, `test`/`test-not`, `subscribe`), one-sided multi-level mouse drag-resize, drag-to-swap, `visible_workspace`-scoped FFM, `leftMouseDown` click tracking, full `[[on-window-detected]]` + 500ms title hydration, `automatically-unhide-macos-hidden-apps`, `experimental-native-tabs` (atomic `WindowHandleRemapped` + observer/WAL transfer), 2× Retina tray + non-`main` mode escape, Secure Input IOKit HUD, `SMAppService`, 200ms `auto-reload-config`, inside-out Developer ID signing + notarization + Homebrew Cask.
  - *Exit Gate:* **L3 Differential Oracle** (pinned Swift 6.4.3 driver) green with 0 unallowlisted divergences; L5 Tart Aqua VM + `CGVirtualDisplay` E2E green (asserting `CGPreflightScreenCaptureAccess() == false` & TCC-isolated `kill -9` recovery); unmodified `~/.aerogrid.toml` runs verbatim.
- **`v0.4.0` — Linux X11 Production Backend:**
  - `aero-classify::x11` + `x11-dumps/`; `aero-backend-linux-x11` (100% pure-Rust `x11rb::rust_connection::RustConnection` + `xkb::get_map` + `xkeysym` — zero `libxcb`/`libxkbcommon`!, `WM_S0` `--replace` + `SelectionClear`, `MapRequest` + `ConfigureRequest` + synthetic `ConfigureNotify`, `wait_for_event_with_sequence()`, 4 ICCCM focus models with fresh server timestamps, root-relative `_NET_WM_STRUT_PARTIAL`, `_GTK_FRAME_EXTENTS`, `Xft.dpi` scaling, mapped `INPUT_ONLY` `wm_check_win`, focus-before-unmap, `UnmapWindow` + synthetic `UnmapNotify` state machine, inherited-pipe Linux `--watchdog`, lock-mask XKB Group-0 `XGrabKey`, `XGrabButton(Button1)` + RAII `REPLAY_POINTER`, drag-to-swap/resize, `warp_pointer` + sequence-filtered `EnterNotify`, `/usr/share/xsessions/aerogrid.desktop`, `$XDG_RUNTIME_DIR` IPC + mutual `SO_PEERCRED`).
  - *Exit Gate:* L5 `Xvfb + RANDR + XTEST` dual-monitor E2E (incl. `--replace` and `kill -9` watchdog recovery) passing on every PR.
- **`v0.5.0` — Linux Wayland Support (GNOME & KDE Bridges):**
  - Session auto-detection (`org.gnome.Shell`/`org.kde.KWin` D-Bus before `DISPLAY`), `systemd --user` unit (`StartLimitIntervalSec=60s`, `StartLimitBurst=3`, `RestartSec=5s`), `aero-classify::wayland` + `wayland-dumps/`, `aero-backend-linux-wayland` async reconciler + multi-signal Linux lock watcher, Linux `VOLUME_CONTROL` (PipeWire/PulseAudio).
  - GNOME Shell 46–51 ESM bridge (EGO `"user"`-mode compliant, `compat.js` with `global.stage.context`, `Main.wm.skipNextEffect`, `grab_accelerator(flags)` + `allowKeybinding` cleanup + `--resolve-conflicts`, `Main.pushModal(grab)` + `ModalAck`, drag-to-swap/resize, D-Bus-PID-authenticated `aerogrid-gnome.sock`, 3s disconnect auto-restore + `RecoverWindows()`, native `PanelMenu.Button`).
  - KDE Plasma 6 KWin `declarativescript` bridge (`main.qml`, `KWin.Workspace`, dedicated `KWin.DBusCall` slots, `zbus` `&self` epoch/replay `PollCommands(s) -> s` with 12s heartbeat + fresh D-Bus-PID auth, dynamic hotkeys via `zbus` `org.kde.kglobalaccel` `0x6` `SetPresent | NoAutoloading` + 4-int padded Qt6 keys + 3-step `shortcutNames`→`unregister`→`cleanUp` teardown, `window.tile = null` + `window.setMaximize(false, false)` + `window.frameGeometry`, `window.desktops = [Workspace.desktops[0]]`, saved `skipTaskbar`/`skipSwitcher`/`skipPager`, `Qt.callLater()` focus, 3s disconnect auto-restore + `/Scripting/Script<id>` recovery, direct pure-`zbus` `StatusNotifierItem` + `com.canonical.dbusmenu` tray, `[os.linux.kde] modal-overlay` enabled by default).
  - `.deb`/`.rpm`/AUR/Nix Flake + `aerogrid install-bridge (gnome|kde)`.
  - *Exit Gate:* L5 prebuilt GHCR headless `gnome-shell` (46–51) & `kwin_wayland` E2E green; `shexli`/ESLint clean; shared macOS+Linux dotfile verified.
- **`v0.6.0` — Windows Alpha (Win32 / DWM / Named Pipes):**
  - `aero-classify::win32` + `win32-dumps/` (4-stage opt-out, `IVirtualDesktopManager` `GA_ROOTOWNER` + fail-open, `ApplicationFrameHost` UWP, WinUI 3, `NAMECHANGE` 500ms hydration, corrected fullscreen math, Win11 Snap blocklist).
  - `aero-backend-windows`: 6-range `SetWinEventHook`, hidden top-level broadcast window (**`WM_CLOSE` + `ENDSESSION_CLOSEAPP` clean shutdown & `WTS_SESSION_UNLOCK`/`EVENT_SYSTEM_DESKTOPSWITCH` hook/modifier recovery in `v0.6.0`!**), STA COM pump, 5s reaper, UIPI-safe foreign-PID `GetWindowTextW`, `PerMonitorV2` + guarded `DWMWA_EXTENDED_FRAME_BOUNDS` + per-window `SetWindowPos` (`SWP_NOSENDCHANGING` off) + encapsulated cross-DPI Pass 1→2 + DPI-scaled auto-hide taskbar guard.
  - Build-gated `IApplicationView::SetCloak` + `ITaskbarList2` + **`TaskbarCreated` full re-sync + `ComInit::with_retry` (incl. `IVirtualDesktopManager`) in `v0.6.0`** + Virtual Desktop coexistence + `ignore_cloak`/`ignore_hide` FSM.
  - Dedicated `WH_KEYBOARD_LL` thread + normalized Set-1 scan-code `ArcSwap` table + `GetAsyncKeyState` clear-only self-healing + full `AltGr` guard (`VK_LCONTROL`+`VK_RMENU`) + dedicated `THREAD_PRIORITY_HIGHEST` `0xE8` injector + `suppressed_keys` + repeat policy; anti-cheat-safe `SendInput` focus unlock; split GUI/console exes over two-stage Named Pipes (non-`async` `ImpersonateNamedPipeClient(OpenAsSelf=TRUE)` post-4-byte-read + CLI `GetSecurityInfo`); pre-mutex `--watchdog`/`--recover-only` dispatch + `ShellExecuteExW` (`SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI`) + atomic WAL; `pwsh`→`powershell.exe` `[exec]` auto-resolution; graceful UIPI skip.
  - *Exit Gate:* L2 `win32-dumps/` + L5 hosted `windows-latest` Named Pipe SDDL/Low-IL/SQOS/High-IL/first-instance/UNC/mutex smoke tests green; `TerminateProcess` watchdog & `explorer.exe` restart restore 100% of windows.
- **`v0.7.0` — Windows Beta (Feature Parity & Signed Packaging):**
  - Full Windows parity: mouse drag-to-swap/resize, `focus-follows-mouse`, `move-mouse`, `volume` (Win32 CoreAudio `IAudioEndpointVolume`), `tray-icon` (`ThreadBound`), `on-window-detected` Win32 `FormatVar`s.
  - Authenticode-signed (Azure Artifact Signing / SignPath / eSigner — verified before `v0.6.0`) dual artifacts: WiX v5 MSI (`--features ui_access`, **`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`** Explorer-token `0x2000` child de-escalation, verified logon task / autostart yielding `TokenUIAccess == 1`, WiX pre-`InstallValidate` clean stop, WinGet) + non-`ui_access` portable ZIP (Scoop).
  - *Exit Gate:* Interactive multi-DPI VM (`IddSampleDriver`) E2E + Secure-Boot signed-MSI Release VM verifying `TokenUIAccess == 1`, child `0x2000` de-escalation + custom env vars, logon autostart, elevated-window watchdog uncloak, and clean upgrade/uninstall.
- **`v0.8.0` — Cross-Platform Hardening, Security Audit & RC:**
  - Full security audit across IPC mutual auth, `AEROGRID_SOCKET`, `uiAccess` de-escalation, D-Bus PID bridge verification, `--read-only`, and 2-phase WAL recovery; 24h multi-OS soak tests + extended `cargo-fuzz` campaign + performance budget enforcement across all 3 OSes.
  - *Exit Gate:* All 5 verification layers green on all 3 OSes; zero fuzz crashes, zero handle/memory leaks in 24h soak, zero P0/P1 issues.
- **`v1.0.0` — General Availability (Stable Release):**
  - Frozen compatibility guarantees (`config-version = 2` + 5-profile `[os.*]`, CLI flags/exit codes, `v1`/`v2` IPC & `subscribe` JSONL), official release channels across all 3 OSes, migration guide & cross-OS dotfile cookbook.
  - *Exit Gate:* RC passes 100% automated CI gates + physical-hardware multi-monitor manual sign-off checklist across macOS, Linux (X11/GNOME/KDE), and Windows 10/11.

### 13.2 Top Risks & Mitigations
| Risk | Severity | Impact | Mitigation |
|---|---|---|---|
| **GNOME 6-month extension API churn** | High | Bridge breaks on Fedora/Ubuntu upgrades | Isolate all Mutter/Shell calls in `compat.js` (`global.stage.context`, `Mtk.Rectangle`); use official `Main.wm.skipNextEffect` & EGO `"user"` mode; run prebuilt GHCR container matrix across GNOME 46–51 + Rawhide nightly. |
| **KDE `kglobalaccel` wire/crash sensitivity** | High | Malformed `QKeySequence` crashes `kwin_wayland` (`SIGABRT`) or leaves hijacked keys | Always send `0x6` (`SetPresent \| NoAutoloading`) + 4-int padded `[qt_key, 0, 0, 0]`; clean up `"aerogrid"` component in KWin 3s disconnect recovery, `recover-windows`, and daemon startup. |
| **Windows `IApplicationView` COM change in future Win11 build** | Medium | Cloak hiding crashes or stops working | Verified OS build allowlist (`RtlGetVersion`) + startup dummy-HWND probe + automatic fallback to `minimize`; `ComInit::with_retry` (incl. `IVirtualDesktopManager`) + `TaskbarCreated` full re-sync. |
| **Windows Authenticode CA eligibility (`uiAccess` hard-fails unsigned)** | High | Blocks MSI distribution channel | Complete CA validation before `v0.6.0` (Azure Artifact Signing, SignPath Foundation OSS, or SSL.com eSigner / DigiCert KeyLocker) + verify `TokenUIAccess == 1` & child `0x2000` de-escalation in Secure-Boot Release VM. |
| **macOS TCC Accessibility breakage on updates or crash recovery** | High | Users think WM broke or watchdog/CLI hits `kAXErrorAPIDisabled` | Inside-out Apple Developer ID signing + notarization (Team ID Designated Requirement), zero-AX `aerogrid-watchdog` launching `/usr/bin/open -g -n <canonical_bundle> --args --recover-only`, exact-bundle `--status-file` CLI delegation. |
| **Windows `WH_KEYBOARD_LL` eviction, `AltGr` clash, or stuck modifiers** | High | Dead hotkeys, broken European typing, or rogue typing after UAC/`Win+L` | Isolated `THREAD_PRIORITY_HIGHEST` hook thread + normalized Set-1 scan-code `ArcSwap` table (`< 5 µs`) + clear-only `GetAsyncKeyState` + full `AltGr` guard + dedicated `0xE8` injector thread + `WTS_SESSION_UNLOCK` reinstall. |
| **Stranded or clobbered windows after crash** | Critical | Severe UX failure (missing or displaced user windows) | 2-phase page-cache atomic WAL + non-blocking fail-safe `PlanCoordinator` + idempotent read-before-restore on macOS + platform-native watchdogs / 3s Wayland in-compositor auto-restore + `recover-windows`. |
| **Upstream AeroSpace spec drift during build** | Medium | Subtle incompatibility with newer user configs | Pin upstream baseline commit in `tests/differential/`, track upstream changelog, and gate core/config/CLI PRs on L3 Swift 6.4.3 differential oracle. |
