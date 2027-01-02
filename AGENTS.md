# AGENTS.md — Engineering Rules & Best Practices for AI Coding Assistants

This repository (**AeroGrid**, `github.com/accolver/aerogrid`) is a single-repo, cross-platform Rust tiling window manager mimicking [`nikitabobko/AeroSpace`](https://github.com/nikitabobko/AeroSpace) across **macOS (first) → Linux (X11 & Wayland) → Windows**.

Every AI coding assistant working in this repository **must** read this file first, followed by [README.md](./README.md) and the relevant sections of [TDD.md](./TDD.md), before designing or writing code.

---

## 1. Source of Truth & Architecture Orientation

1. **Read Before Acting:**
   - High-level vision, capability matrix, and `v0.1.0` → `v1.0.0` roadmap: [README.md](./README.md).
   - Canonical technical specification (crate DAG, `WorldState` invariants `I1`–`I10`, algorithms, 26-key config schema, 45-command spec, IPC, per-OS backend internals, WAL recovery): [TDD.md](./TDD.md).
   - **Docs-Code Sync Rule:** If an implementation reveals a genuine flaw in `TDD.md` or requires a new config key, `PlatformBackend` method, or upstream divergence, update `TDD.md` (and `README.md` if roadmap/capabilities change) in the **same PR** — never let code and design silently drift.
2. **Strict Crate Boundary & Purity Laws (`TDD.md §2`):**
   - `aero-core`, `aero-config`, `aero-cli-args`, `aero-classify`, and `aero-platform` MUST carry `#![forbid(unsafe_code)]`, **zero** OS-windowing FFI dependencies, **zero** syscalls, and **zero** wall-clock reads (`std::time::Instant` is forbidden in `aero-core`; inject `SimInstant` / `SimClock`).
   - `aero-cli` depends **only** on `aero-cli-args` and `aero-ipc` (zero OS-windowing or D-Bus crates; cold-start + IPC round-trip must stay `< 5 ms`).
   - Platform backend crates (`aero-backend-*`) MUST NOT own tiling tree state, normalization logic, workspace rules, DPI gap/resize math, or layout geometry.
   - The Brain actor in `aero-daemon` MUST NEVER perform blocking OS RPCs, disk `fsync`, or synchronous IPC socket writes (`< 0.5 ms` p99 per transaction).
3. **Rollout Order & Upstream Parity:**
   - Deliver in strict milestone order: **`v0.1.0` Pure Core → `v0.2.0`/`v0.3.0` macOS → `v0.4.0`/`v0.5.0` Linux → `v0.6.0`/`v0.7.0` Windows → `v0.8.0` Hardening → `v1.0.0` GA**, while keeping workspace pure crates compiling and passing on all 3 OSes on every PR.
   - `nikitabobko/AeroSpace` (`a35cf19`) is our behavioral oracle for `~/.aerospace.toml`, CLI flags, embedded shell grammar, exit codes (`0` = ok/true, `1` = false, `2` = error), and tree semantics. **Never silently diverge from upstream:** any intentional improvement MUST be recorded in `TDD.md §1.3` (L3 Differential Oracle Allowlist) with rationale and tests.

### 1.1 Keep the CLI and MCP server in sync

**Every user-facing change must include CLI and MCP coverage in the same PR.** This includes new features, Settings controls, config keys, platform capabilities, changed defaults, fixes, deprecations and removals. Before implementation, identify how a person or agent will discover, inspect, change and verify the affected behavior. Reuse an existing command or configuration workflow when it already covers the feature.

- **CLI:** Keep `CmdKind::ALL`, parsing, aliases, usage text and format variables in `aero-cli-args` aligned with daemon behavior and `aerogrid --help`. Preserve existing flags, exit codes, JSON fields and types. Document migration steps for any intentional breaking change.
- **Agent CLI and MCP:** Maintain the shared catalog and handlers in `crates/aero-daemon/src/agent/`. Keep `aerogrid agent commands`, `agent tools` and `agent call` consistent with MCP `tools/list` and `tools/call`, including names, descriptions, schemas, defaults, results and errors. Reuse the real CLI parser, authenticated IPC and configuration pipeline. Never add a parallel implementation of desktop behavior.
- **Permissions:** Classify every command explicitly in `agent/tools.rs`. Keep inspection as the default and enforce the same permissions during discovery and invocation. Review indirect effects through hooks, bindings, `eval` and reload. Document and test intentional exclusions (such as streaming, host-only or config-only operations) in `TDD.md §5.3` and [docs/agents.md](./docs/agents.md).
- **Configuration:** Verify new settings can be inspected, validated across all five profiles, previewed, saved and reloaded where applicable. Preserve revision checks, atomic writes, legacy-file protections and secret handling.
- **Documentation:** Update affected help, examples and [docs/agents.md](./docs/agents.md) alongside the code. Update `TDD.md` for contract changes and `README.md` for capability or setup changes. Derive inventories from the shared catalog where possible.

---

## 2. Testing & Automated Verification Policy

### 2.1 Mandatory Fast Inner-Loop (Run After Every Code Change)
After **every** meaningful edit — before moving on to the next task — run the fast automated loop (`cargo xtask check` executes steps 1–4 using the fast offline built-in SAST checks; run `cargo xtask security` explicitly to also invoke `cargo deny --locked check` and installed external scanners):

1. **Formatting:** `cargo fmt --all -- --check`
2. **Strict Linting:** `cargo clippy --workspace --all-targets -- -D warnings` and `--all-features` (enforcing workspace & per-crate `clippy.toml` `disallowed-methods` / `disallowed-types`)
3. **Architecture & SAST Guardrails:** `cargo xtask verify-deps` & `cargo xtask security` (DAG/purity checks, `// SAFETY:` audit, banned OS/FFI/IPC/shell/bridge/workflow patterns, secret scan, `cargo deny --locked check`, plus `opengrep`/`semgrep`, `cargo-audit`, `gitleaks`, `zizmor` when installed)
4. **Unit, Doc & Core Invariant Tests:** `cargo test --workspace --all-targets --all-features` & `cargo test --workspace --doc --all-features` (or `cargo nextest run --workspace --all-features`), including L1 `proptest` and L2 `insta` / `aero-classify` dump suites
5. **Bridge Linting (whenever `bridges/` is touched):** `eslint` + GNOME `shexli`

Never leave formatting drift, compiler/clippy warnings, SAST findings, or failing unit tests behind between steps.

### 2.2 Mandatory Test Coverage Across the 5-Layer Pyramid (`TDD.md §12.1`)
No feature, command, config key, heuristic, protocol field, or bug fix is complete without automated tests matching its layer(s):

- **L1 (`proptest` State-Machine Invariants):** Any change to `aero-core` tree structure, normalization, layout, weights, `PendingTransition`, or workspace/monitor lifecycle MUST be covered by `proptest` transitions asserting **`WorldState::assert_invariants()` (`I1`–`I10`)** and exact zero-overlap pixel partitioning.
- **L2 (Unit, Golden Snapshots & Offline Dump Corpora):**
  - Config keys/diagnostics/overlays → `aero-config` tests across all **5 synthesized profiles** (`macos`, `linux/x11`, `linux/gnome`, `linux/kde`, `windows`) + `insta` snapshots.
  - CLI args, embedded shell, `--format`/`--json`/`--count` → `aero-cli-args` & end-to-end command tests.
  - CLI/MCP changes → extend `crates/aero-daemon/tests/agent.rs` and affected CLI tests. Exercise real discovery and invocation, successful results and resulting state, invalid arguments, and denied calls under insufficient permissions. Verify disabled tools are absent from `tools/list` and cannot be called by name.
  - Run `cargo test -p aero-cli` on each affected platform and `cargo test -p aero-daemon --test agent` on Unix. Build the CLI and matching host, then run `python3 tests/e2e/agent_stdio.py <path-to-aerogrid>` on each affected platform. See [the agent guide](./docs/agents.md) for build and launch details.
  - Window classification rules/quirks → add a sanitized real-app dump fixture to `fixtures/{ax,x11,wayland,win32}-dumps/` tested in `aero-classify`.
  - GNOME/KDE bridge scripts → ESLint + GNOME `shexli`.
- **L3 (Upstream Differential Oracle):** Any change to `aero-core`, `aero-config`, or `aero-cli-args` MUST pass the macOS upstream differential oracle with zero unallowlisted divergences.
- **L4 (Adversarial `MockPlatformBackend` + `SimClock` + Fuzz):** Any change to `aero-daemon` scheduling, `PlanCoordinator`, Geometry/Focus Echo FSMs, WAL recovery, or `aero-ipc` framing/auth MUST include deterministic fault-injection tests using `SimClock` (echo storms, rapid `tx_gen`, clamps, `WindowGone`, hung apps, WAL failure, DoS frames, auth downgrade). Every new parser or wire frame format MUST have a `cargo-fuzz` target.
- **L5 (Real-OS E2E Harnesses):** Any change to `aero-backend-*`, `bridges/*`, IPC transport auth, watchdogs, or packaging MUST be verified against real OS APIs (`Xvfb + RANDR + XTEST` on Linux X11; headless `gnome-shell` / `kwin_wayland` for Wayland; native Cocoa fixtures / Tart VM on macOS; real Win32 / Named Pipe SDDL tests & interactive VM on Windows).

### 2.3 Mechanical Architecture, Security & Performance Automation (Scaffolded in `v0.1.0` / CI)
Turn key rules into automated CI gates rather than relying on manual vigilance alone:

- **Crate Purity & Dependency DAG Gate (`cargo xtask verify-deps` + `cargo-deny`):** Fail CI if pure crates pull in OS-windowing/FFI/runtime deps, if `aero-cli` pulls in GUI/D-Bus crates (checked across `--target all`), or if dependency advisories/licenses/duplicates (`cargo deny --locked check`, `cargo audit`) or unused deps (`cargo machete`) fail.
- **Automated Multi-Engine SAST & Secret Scanning (`cargo xtask security` + `.semgrep/aerospace-security.yml` + `.github/workflows/security.yml`):**
  - **Local & PR Built-in SAST (`cargo xtask security`):** Zero-dependency static checks verifying banned macOS/Linux/Windows APIs (§4), `Command::new` shell-spawn auditing, `extern` callback `catch_unwind` guards, GNOME/KDE bridge safety rules, GitHub Actions least-privilege & expression-injection guards, hardcoded secret patterns, and `.semgrep/aerospace-security.yml` completeness — plus automatically invoking `cargo-deny`, `opengrep`/`semgrep`, `cargo-audit`, `gitleaks`, and `zizmor` whenever present (`--strict-tools` fails if missing).
  - **CI Deep SAST (`.github/workflows/security.yml`):** Runs on every PR, push to `main`, and weekly schedule — **CodeQL v4** (`rust`, `actions`; add `javascript-typescript` when `bridges/` lands in `v0.5.0`), **Opengrep** against `.semgrep/aerospace-security.yml` (SARIF upload), **RustSec `cargo-audit` + `cargo-deny`**, **Gitleaks** full-history secret scanning, and **zizmor** (`pedantic`) GitHub Actions auditing.
  - **SAST Rule-Growth Discipline:** Whenever a security vulnerability, OS FFI trap, or `// SAST-ALLOW(...)` bypass is discovered during red-teaming or bug fixing, encode a new rule (plus negative test) in BOTH `xtask/src/sast.rs` and `.semgrep/aerospace-security.yml` in the same PR. Never silence a SAST finding with `// SAST-ALLOW(<rule>): <reason>` without a concrete, audited justification explaining why the invariant holds.
- **Static API Bans (`clippy.toml`):** Mechanically disallow `std::time::Instant` / `SystemTime` across all 5 pure crates (`#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]`), `std::thread::sleep` / `park_timeout` workspace-wide, and known-broken OS APIs (§4).
- **Binary & Linking Audits (CI on release/PR builds):**
  - Linux: `ldd` / `readelf -d` asserting `aerospaced` has **zero** dynamic links to `libxcb` or `libxkbcommon`.
  - macOS: `otool -L` asserting `AeroSpaceRS` never links `ScreenCaptureKit` or `HIToolbox` directly and `aerospaced-watchdog` never links `AppKit`; verify inside-out `codesign --verify --strict`.
  - Windows: inspect embedded manifest verifying `PerMonitorV2` on all builds, `uiAccess="true"` ONLY on MSI builds, and `uiAccess="false"` on Scoop/portable builds.
- **Regression & Budget Guards:**
  - `criterion` microbenchmarks on `aero-core` layout/reconciliation (`< 0.5 ms` p99), `aero-ipc` round-trip (`< 5 ms` p95), and Windows `ModeKeymap` scan-code lookup (`< 5 µs` p99).
  - Periodic/nightly **`cargo-mutants`** mutation testing on `aero-core` and `aero-config` to expose weak or tautological test assertions.
  - Automated CLI `--help` / generated-doc drift check (mirroring upstream's `check-uncommitted-files.sh`).

### 2.4 Anti-Mock Rule — Exercise Real Functionality, Not Tautologies
- **NEVER mock internal crates** (`aero-core`, `aero-config`, `aero-cli-args`, `aero-classify`, `aero-ipc` framing). Only mock at the **single external boundary: `PlatformBackend` (`MockPlatformBackend`)** and injected `SimClock`.
- **Test full vertical pipelines:** Drive command tests through the real parser and shell (`raw CLI/TOML string → aero-cli-args / aero-config → aero-core command → normalize → layout solver → assert I1–I10 & exact pixel rects`), not by manually calling private helpers while skipping parsing or normalization.
- **Test real IPC bytes & OS transports:** IPC tests MUST open real Unix domain sockets or Windows Named Pipes on loopback, exercise the real handshake, framing, peer-credential checks, timeouts, and `subscribe` JSONL output — never bypass serialization with in-memory struct passing.
- **Forbid vacuous mock assertions:** Do not write tests that merely assert `mock.expect_foo().times(1)` without verifying resulting `WorldState`, rendered geometry, focus, exit codes, and recovery state.
- **Zero `thread::sleep` in L1–L4 tests:** Always advance `SimClock` deterministically. Real-OS L5 E2E tests must use bounded polling with explicit convergence assertions, never blind sleeps.
- **Bug Fix Discipline (Red → Green):** Every bug fix MUST start with a failing regression test (and a real window dump fixture when OS-classification-related) that reproduces the exact failure before applying the fix.
- **Never hide failures:** Never weaken an invariant (`I1`–`I10`), widen geometry tolerances to paper over an off-by-one bug, or mark tests `#[ignore]` without an explicit tracking milestone and justification (e.g., `#[ignore = "requires interactive Windows DWM desktop — runs in L5 nightly VM"]`).

---

## 3. Mandatory Dual Adversarial Review Protocol

AI assistants MUST treat adversarial review as a first-class engineering gate — not an optional polish step.

### 3.1 Pre-Implementation Adversarial Design Review
Required **before writing code** for any:
- New milestone (`v0.1.0` → `v1.0.0`), new crate, or change to `PlatformBackend` / `BackendCapabilities` / IPC wire format;
- Concurrency, reconciler FSM, WAL crash recovery, IPC auth, or OS hook/FFI design change.
*(May be skipped ONLY for pure typo/documentation edits or isolated single-file bug fixes with no architecture or contract impact.)*

**How to run it:** Dispatch independent specialist adversarial reviewer subagent(s) with fresh context explicitly instructed to **break** the proposal across:
1. Upstream AeroSpace parity & edge cases (cross-checked against upstream behavior/docs);
2. Concurrency, reentrancy, causality, and Echo-FSM races;
3. Platform-specific OS API, ABI, permission, DPI, and lifecycle traps;
4. Security threats & crash-recovery failure modes (`SIGKILL` / `TerminateProcess`).

All `CRITICAL` and `HIGH` findings MUST be resolved in `TDD.md` (and verified via a second pass if major mechanisms changed) **before implementation starts**.

### 3.2 Post-Implementation Adversarial Code Review
Required **after implementation & tests pass**, before declaring any feature or PR complete (mandatory for any change touching `> 1` crate, `unsafe`/FFI, concurrency, IPC, config semantics, window classification, or crash recovery). Dispatch an independent adversarial reviewer subagent with fresh context (not the author context) to audit the diff and test suite for:
1. **Test integrity:** Are tests genuinely exercising real end-to-end functionality, error paths, and boundary conditions — or hiding behind mocks, happy paths, or loose assertions?
2. **Invariant & contract compliance:** Do `I1`–`I10`, `< 0.5 ms` Brain purity, `SimInstant` usage, `#[forbid(unsafe_code)]`, and `TDD.md` specs hold?
3. **Hostile inputs & fault modes:** Malformed IPC/TOML/shell inputs, rapid key-repeat, hung apps, vanished/remapped windows mid-apply, WAL write failures, `SIGKILL`/reboot/Explorer-restart/screen-lock races.
4. **`unsafe` & FFI soundness:** Every `unsafe` block audited for thread affinity, lifetime/ownership, null/error handling, and `catch_unwind` at `extern "C"` boundaries.
5. **Footgun & SAST regression check:** Verify none of the banned anti-patterns in §4 were reintroduced, audit any new `// SAST-ALLOW(...)` annotations, and confirm new threat surfaces have matching rules in `xtask/src/sast.rs` and `.semgrep/aerospace-security.yml`.

Fix every valid `CRITICAL`/`HIGH` finding (and document or fix `MEDIUM` findings) and re-run the full verification suite before sign-off.

---

## 4. Architectural Invariants & Hard Bans (Never Reintroduce)

These rules protect against verified OS/systems traps already caught during design red-teaming. **Violating any item below is an automatic PR rejection:**

### Core, Config, IPC & Recovery
- **NEVER** repurpose `key = []` to mean unbind — `key = []` is `Shell.empty` (grab & swallow, e.g., `cmd-h = []`). Use `mode.<m>.unbind` inside `[os.*]` overlays only.
- **NEVER** drop `WorldState::assert_invariants()` (`I1`–`I10`) or mutate `WorldState` outside its sealed atomic mutators.
- **NEVER** block the Brain actor on OS RPCs, disk I/O, or subscriber socket writes, and NEVER block a Per-PID AX worker on `wal_seq` (use the off-Brain Tokio `PlanCoordinator`).
- **NEVER** dispatch Phase 3 window hides (`corner-park` / `UnmapWindow` / `SetCloak`) before the page-cache atomic WAL confirms `wal_seq` (fail-safe: abort hides if WAL fails).
- **NEVER** allow `v1` IPC connections or `--compat-tmp-socket` when `[ipc] require-session-token = true`, and NEVER expose `list-exec-env-vars`, `trigger-binding`, or `run-callback` in `--read-only` mode.
- **NEVER** interpolate window titles, app names, or workspace names into shell strings (pass dynamic context strictly via `AEROSPACE_*` env vars), and ALWAYS set `CLOEXEC` / `bInheritHandle = FALSE` on daemon FDs/handles.
- **NEVER** use `tokio::sync::mpsc` for subscriber queues expecting drop-oldest (`tokio::mpsc` rejects newest — use `Arc<Mutex<RingBuf<ServerEvent, 256>>> + Notify`).

### macOS (`aero-backend-macos`)
- **NEVER** execute ObjC, CoreFoundation, AX, or heap allocations inside a POSIX signal handler (use GCD `DISPATCH_SOURCE_TYPE_SIGNAL`).
- **NEVER** place macOS sockets, lockfiles, or `recovery.json` in `$TMPDIR` / `_CS_DARWIN_USER_TEMP_DIR` (72-hour `/usr/libexec/dirhelper` deletion & env split-brain — use `getpwuid_r` `~/.local/state/aerospace-rs/s.sock` with `_CS_DARWIN_USER_CACHE_DIR` fallback, and `~/Library/Application Support/io.aerospace-rs/recovery.json`).
- **NEVER** make `AXUIElement*` calls from an orphaned helper binary after parent `SIGKILL` (loses TCC attribution — keep `aerospaced-watchdog` zero-AX/zero-AppKit and invoke `/usr/bin/open -g -n <canonical_bundle> --args --recover-only`).
- **NEVER** read `kCGWindowName`/`kCGWindowOwnerName` from `CGWindowListCopyWindowInfo` or link `ScreenCaptureKit` (triggers macOS Sequoia Screen Recording nags).
- **NEVER** link `HIToolbox` directly (link `Carbon`), call `NSEvent::pressedMouseButtons()` off-main (use `CGEventSourceButtonState`), set `AXManualAccessibility = true`, use `NSScreen.main`, or sign `.app` bundles with `codesign --deep` (sign strictly inside-out).

### Linux (`aero-backend-linux-x11` & `aero-backend-linux-wayland`)
- **NEVER** link `libxcb` or `libxkbcommon` (even via `dlopen`) in `aero-backend-linux-x11` — use pure-Rust `x11rb::rust_connection::RustConnection` + `xkb::get_map` + `xkeysym` so pure-Wayland distros never fail in `ld.so`.
- **NEVER** apply `[key-mapping] preset` to Linux XKB logical keysyms by default (double-remaps Dvorak/Colemak users); resolve from `CompiledKeymap.logical_key` unless `[os.linux.key-mapping] use-physical-preset = true`.
- **NEVER** add `"session-modes": ["user", "unlock-dialog"]` to `bridges/gnome-shell/metadata.json` (rejected by EGO review), monkey-patch `Main.wm._minimizeWindow` (use `Main.wm.skipNextEffect(actor)`), call `global.context.get_backend()` on GNOME 51 (use `global.stage.context.get_backend()`), or make `disable()` `async`.
- **NEVER** send `< 4`-int `QKeySequence` arrays or flag `0x4` without `SetPresent (0x2)` to KDE `org.kde.KGlobalAccel.setShortcutKeys` (always send `0x6` + `[qt_key, 0, 0, 0]` to avoid `kwin_wayland` `SIGABRT` KDE Bug #524700!).
- **NEVER** leave KWin `PollCommands` blocking past 15s (hits KWin `DBusCall`'s hardcoded 25s timeout) or authenticate Wayland bridges via `/proc/<pid>/exe` basename (breaks NixOS wrappers — match D-Bus `GetConnectionUnixProcessID`).

### Windows (`aero-backend-windows`)
- **NEVER** spawn `exec-and-forget` children via `CreateProcessWithTokenW` / `CreateProcessAsUserW` under `uiAccess="true"` (fails `ERROR_PRIVILEGE_NOT_HELD (1314)` — use `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` on `explorer.exe`).
- **NEVER** call `ImpersonateNamedPipeClient` before reading the 4-byte client handshake (`1368`), with `OpenAsSelf = FALSE` (`1346`), or across a Tokio `.await` (wrap in a non-`async` `!Send` `RevertGuard` aborting if `RevertToSelf` fails).
- **NEVER** pass `first_pipe_instance(true)` on Named Pipe instances #1..N, or accept `AEROSPACE_SOCKET` not strictly starting with `\\.\pipe\` (SMB/Net-NTLMv2 leak).
- **NEVER** call `SendInput` synchronously inside `LowLevelKeyboardProc` (reentrancy + `LowLevelHooksTimeout` eviction — use dedicated `0xE8` injector thread), index `ModeKeymap` by layout-translated `vkCode` (use normalized Set-1 scan codes), or let `AltGr` (`VK_LCONTROL` `0x21D` + `VK_RMENU`) fire `alt-*` bindings.
- **NEVER** use `BeginDeferWindowPos` for cross-process tiling, enable `SWP_NOSENDCHANGING` by default, use `HWND_MESSAGE` for broadcast events, use `CreateProcessW` to self-re-exec a `uiAccess="true"` `--watchdog` (`740` — use `ShellExecuteExW`), or ship `uiAccess="true"` inside Scoop/portable ZIPs.

---

## 5. `unsafe`, FFI & Performance Engineering Standards

1. **`unsafe` Containment:**
   - Pure crates (`aero-core`, `aero-config`, `aero-cli-args`, `aero-classify`, `aero-platform`): `#![forbid(unsafe_code)]`.
   - Backend & IPC crates: minimize `unsafe` into thin, audited FFI wrapper modules. Every `unsafe` block MUST have a `// SAFETY:` comment documenting: (a) thread affinity (`MainThreadMarker`, STA COM, Per-PID AX worker), (b) handle/pointer validity & ownership, (c) non-reentrancy, and (d) error handling.
   - Every `extern "C"` / Win32 / Carbon / AXObserver callback MUST catch panics (`std::panic::catch_unwind`) so Rust never unwinds across FFI (UB).
2. **Bounded Queues & Crash-Safe Teardown:**
   - Never introduce unbounded channels between OS event hooks and the Brain or between Brain and slow OS workers (use coalescing mailboxes or bounded ring buffers).
   - Never rely on wall-clock sleeps to mask races; every async handoff needs explicit generation/epoch tokens and bounded deadlines.
3. **Respect Calibrated Budgets (`TDD.md §12.2`):**
   - CLI round-trip `< 5 ms` p95 · Brain transaction `< 0.5 ms` p99 · WAL write `< 0.2 ms` p99 · Hotkey → dispatch `< 16 ms` p95 · Windows `WH_KEYBOARD_LL` `< 5 µs` p99 · Idle CPU `< 0.1%` · Private memory: Linux `< 15 MB`, macOS `< 40 MB`, Windows `< 45 MB`.

---

## 6. Workflow & Definition of Done (Every Task / PR)

**Track unfinished work in GitHub.** Before handoff or merge, search open issues in `accolver/aerogrid` and create or update one independent issue for each unresolved defect, skipped or blocked check, deferred task, and actionable finding outside the current scope or `TDD.md`. Include the affected platform, tested revision, evidence or reason for deferral, reproduction steps where applicable, and measurable completion criteria. Link issues from the PR and relevant checklist; local notes and TODO comments alone are insufficient. Keep items open until verified and record the evidence before closing. Tracking does not waive required gates or authorize an undocumented divergence. If GitHub is unavailable, record the pending issues in the handoff and report the blocker.

Work in **small, vertical, milestone-scoped slices**. Before declaring any implementation task complete, verify every applicable gate:

1. **Design Gate:** Changes align with [TDD.md](./TDD.md) (or `TDD.md`/`README.md` updated and pre-implementation adversarial review completed for design changes).
2. **Code Quality, SAST & Supply-Chain Hygiene:**
   - `cargo xtask check` (runs `fmt --check`, `clippy -D warnings` default + `--all-features`, `verify-deps`, built-in SAST, workspace tests, and doc tests)
   - `cargo xtask security` (runs built-in SAST, `cargo deny --locked check`, plus installed external SAST tools: `opengrep`/`semgrep`, `cargo-audit`, `gitleaks`, `zizmor`)
   - `cargo machete` (zero unused dependencies)
   - Zero unapproved `unsafe` blocks or `// SAST-ALLOW(...)` bypasses; every `unsafe` has a `// SAFETY:` comment.
3. **Real-Path Verification:**
   - CLI and MCP coverage (§1.1) verified. In the PR or handoff, identify the commands/tools or config workflow covering the change, test results, and any intentional exclusions. If neither interface is affected, state why.
   - L1 `proptest` invariants (`I1`–`I10`) pass.
   - L2 unit, doc, `insta` snapshots, 5-profile config tests, and `aero-classify` dump fixtures pass (`eslint` + `shexli` if `bridges/` touched).
   - L3 upstream differential oracle passes (if `aero-core`/`aero-config`/`aero-cli-args` touched).
   - L4 `MockPlatformBackend` + `SimClock` adversarial tests + fuzz smoke pass (if daemon/IPC/parsers touched).
   - L5 real-OS E2E + binary dynamic-link/manifest audits pass for every touched OS backend (or exact manual/VM runbook executed and documented if hardware-gated).
4. **Crash-Recovery Gate (if touching hiding/parking/cloaking/signals/watchdogs):** Verified `SIGKILL`/`TerminateProcess` test leaves zero stranded windows and zero clobbered visible windows.
5. **Post-Implementation Adversarial Review:** Independent red-team review run on the diff + tests, with all `CRITICAL` and `HIGH` findings resolved and tests re-run green.
6. **Git Hygiene & Honest Reporting:** Review `git status` and `git diff` to ensure clean, atomic commits free of stray artifacts or secrets; report exact commands executed and their real pass/fail outcomes — never claim a check or OS target was verified if it was not actually executed.
