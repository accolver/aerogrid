# AeroGrid (`aerogrid`)

[Install AeroGrid on Mac or Linux](INSTALL.md) · [v0.2.0 prerelease notes](RELEASE_NOTES.md)

The roadmap numbers below describe engineering milestones. Published downloads use the workspace release version.

> **Status:** Implemented through `v0.5.0` Linux Wayland. Current focus: [Linux desktop validation](./tests/e2e/linux-wayland/README.md) and [macOS recovery testing](./tests/e2e/macos/README.md). Windows Alpha is paused after the offline Win32 classifier. See [TDD.md](./TDD.md) for release gates.

**AeroGrid** (`github.com/accolver/aerogrid`) is a single-repository, cross-platform, i3-inspired tiling window manager written in **Rust** that brings the exact tree paradigm, modal keybindings, CLI/IPC workflow, and drop-in `~/.aerospace.toml` configuration of [`nikitabobko/AeroSpace`](https://github.com/nikitabobko/AeroSpace) to **macOS, Linux (X11 & Wayland), and Windows**.

> **Build from source (macOS & Linux):**
> ```bash
> git clone https://github.com/accolver/aerogrid.git && cd aerogrid
> cargo xtask check                                    # fmt, clippy (-D warnings), DAG/SAST, full tests
> cargo xtask diff-oracle --rust-only                  # L3 differential oracle corpus + upstream a35cf19 patch SHA-256
> cargo test --workspace --all-targets --all-features  # L1 proptest, L2 snapshots/dumps, L3 oracle, L4 adversarial, Linux L5 Xvfb E2E
> ```
> - **macOS (`v0.3.0` Beta):** Build, linkage-audit, and inside-out sign `AeroSpaceRS.app` via `cargo xtask bundle-macos --release` (supports `--universal <arm64-dir> <x64-dir>`, `--notarize <keychain-profile>`, `--dmg`, `--cask-out`). Run the [watchdog recovery test](./tests/e2e/macos/README.md) only in an Accessibility-authorized disposable Aqua login.
> - **Linux X11 (`v0.4.0`):** Run `cargo run --bin aerospaced -- --backend x11 --display :0` (or against `Xvfb`/`Xephyr`), then control it with `cargo run --bin aerospace -- list-monitors`.
> - **Linux Wayland (`v0.5.0`):** Install the GNOME 46–51 or KDE Plasma 6 bridge via `cargo run --bin aerospace -- install-bridge gnome` (or `kde`), launch `aerospaced` (auto-detects GNOME/KDE via Session D-Bus before `DISPLAY`, or force `--backend gnome` / `--backend kde`), and run the headless Wayland verification suite via `bash tests/e2e/linux-wayland/run-headless-wayland-e2e.sh`.
>
> **Wayland upgrades and rollbacks:** Save your work, stop the daemon and disable the bridge before switching versions. [Refresh the per-user bridge](tests/e2e/linux-package/README.md#operator-notes) with the matching CLI, then log out and back in before enabling the bridge and starting the daemon. GNOME and KWin can keep running the previous code after an in-session toggle.

---

## 1. Objectives & Design Principles

1. **Drop-In `~/.aerospace.toml` Compatibility:** Existing macOS AeroSpace users can run their unmodified `~/.aerospace.toml` (`config-version = 1` or `2`, all 26 root keys, `cmd-h = []` shortcut-swallowing preserved verbatim), while multi-OS users can share a single dotfile via opt-in `[os.*]` overlays validated across all 5 target profiles (`macos`, `linux/x11`, `linux/gnome`, `linux/kde`, `windows`), explicit `mode.<name>.unbind`, and logical modifier aliases.
2. **One Engine, Every OS (Alternative A Architecture):** A single, zero-OS-dependency, zero-clock Rust core (`aero-core`) owns 100% of the window tree, 3-subpass tree normalization, virtual workspaces, DPI-aware proportional layout math, binding modes, rule matching, and CLI/IPC semantics. Platform backends are thin sensors and actuators.
3. **Preserve Hard-Won Upstream Solutions — Fix Known Structural Limits:** Carry forward every battle-tested macOS workaround from `nikitabobko/AeroSpace` (per-PID AX worker threads, batch-scoped `AXEnhancedUserInterface` guard, `Size → Position → Size`, 137+ `ax-dumps/` window-classification fixtures, Dock-aware optimal corner parking, proactive `closed_windows_cache`, Carbon hotkeys + Secure Input HUD) while eliminating upstream's runtime tree-type `die()` checks, `@MainActor` async reentrancy races, negative-width monitor-switch math, and `/tmp` IPC security gaps.
4. **Honest Platform Capabilities:** Never hide OS limits behind broken hacks. Where an OS compositor restricts capabilities (e.g., KDE Plasma 6 `KGlobalAccel` rejecting bare unmodified single-key grabs or lacking KWin script pointer warping; Windows lacking a universal OS native-fullscreen API), backends advertise explicit `BackendCapabilities` bitflags so `aero-config` emits actionable startup diagnostics.
5. **Never Strand User Windows:** Window hiding/parking on macOS, Linux X11, Wayland, and Windows carries real crash risk. Every backend is protected by an atomic page-cache **Write-Ahead Log (WAL)** coordinated off-Brain via a fail-safe `PlanCoordinator`, platform-native out-of-process watchdogs or in-compositor Wayland disconnect auto-restore timers, clean shutdown hooks, and `aerospace recover-windows`.
6. **Strict Platform Rollout Order:** **macOS first** (drop-in upstream parity + differential oracle) → **Linux second** (X11 standalone WM + Wayland GNOME/KDE bridges) → **Windows third** (Win32/DWM + Shell COM cloaking + Named Pipes).

---

## 2. High-Level Architecture

```mermaid
flowchart TB
    subgraph Clients["Control Surfaces"]
        CLI["aero-cli (`aerospace`)\nThin <5ms CLI & JSONL `subscribe`"]
        CFG["~/.aerospace.toml\nv1/v2 + 5-profile [os.*] overlays"]
        HK["OS Global Hotkeys\nDual logical + ANSI physical keymaps"]
    end

    subgraph Daemon["aero-daemon (2-Lane Brain Actor + PlanCoordinator)"]
        CORE["aero-core (Pure Rust, 0 OS deps, SimInstant)\nSlotMap Tree · Normalizations · Proportional Layout\nVirtual Workspaces · Modal FSM · Window Rules"]
        RECON["Dual Echo FSMs (Geometry + Focus)\nSerialized ShellTransaction · Non-blocking WAL PlanCoordinator"]
        IPC["aero-ipc\nHardened UDS (macOS/Linux) · Named Pipes (Windows)\nv1 Upstream Parity + v2 Structured Events"]
    end

    subgraph Platform["aero-platform (`PlatformBackend`, `MockPlatformBackend`) & `aero-classify`"]
        MAC["aero-backend-macos\nPer-PID CFRunLoop AX Workers\nCarbon Hotkeys · CoreAudio/AudioToolbox"]
        X11["aero-backend-linux-x11\n100% Pure-Rust x11rb Non-Reparenting WM\nICCCM/EWMH · RandR 1.5 · XKB GetMap"]
        WL["aero-backend-linux-wayland\nAsync Bridge Reconciler\nGNOME 46-51 ESM · Plasma 6 QML KWin"]
        WIN["aero-backend-windows\nSetWinEventHook · SetWindowPos\nIApplicationView Cloak · Set-1 WH_KEYBOARD_LL"]
    end

    CLI <--> IPC
    CFG --> CORE
    HK --> CORE
    IPC <--> CORE
    CORE --> RECON
    RECON <--> MAC & X11 & WL & WIN
```

### Core Architectural Choices

| Component | Decision | Why |
|---|---|---|
| **Language** | **Rust** (single Cargo workspace) | First-class native OS bindings across all 3 platforms (`objc2`, `x11rb`/`zbus`, `windows`), zero GC pause in input hooks, safe FFI boundaries, deterministic memory & concurrency. |
| **Tree Model** | Typed generational arenas (`slotmap::SlotMap`) in an owned `WorldState: Clone + Send` | Compile-time elimination of illegal parent-child edges, zero `RefCell` panics, O(µs) world snapshots (replaces upstream's duplicate `FrozenWorld` hierarchy), fully parallel unit/property tests. |
| **Concurrency** | 2-Lane Brain actor (`aero-daemon`: immediate OS Causal Queue + serialized `ShellTransaction` command lane + Coalesced Background Queue) + off-thread Tokio `PlanCoordinator` & OS workers | Brain executes pure state reductions in `< 0.5 ms` with **zero blocking OS RPCs**, preserves strict happens-before causality, prevents mid-flight `Shell` AST suspension races, and eliminates per-PID WAL head-of-line blocking. |
| **Layout Math** | Strictly positive proportional weights + largest-remainder pixel allocation + symmetric water-filling clamp + `CoordSpace` DPI scaling | Matches upstream single-monitor `resize` pixel-for-pixel while eliminating upstream's negative-width monitor-switch bug and keeping gaps, accordion padding, and resize steps visually uniform across 100%–250% DPI monitors. |
| **Reconciliation** | Ordered multi-phase `DesiredLayoutPlan` + **Dual Echo FSMs (Geometry + Focus)** + Circuit Breaker | Prevents chained-command races (`workspace` + `focus` + `move-mouse`), eliminates focus ping-pong and geometry echo loops, encapsulates Windows cross-DPI Pass 1→2 cleanly, and never oscillates against `min_size` clamps. |
| **Linux Wayland** | Thin in-compositor DE bridges (EGO-compliant GNOME 46–51 ESM + Plasma 6 `declarativescript` KWin) over local IPC | Wayland forbids external WMs by design (and GNOME 50 excised X11). Bridges act purely as dumb sensors/actuators while `aero-core` owns 100% of tree/workspace logic; avoids Sway/i3 impedance mismatch and multi-year Smithay compositor scope pre-1.0. |

---

## 3. Platform Support & Capability Matrix

| Capability | macOS (`aero-backend-macos`) | Linux X11 (`aero-backend-linux-x11`) | Linux GNOME Wayland (Bridge) | Linux KDE Plasma 6 (Bridge) | Windows 10/11 (`aero-backend-windows`) |
|---|:---:|:---:|:---:|:---:|:---:|
| **Window Control** | `AXUIElement` (`Size → Pos → Size`, batch `AXEnhancedUserInterface` guard) | 100% pure-Rust `x11rb` non-reparenting WM (`SubstructureRedirect`, ICCCM §4.1.5) | Mutter `move_resize_frame` (after `first-frame` & `compat.unmaximize`) | KWin `window.frameGeometry` (clears native `window.tile = null`) | Per-window `SetWindowPos` + `DWMWA_EXTENDED_FRAME_BOUNDS` + encapsulated two-pass cross-DPI |
| **Virtual Workspace Hiding** | Offscreen 1px Dock-aware corner parking (Zoom 0px quirk) | Native `UnmapWindow` + `WM_STATE = IconicState` (zero bleed) | `Main.wm.skipNextEffect` + `win.minimize()` (EGO `"user"`-mode compliant) | `minimized` + `skipTaskbar`/`skipSwitcher`/`skipPager` | Shell COM `IApplicationView::SetCloak` + `ITaskbarList2` + `IVirtualDesktopManager` guard |
| **Modal Hotkeys (Bare Keys)** | Full (Carbon `RegisterEventHotKey`, ANSI physical keys, unbound pass-through) | Full (`XGrabKey` per mode via pure-Rust XKB Group-0 logical keys, unbound pass-through) | `grab_accelerator(flags)` + `allowKeybinding` (`main`); `Main.pushModal(grab)` OSD (swallows unbound) | `zbus` `org.kde.kglobalaccel` (`SetPresent \| NoAutoloading`, 4-int keys) for chords; opt-in QML modal overlay | Full (dedicated `WH_KEYBOARD_LL` thread + normalized Set-1 scan-code `ArcSwap` table + full `AltGr` guard + dedicated `0xE8` injector) |
| **Panel / Bar Struts** | Native menu bar & Dock (`NSScreen.visibleFrame`) | Full root-relative `_NET_WM_STRUT_PARTIAL` (Polybar, etc.) | Full (`get_work_area_for_monitor`) | Full (`KWin.Workspace.clientArea`) | `MONITORINFO.rcWork` + DPI-scaled auto-hide taskbar edge guard |
| **Pointer Warping (`move-mouse`)** | Full (`CGEvent` at `cghidEventTap`) | Full (`warp_pointer` + sequence-filtered `EnterNotify`) | Full (`global.stage.context` shimmed for GNOME 46–51) | Unavailable in KWin Script API (explicitly warned) | Full (`SetCursorPos` in DPI-aware physical coords) |
| **IPC Transport** | Hardened UDS in `getpwuid_r`-resolved `~/.local/state/aerospace-rs/s.sock` (fallback `_CS_DARWIN_USER_CACHE_DIR`, `dirhelper`-immune) | Hardened UDS in `$XDG_RUNTIME_DIR` (fallback `/run/user/<uid>` → `$XDG_STATE_HOME`) + mutual `SO_PEERCRED` | Same Linux UDS (+ D-Bus-PID-verified `gnome-bridge.sock`) | Same Linux UDS (+ D-Bus-PID-verified `zbus` `PollCommands` 10–15s heartbeat replay) | Named Pipe (`\\.\pipe\...`) with user-SID DACL + Medium IL SACL + non-`async` `ImpersonateNamedPipeClient(OpenAsSelf=TRUE)` |
| **Crash Recovery** | 2-phase WAL + zero-AX `aerospaced-watchdog` → `open -g -n <bundle> --args --recover-only` (idempotent read-before-restore) | Atomic WAL + inherited-pipe `--watchdog` (`MapWindow` + `NormalState`) | In-compositor 3s disconnect auto-restore + `GnomeBridge.RecoverWindows()` D-Bus | In-compositor 3s disconnect auto-restore + `kglobalaccel` cleanup + KWin `/Scripting` recovery | Atomic WAL + `ShellExecuteExW` `--watchdog` (STA COM, pre-mutex dispatch) + `aerospace recover-windows` |
| **Privileged / Restricted Windows** | App Sandbox disabled; inside-out Developer ID signing + notarization | N/A (WM owns X server) | N/A (runs in `gnome-shell`) | N/A (runs in `kwin_wayland`) | Signed MSI (`uiAccess="true"` in `%ProgramFiles%`, `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` child de-escalation); graceful skip in Scoop ZIP |

---

### macOS Accessibility setup

On first launch, AeroGrid opens System Settings and slides a small panel into place. Drag the app from the panel into the Accessibility list, then turn it on. If it’s already listed, just turn it on. You can also use **+** to choose the installed bundle (`AeroGrid.app` or the default build name `AeroSpaceRS.app`). AeroGrid starts managing windows once macOS confirms access. Close the panel to cancel. With Reduce Motion enabled, the panel appears without sliding.

### macOS menu bar

The menu bar shows one workspace per display from left to right, for example 1 | **2** | A. Bold text marks the focused display. Switching workspaces changes the corresponding label. Click the text to switch workspaces. Occupied workspaces appear first. Icons show which apps have windows there, with a number for multiple windows from the same app. Hover for names and counts. Empty workspaces appear five per row below the divider. Use the Empty workspaces submenu for keyboard navigation or to see full names.

**Edit Config…** opens the active file. Change the layout for new workspaces, split direction, accordion padding, login and automatic reload, or choose **Edit TOML…** for all settings. **Save & Reload** validates the file before writing. If the file changed on disk, reopen it. With embedded defaults, the first save or external edit creates `~/.aerospace.toml`.

**Open in Editor** is available in both the dropdown and settings form. It launches a private `.command` in the default terminal handler, using AeroGrid’s inherited `$EDITOR`, then interactive zsh’s `$EDITOR`, then `/usr/bin/vi`. Quoted arguments are supported. After an external edit, choose **Reload Config** if automatic reload is off.

On macOS, `move left|down|up|right` moves a floating window by 50 points up to the work area edge. Tiled windows keep their usual tree movement. A first switch to floating limits each dimension to 80% of the work area. Later toggles reuse the last floating frame.

### Nested accordion layouts

With opposite-orientation normalization enabled, `layout h_accordion v_accordion` (in either order) keeps a nested tile group on its current axis when entering accordion mode. For example, two windows stacked on the right become a vertical accordion without moving the window on the left. Repeat the command to rotate the accordion. At the workspace root, your configured order still applies.

### Plasma tray actions

Reinstall the matching KWin bridge with `aerospace install-bridge kde` and reload it before upgrading a running session. Older bridges can report success when a window stays minimized. Tray actions require the current same-user `org.kde.plasmashell` D-Bus owner. Other panels can display the menu but cannot activate it. This trusts ownership of the session role, including a replacement owner, rather than verifying the executable. In read-only mode, only Quit is available; it leaves windows and the recovery journal alone.

### Drag a tile into floating mode

Hold **Option** (macOS) or **Alt** (X11 or GNOME) before starting a title-bar move. Drag the window to the desired position. On macOS release Option before releasing the mouse button to avoid [native half-screen snapping](https://github.com/accolver/aerogrid/issues/61). It stays floating, and the other tiles fill the gap. Use `aerospace layout tiling` to put the focused window back. Plain dragging still swaps tiles. Resizing or clicking without a move does not detach a tile.

For browsers, use the browser's own tab strip to combine tabs. AeroGrid changes window placement, not tab ownership. The gesture needs a native window move; on GNOME, install the updated bridge. [Plasma's QML bridge](https://github.com/accolver/aerogrid/issues/38) lacks reliable modifier information and retains ordinary dragging.

## 4. Seamless `~/.aerospace.toml` Migration & Cross-Platform Config

An unmodified upstream `~/.aerospace.toml` (`config-version = 1` or `2`) runs **verbatim** on macOS—including all 26 root keys, all 45 CLI commands, `cmd-h = []` shortcut swallowing, embedded shell expressions (`|`, `&&`, `||`, `;`), dynamic per-monitor `[gaps]`, `[key-mapping]`, `[workspace-to-monitor-force-assignment]`, and both modern (`if = "test ..."`) and legacy `[[on-window-detected]]` matchers.

### Resize shortcuts

By default, **Option–Minus** shrinks the focused tile and **Option–Equal** grows it by 100 points on macOS, subject to layout limits. Holding either shortcut repeats the same step.

To change the step, edit these entries under `[mode.main.binding]` in `~/.aerospace.toml`. This example restores the 50-point step. You can use different amounts for each direction.

```toml
[mode.main.binding]
alt-minus = 'resize smart -50'
alt-equal = 'resize smart +50'
```

Run `aerospace reload-config` to apply the changes. If you have no config file, start with a copy of the [full default configuration](crates/aero-config/default-config.toml) to keep the other shortcuts. A user file replaces the embedded defaults.

### Cross-platform overlays

Users sharing one dotfile across macOS, Linux, and Windows can opt into cross-platform overlays—**validated across all five synthesized OS/backend profiles (`macos`, `linux/x11`, `linux/gnome`, `linux/kde`, `windows`) on every OS** so editing on macOS immediately catches typos in Linux or Windows sections:

```toml
config-version = 2
default-root-container-layout = 'tiles'

# Optional portable modifier alias (opt-in; standard alt/ctrl/cmd/shift work identically to upstream)
[key-mapping.modifier-aliases]
mod = 'alt'

[mode.main.binding]
mod-h = 'focus left'
mod-j = 'focus down'
mod-k = 'focus up'
mod-l = 'focus right'
mod-shift-semicolon = 'mode service'

[mode.service.binding]
esc = ['reload-config', 'mode main']
r = ['flatten-workspace-tree', 'mode main']
f = ['layout floating tiling', 'mode main']

# Platform-specific overlays (`key = []` still grabs & swallows; use `unbind` to pass through!)
[os.macos]
automatically-unhide-macos-hidden-apps = true

[os.macos.mode.main.binding]
cmd-h = []                                      # Upstream-compatible grab & swallow
mod-enter = 'exec-and-forget open -na Ghostty'

[os.linux.key-mapping.modifier-aliases]
mod = 'alt'                                     # Or 'super' (with GNOME conflict helper)

[os.linux.mode.main]
unbind = ['mod-shift-semicolon']                # Explicit pass-through unbind in overlays

[os.linux.mode.main.binding]
mod-shift-s = 'mode service'
mod-enter = 'exec-and-forget ghostty'

[os.linux.kde]
modal-overlay = false                           # Opt-in frameless QML bare-key OSD on Plasma 6

[os.windows.mode.main.binding]
mod-enter = 'exec-and-forget wt.exe'            # Default Windows shell auto-resolves pwsh -> powershell.exe

# Cross-OS window rules use sibling `os` filter + unified FormatVars (works with modern `if = "test ..."`)
[[on-window-detected]]
os = ['linux', 'windows']
if = "test %{app-name} ~= 'Firefox' && test %{window-title} ~= 'Picture-in-Picture'"
run = 'layout floating'
```

---

## 5. Best Practices Adopted from Upstream AeroSpace

We explicitly carry forward upstream's real-world fixes—rather than rediscovering them the hard way:

- **Per-PID AX Worker Threads (macOS):** Dedicated OS thread (256–512 KiB stack) + `CFRunLoop` + 2-bucket coalescing mailbox per running app with `AXUIElementSetMessagingTimeout(..., 1.0)` and elapsed-time-verified timeout-safe GC so a hung/debugging app never freezes hotkeys or loses its tiling slots.
- **5-Stage Window Classification + Multi-OS Fixture Corpora (`aero-classify`):** Replicates AeroSpace's battle-tested macOS `Popup` / `Dialog` / `Window` heuristics verified against all **137+ upstream `ax-dumps/` JSON5 fixtures**—and applies the exact same pure-Rust offline fixture pattern to Linux `x11-dumps/`, `wayland-dumps/`, and Windows `win32-dumps/`.
- **CRDT-Style Tombstones & Proactive `closed_windows_cache`:** Preserves tree topology across screen locks, hidden native Spaces, and native tabs by snapshotting `WorldState` proactively before window removals (not waiting for late OS lock notifications).
- **Batch-Scoped `AXEnhancedUserInterface` Guard & `Size → Pos → Size`:** Prevents half-resized Chromium/Electron/Firefox frames and cross-monitor clamping without per-window Chromium AX-tree thrashing or hung-app restore stalls.
- **Anti-Flicker Ordered Layout Phases:** Shows incoming workspace windows before hiding outgoing ones via a non-blocking Tokio `PlanCoordinator`, with OS-correct focus ordering (focus before unmap on X11) and pointer warp strictly sequenced after target frame apply.
- **Hold to resize on macOS.** Bind a shortcut to a single relative resize such as `alt-shift-r = 'resize width +4'`. Tap for one step or hold for continuous resizing. Release the shortcut or change modes to stop. A 30-second safety limit ends a long hold. Absolute sizes and compound commands stay single-shot.
- **Carbon Hotkeys + Secure Input Culprit HUD (macOS):** Zero overhead on normal typing, works across input sources (`qwerty`/`dvorak`/`colemak` + ISO `sectionSign`), and identifies leaking Secure Input PIDs via IOKit—plus a tray escape hatch if `SecureInput` engages inside `service` mode.
- **Error-Accumulating Config Parser & Dual Exit Codes:** Collects all config diagnostics in one pass (with `ConfigBacktrace` + `file:line:col` spans + did-you-mean suggestions) and preserves AeroSpace's exit code convention (`0` = success/true, `1` = conditional false, `2` = error).

---

## 6. Repository Structure

```text
aerogrid/
├── Cargo.toml
├── README.md                        # High-level vision, architecture & roadmap (this file)
├── TDD.md                           # Implementation-ready Technical Design Document
├── AGENTS.md                        # Engineering rules, SAST guardrails & verification policy
├── crates/
│   ├── aero-core/                   # Pure WorldState, SlotMap tree, 3-subpass norm, proportional layout, dual FSMs
│   ├── aero-cli-args/               # CLI arg parser, embedded shell AST, %{format-var} engine
│   ├── aero-config/                 # TOML v1/v2 parser, diagnostics, 5-profile [os.*] validation, dual keymaps
│   ├── aero-classify/               # Pure zero-FFI window classifiers (macOS/X11/Wayland/Win32) + fixture tests
│   ├── aero-ipc/                    # Hardened v1/v2 framed protocol, ring-buf subscribe, mutual-auth UDS & Named Pipes
│   ├── aero-platform/               # PlatformBackend, BackendCapabilities, PlatformError, SimClock, MockPlatformBackend
│   ├── aero-backend-macos/          # objc2 AX workers, Carbon hotkeys, AudioToolbox volume, Dock-aware corner hide, tray
│   ├── aero-backend-linux-common/   # Pure-Rust zero-FFI Linux volume (wpctl/pactl), systemd --user, 0700/0600 fs security
│   ├── aero-backend-linux-x11/      # 100% pure-Rust x11rb RustConnection WM, ICCCM/EWMH, RandR 1.5, XKB GetMap
│   ├── aero-backend-linux-wayland/  # Async Wayland reconciler, GNOME UDS & KDE zbus D-Bus + kglobalaccel + SNI tray
│   ├── aero-backend-windows/        # SetWinEventHook, SetWindowPos, IApplicationView cloak, Set-1 WH_KEYBOARD_LL
│   ├── aero-watchdog/               # Minimal zero-Tokio/zero-AppKit crash recovery watchdog binary
│   ├── aero-daemon/                 # 2-lane Brain actor, PlanCoordinator, WAL journal, watchdog, config watcher, tray
│   └── aero-cli/                    # Thin <5ms console binary (`aerospace`), zero OS-windowing deps
├── bridges/
│   ├── gnome-shell/                 # EGO-compliant GNOME 46–51 ESM extension (`extension.js`, `compat.js`, `protocol.js`)
│   └── kwin-plasma6/                # Plasma 6 KWin `declarativescript` KPackage (`main.qml`, 2 `KWin.DBusCall` slots)
├── flake.nix                        # Nix Flake package & Home Manager / devShell definition
├── packaging/
│   └── linux/                       # XSession desktop entry, systemd --user unit, PKGBUILD, RPM spec, Debian rules/control
├── fixtures/
│   ├── ax-dumps/                    # 137+ upstream macOS AX JSON5 dumps
│   ├── x11-dumps/                   # Real X11 property & hints dumps
│   ├── wayland-dumps/               # Real GNOME/KWin Wayland descriptor dumps
│   ├── win32-dumps/                 # Real Win32/DWM/UWP/UIPI dumps
│   └── configs/                     # Upstream default, i3-like, and cross-OS config corpus
└── tests/
    ├── differential/                # Pinned Swift 6.4.3 upstream AeroSpace oracle driver (macOS)
    └── e2e/                         # Real-OS test harnesses (macOS Cocoa/CGVirtualDisplay, Linux Xvfb/Wayland, Windows)
```

---

## 7. Verification Strategy

A **5-layer verification pyramid** runs continuously in CI so platform backends never regress core invariants:

1. **L1 — `proptest` State-Machine Invariants (`aero-core`):** Random 50–500 command sequences proving structural invariants `I1`–`I10`, normalization tightness, MRU permutation integrity, symmetric water-filling `resize` bounds, and exact zero-overlap pixel partitioning on every PR.
2. **L2 — Golden Snapshots, Ported Upstream Suites & Classifier Corpora (`aero-classify`):** All ~49 upstream `AppBundleTests` suites running in parallel, `insta` CLI/diagnostic snapshots, 5-profile `[os.*]` config tests, and offline window-classifier fixtures (`ax-dumps/`, `x11-dumps/`, `wayland-dumps/`, `win32-dumps/`).
3. **L3 — Upstream Differential Oracle (macOS):** Automated comparison of `aero-config` and `aero-core` command outputs, physical rects, and exit codes against a pinned Swift 6.4.3 upstream `nikitabobko/AeroSpace` driver on PRs touching core/config/CLI crates, with an explicit allowlist for intentional improvements.
4. **L4 — Adversarial `MockPlatformBackend` + `SimClock` + Continuous Fuzzing:** Deterministic fault injection (echo storms, rapid `tx_gen` resizes, suspended `ShellTransaction` races, focus ping-pong, `min_size` clamps, mid-apply window death, WAL write failures, hung apps, UIPI `AccessDenied`, IPC 4 GiB DoS frames, `v1` auth-downgrade attempts, stalled subscribers) plus `cargo-fuzz` from `v0.1.0`.
5. **L5 — Real-OS End-to-End Harnesses:**
   - **Linux:** `Xvfb + RANDR + XTEST` dual-monitor E2E on every PR; prebuilt GHCR headless `gnome-shell --wayland --headless --virtual-monitor` (GNOME 46–51 + Rawhide nightly; latest stable PR) & `kwin_wayland --virtual --output-count 2` matrix.
   - **macOS:** Self-hosted Apple Silicon Tart VM running an auto-logged-in Aqua GUI session (SIP enabled, TCC granted *only* to `AeroSpaceRS.app` via pre-authorized CI cert), `CGVirtualDisplay` dual-monitor helper, and native Cocoa fixture apps (including `kill -9` and `killall AeroSpaceRS` TCC recovery tests).
   - **Windows:** Hosted `windows-latest` Named Pipe SDDL/Low-IL/SQOS/High-IL/first-instance/UNC/mutex PR smoke tests, plus nightly interactive test-signing multi-DPI VM (`IddSampleDriver`) and Secure-Boot signed-MSI Release VM verifying `TokenUIAccess == 1`, `exec-and-forget` child de-escalation (`0x2000`), logon startup, and elevated-window watchdog uncloak.

---

## 8. Versioned Roadmap (`v0.1.0` → `v1.0.0`)

### Outstanding validation work

- [ ] **P0 macOS recovery:** Resolve [unreachable windows on reconnect](https://github.com/accolver/aerogrid/issues/8) and [parking drift after unplug](https://github.com/accolver/aerogrid/issues/9). Repeat the [authorized Aqua trials](MACOS_TODO.md) on the final candidate.
- [ ] **P1 macOS:** Complete the [daily-driver checklist](MACOS_TODO.md), including mixed-DPI hotplug, physical shortcuts, real apps and release-build profiling.
- [ ] **P1 Linux:** Extend Xvfb, GNOME 46 and KWin 6.3 coverage to interactive X11 and additional compositor versions. Test physical shortcuts, GTK and Qt apps, lock/unlock, suspend/resume and bridge restarts. Verify focus and window visibility independently after each transition.
- [ ] **P1 Linux displays:** Exercise mixed-scale monitors, primary-display changes and unplug/reconnect with parked windows. Crash while a display is absent and verify all windows are reachable without moving visible controls.
- [ ] **Release readiness:** Record tested revisions, session versions and sanitized results for 24-hour soaks, extended fuzzing and release performance against [TDD §12](TDD.md). Resolve P0/P1 findings before release sign-off.

Linux issues: [displays](https://github.com/accolver/aerogrid/issues/28) · [real apps](https://github.com/accolver/aerogrid/issues/29) · [session lifecycle](https://github.com/accolver/aerogrid/issues/30) · [compositor versions](https://github.com/accolver/aerogrid/issues/31) · [performance](https://github.com/accolver/aerogrid/issues/32) · [soak](https://github.com/accolver/aerogrid/issues/33) · [packages](https://github.com/accolver/aerogrid/issues/34) · [interrupted recovery](https://github.com/accolver/aerogrid/issues/35).

See the [operator test plan](MANUAL_VALIDATION.md) for physical display, browser, session and migration checks.

**X11 recovery:** If startup exits with an unresolved journal, preserve the file and check that the original X server and client processes are available. Retry `aerospaced --recover-only` on the original display before restarting. The daemon refuses to overwrite unresolved records. Windows missing `_NET_WM_PID` and same-process XID reuse remain [a release blocker](https://github.com/accolver/aerogrid/issues/46).

**X11 endurance run.** On a dedicated Linux host with Xvfb and `/proc` available, run:

```sh
AEROGRID_X11_SOAK_SECONDS=86400 cargo test --release -p aero-daemon \
  --test l5_linux_x11_e2e workspace_churn -- --nocapture
```

Allow extra time for compilation and watchdog cleanup. The default test runs 32 switches; the optional duration accepts 1–86400 seconds and always finishes a full pair. It checks each desktop against the journal, samples daemon private KiB, descriptors and tasks every minute, then kills the daemon and verifies recovery. Save the revision, Xvfb version and output for [#33](https://github.com/accolver/aerogrid/issues/33). Review growth after warmup separately: the three-window fixture does not establish the full desktop memory budget.

Release issues: [extended fuzzing](https://github.com/accolver/aerogrid/issues/36) · [security review](https://github.com/accolver/aerogrid/issues/37) · [migration](https://github.com/accolver/aerogrid/issues/44). [Windows work is paused](https://github.com/accolver/aerogrid/issues/45). The cross-platform release gates below still apply.

### Milestones

Rollout strictly follows **macOS first → Linux second → Windows third**, while keeping the pure core, config parser, fuzzers, and mock verification suite compiling and green on all three OSes from `v0.1.0`.

| Version | Milestone | Scope & Key Features | Release / Verification Gate |
|---|---|---|---|
| **`v0.1.0`** | **Pure Core, Config, Shell & Mock Foundation** | • `aero-core`: `SlotMap` tree, invariants `I1`–`I10`, tombstones, `PendingTransition`, 3-subpass normalization, proportional `tiles`/`accordion` + `CoordSpace` DPI math, symmetric water-filling `resize`, exact `FloatingFocusProjection`, Geometry & Focus Echo FSMs (`SimInstant`).<br>• `aero-config`: Verbatim `~/.aerospace.toml` (`v1`/`v2`, all 26 root keys, `[]` swallow preserved), 5-profile `[os.*]` validation, `mode.<name>.unbind`, dual logical/physical `CompiledKeymap`.<br>• `aero-cli-args` + `aero-ipc` + `aero-cli` + `aero-daemon` core: Core command AST, exact upstream embedded shell (`\|`, `&&`, `\|\|`, `;`), `%{format-var}`, 2-lane Brain actor + `PlanCoordinator`, hardened Unix UDS (`v1`/`v2`), ring-buffer JSONL `subscribe`.<br>• `MockPlatformBackend` (`aero-platform`) + `SimClock` + day-1 `cargo-fuzz` harnesses (IPC, TOML, shell). | L1 `proptest` (`I1`–`I10`), L2 ported upstream core/config/wire tests, L4 adversarial fault-injection suite, and `cargo-fuzz` smoke green on macOS, Linux, and Windows CI. |
| **`v0.2.0`** | **macOS Alpha (First Live OS)** | • `aero-classify::macos` (all 137+ `ax-dumps/` green across all CI OSes).<br>• Minimal `AeroSpaceRS.app` bundle (`LSUIElement = YES`, `io.aerospace-rs.daemon[.debug]`, stable local dev signing) + `AXIsProcessTrustedWithOptions` startup gate.<br>• `aero-backend-macos` (`objc2` suite): per-PID `CFRunLoop` AX workers (256–512 KiB stacks, 2-bucket coalescing mailbox), 1s AX timeout + 750ms discrimination, batch `AXEnhancedUserInterface` (`needs_eui_restore`) + `Size → Pos → Size`, `tiling_height_inset = 1`, Dock-aware corner parking (Zoom 0px quirk), Stage 0 `CGEventSourceButtonState` tab-drag deferral.<br>• Carbon `RegisterEventHotKey` (`Carbon` link, `OSStatus` checks, `IsoSection`, dynamic modal modes), unified `focus_gen`/`FocusApplied` (`AXRaise` before `ActivateIgnoringOtherApps`), `Cmd+Tab` unhide, `move-mouse`.<br>• Core live tiling/workspace/monitor/list commands, proactive `closed_windows_cache`, GCD signal shutdown, 2-phase WAL + zero-AX `aerospaced-watchdog` (`posix_spawn` pipe) → `/usr/bin/open -g -n <canonical_bundle> --args --recover-only` (idempotent read-before-restore + `--status-file`). | Daily-drivable on single- and multi-monitor macOS; all 137+ `ax-dumps/` pass; zero echo oscillation on Terminal/Safari/Chrome/VS Code/Electron; `kill -9` and `killall AeroSpaceRS` restore 100% of hidden windows with zero visible-window clobber. |
| **`v0.3.0`** | **macOS Beta (Drop-In Upstream Parity)** | • Full **45-command parity** (`eval`, `test`/`test-not`, `echo`, `run-callback`, `trigger-binding`, `debug-windows`, `config`, `list-exec-env-vars`, `macos-native-fullscreen`, `macos-native-minimize`, `volume [--no-gui]` via `objc2-audio-toolbox` `VirtualMainVolume` + `NSPanel` HUD, `subscribe`).<br>• One-sided multi-level mouse drag-resize, drag-to-swap, `visible_workspace`-scoped `focus-follows-mouse`, `leftMouseDown` click tracking.<br>• Full `[[on-window-detected]]` (modern `if = "test ..."` + legacy matchers + 500ms title hydration), `automatically-unhide-macos-hidden-apps`, `experimental-native-tabs` (atomic `WindowHandleRemapped` + observer/WAL transfer).<br>• 2× Retina menu bar tray + non-`main` mode escape, Secure Input IOKit HUD, `SMAppService`, 200ms `auto-reload-config`, inside-out Developer ID signing + notarization + Homebrew Cask. | **L3 Differential Oracle** (pinned Swift 6.4.3 upstream driver) passes with zero unallowlisted divergences; L5 Tart Aqua VM + `CGVirtualDisplay` E2E green (asserting `CGPreflightScreenCaptureAccess() == false` & TCC-isolated `kill -9` recovery); unmodified `~/.aerospace.toml` runs verbatim. |
| **`v0.4.0`** | **Linux X11 Production Backend** | • `aero-classify::x11` + `x11-dumps/`.<br>• `aero-backend-linux-x11`: 100% pure-Rust `x11rb::rust_connection::RustConnection` + `xkb::get_map` + `xkeysym` (zero `libxcb`/`libxkbcommon` link!); ICCCM §2.8 `WM_S0` + `--replace` + `QueryTree` + `SelectionClear`.<br>• Full EWMH/ICCCM (`MapRequest`, `ConfigureRequest` + synthetic `ConfigureNotify`, `wait_for_event_with_sequence()`, 4 focus models with fresh server timestamps, root-relative `_NET_WM_STRUT_PARTIAL`, `_GTK_FRAME_EXTENTS`, Polybar desktop sync, `Xft.dpi` scaling, mapped `INPUT_ONLY` `wm_check_win`, focus-before-unmap).<br>• Native `UnmapWindow` + `IconicState` + synthetic-vs-real `UnmapNotify` state machine; inherited-pipe Linux `--watchdog`.<br>• Dynamic lock-mask `XGrabKey` (XKB Group-0 logical keys), `XGrabButton(Button1)` + RAII `REPLAY_POINTER`, drag-to-swap/resize, `warp_pointer` + sequence-filtered `EnterNotify`, `/usr/share/xsessions/aerospace.desktop`, `$XDG_RUNTIME_DIR` IPC + mutual `SO_PEERCRED`. | **L5 Linux `Xvfb + RANDR + XTEST` E2E** (dual-monitor split, Polybar struts, CSD shadows, modal `XTest` keys, `--replace`, `kill -9` watchdog recovery) passing on GitHub Actions on every PR. |
| **`v0.5.0`** | **Linux Wayland Support (GNOME & KDE Bridges)** | • Session auto-detection (`org.gnome.Shell`/`org.kde.KWin` D-Bus before `DISPLAY` — safe on GNOME/KDE-on-X11!), `systemd --user` unit (`StartLimitIntervalSec=60s`, `StartLimitBurst=3`, `RestartSec=5s`), `aero-classify::wayland` + `wayland-dumps/`, `aero-backend-linux-wayland` async reconciler + multi-signal Linux lock watcher (`LockedHint`/`PrepareForSleep`/`ScreenSaver`), Linux `VOLUME_CONTROL` (PipeWire/PulseAudio).<br>• **GNOME Shell ESM Bridge (46–51, EGO `"user"`-mode compliant):** `compat.js` (`global.stage.context`), `Main.wm.skipNextEffect` + `minimize()`, `grab_accelerator(flags)` + `allowKeybinding` cleanup + conflict scanner (`--resolve-conflicts`), `Main.pushModal(grab)` + `ModalAck`, drag-to-swap/resize, D-Bus-PID-authenticated `gnome-bridge.sock`, 3s disconnect auto-restore + `RecoverWindows()` D-Bus, native `PanelMenu.Button`.<br>• **KDE Plasma 6 KWin Bridge:** `declarativescript` (`main.qml`, `import org.kde.kwin as KWin`, 2 `KWin.DBusCall` slots) + `zbus` epoch/replay `PollCommands` (10–15s heartbeat) + D-Bus-PID auth; dynamic hotkeys via `zbus` `org.kde.kglobalaccel` (`0x6` `SetPresent \| NoAutoloading`, 4-int padded keys, `aerospace-rs` component + crash cleanup); `window.tile = null`, `window.desktops = [Workspace.desktops[0]]`, `skipTaskbar`/`skipSwitcher`/`skipPager`, `Qt.callLater()` focus, 3s disconnect auto-restore + `/Scripting/Script<id>` recovery, direct pure-`zbus` `StatusNotifierItem` + `com.canonical.dbusmenu` tray, opt-in `[os.linux.kde] modal-overlay`.<br>• `.deb`, `.rpm`, AUR, Nix Flake + `aerospace install-bridge (gnome\|kde)`. | **L5 Prebuilt GHCR Headless Wayland Matrix** (`gnome-shell --wayland --headless --virtual-monitor` across GNOME 46–51 & `kwin_wayland --virtual --output-count 2`) green; `shexli`/ESLint clean; shared macOS+Linux dotfile verified. |
| **`v0.6.0`** | **Windows Alpha (Win32 / DWM / Named Pipes)** | • `aero-classify::win32` + `win32-dumps/` (4-stage opt-out, `IVirtualDesktopManager` `GA_ROOTOWNER` + fail-open, `ApplicationFrameHost` UWP child-PID, WinUI 3, `NAMECHANGE` 500ms hydration, corrected fullscreen math, Win11 Snap blocklist).<br>• `aero-backend-windows`: 6-range `SetWinEventHook`, hidden top-level broadcast window (`WM_CLOSE` + `ENDSESSION_CLOSEAPP` clean shutdown, `WTS_SESSION_UNLOCK`/`EVENT_SYSTEM_DESKTOPSWITCH` hook/modifier recovery), STA COM pump, 5s reaper, UIPI-safe foreign-PID `GetWindowTextW`.<br>• `PerMonitorV2` + guarded `DWMWA_EXTENDED_FRAME_BOUNDS` + per-window `SetWindowPos` (`SWP_NOSENDCHANGING` off) + encapsulated cross-DPI Pass 1→2 + DPI-scaled auto-hide taskbar guard.<br>• Build-gated `IApplicationView::SetCloak` + `ITaskbarList2` + **`TaskbarCreated` full re-sync + `ComInit::with_retry` (incl. `IVirtualDesktopManager`)** + Virtual Desktop coexistence.<br>• Dedicated `WH_KEYBOARD_LL` thread + normalized Set-1 scan-code 16 KiB `ArcSwap` table + `GetAsyncKeyState` clear-only self-healing + full `AltGr` guard (`VK_LCONTROL`+`VK_RMENU`) + dedicated `THREAD_PRIORITY_HIGHEST` `0xE8` injector + `suppressed_keys` + repeat policy.<br>• Split GUI daemon (`aerospaced.exe`) + console CLI (`aerospace.exe`) over two-stage Named Pipes (`S:(ML;;NW;;;ME)`, non-`async` `ImpersonateNamedPipeClient(OpenAsSelf=TRUE)` post-4-byte-read); pre-mutex `--watchdog`/`--recover-only` dispatch + `ShellExecuteExW` (`SEE_MASK_NOASYNC \| SEE_MASK_FLAG_NO_UI`) + atomic WAL; `pwsh`→`powershell.exe` `[exec]` auto-resolution; graceful UIPI skip. | L2 `win32-dumps/` + L5 hosted `windows-latest` Named Pipe SDDL/Low-IL/SQOS/High-IL/first-instance/UNC/mutex smoke tests green; daily-drivable on Windows 10/11; `TerminateProcess` watchdog & `explorer.exe` restart preserve 100% of windows. |
| **`v0.7.0`** | **Windows Beta (Feature Parity & Signed Packaging)** | • Full Windows parity: mouse drag-to-swap & drag-to-resize, `focus-follows-mouse`, `move-mouse`, `volume` (Win32 CoreAudio `IMMDeviceEnumerator` / `IAudioEndpointVolume`), `tray-icon` (`ThreadBound`), `on-window-detected` Win32 `FormatVar`s.<br>• Authenticode-signed (Azure Artifact Signing / SignPath / eSigner — verified before `v0.6.0`) dual release artifacts: WiX v5 MSI (`--features ui_access` in `%ProgramFiles%`, **`PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`** Explorer-token `0x2000` child de-escalation, verified logon task / autostart yielding `TokenUIAccess == 1`, WiX pre-`InstallValidate` clean stop, WinGet) + non-`ui_access` portable ZIP (Scoop). | Interactive multi-DPI VM (`IddSampleDriver`) E2E + Secure-Boot signed-MSI Release VM verifying `TokenUIAccess == 1`, child `0x2000` de-escalation + custom env vars, logon autostart, elevated-window watchdog uncloak, and clean upgrade/uninstall. |
| **`v0.8.0`** | **Cross-Platform Hardening, Security Audit & RC** | • End-to-end security audit of IPC mutual auth, `AEROSPACE_SOCKET` validation, `uiAccess` de-escalation, D-Bus PID bridge verification, `--read-only` allowlist, and WAL crash recovery across all 3 OSes.<br>• 24-hour multi-OS soak tests + extended `cargo-fuzz` campaign + performance profiling locking per-OS latency, idle-CPU (`< 0.1%`), and private memory budgets.<br>• Release Candidate dogfooding across macOS, Linux (X11/GNOME/KDE), and Windows 10/11. | All 5 verification layers green on all 3 OSes; zero fuzz crashes, zero handle/memory leaks in 24h soak, zero P0/P1 bugs. |
| **`v1.0.0`** | **General Availability (Stable Cross-Platform Release)** | • Frozen compatibility guarantees for `config-version = 2` (+ 5-profile `[os.*]`), CLI flags/exit codes, and `v1`/`v2` IPC + `subscribe` JSONL schemas.<br>• Official release channels on all 3 OSes: notarized macOS `.dmg` + Homebrew Cask; Linux `.deb`/`.rpm`/AUR/Nix Flake + EGO/KDE Store bridge bundles; signed Windows MSI (WinGet) + portable ZIP (Scoop).<br>• Complete migration guide from upstream AeroSpace, cross-OS dotfile cookbook, and `debug-windows` bug-report guide. | Release candidate passes 100% automated CI gates + physical-hardware multi-monitor manual sign-off checklist across macOS, Linux (X11/GNOME/KDE), and Windows 10/11. |

*(Post-`v1.0.0` roadmap candidate: `aero-backend-linux-smithay` standalone Wayland compositor plugging cleanly into the existing `PlatformBackend` trait without changing `aero-core`.)*

---

## 9. Further Reading

- **[TDD.md](./TDD.md)** — Implementation-ready Technical Design Document covering crate boundaries, `WorldState` data structures & invariants `I1`–`I10`, 3-subpass normalization & proportional layout algorithms, full `~/.aerospace.toml` schema & 45-command spec, 2-lane Brain actor + `PlanCoordinator` + dual echo-suppression FSMs, per-OS backend internals, threat model, 2-phase WAL crash recovery, CI/signing architecture, and performance budgets.
