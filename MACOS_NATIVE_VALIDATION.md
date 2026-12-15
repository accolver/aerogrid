# macOS native validation · 2026-12-14

**Do not adopt as a daily driver yet.** The arm64 build and ad hoc signing worked in an offline copy. The Cocoa fixture aborted before the harness confirmed two visible windows. Neither normal window management nor crash recovery has been demonstrated in this run. Two independent reviewers identified potential loss of recovery information.

## Scope and environment

- GitHub main and local source both resolved to `563f1e40be5a8597300b2df4d2a5b5b8f1eb7b5e`. Validation branch `validation/macos-native` in a separate local clone. Publication blocked by GitHub DNS failure and connector write approval policy. No PR URL.
- Apple M4 Pro, arm64, macOS 27.2.1 (26B131). `system_profiler SPDisplaysDataType` identified the GPU only. `NSScreen.screens` returned an empty array. Physical displays and scaling remain unknown.
- Rust 1.100.1, Cargo 1.100.1, Apple Swift 6.4.2. Xcode Command Line Tools 27.2.0.0.1792721180. Full Xcode unavailable. Tart and Swiftly absent from PATH.
- No verified disposable Aqua session. No live manager launched in the everyday login, no grant requested, no config or system settings changed. No live recovery journal or frames were captured.

## Results

The original locked build could not reach crates.io. The cache lacked 26 locked archives including futures-lite 2.7.0. In a second scratch clone only, `cargo update --offline` resolved available packages. Only Cargo.lock changed there. A comparison of normal and build dependencies from cargo tree for the four macOS packages found no selected name/version pair absent from the original lockfile. This does not certify the original locked workspace. All Cargo results below marked offline use the scratch resolution.

| Check | Result | Evidence |
|---|---|---|
| Original Cargo gates and probe build | BLOCKED | Registry DNS failure. Offline resolution also failed with the original lock. |
| Offline native debug build and bundle | PASS | arm64 daemon, CLI and watchdog. Valid plist. Build log signed watchdog, CLI and then enclosing app. Strict verification passed individually and on the app. |
| Direct linkage | PASS | No direct HIToolbox or ScreenCaptureKit. Watchdog linked only libSystem and libiconv. Daemon imports RegisterEventHotKey. |
| Screen Recording and Input Monitoring prompts | NOT TESTED | No matching request symbols found in import audit. Runtime consent behavior remains unknown. |
| Offline xtask check | FAIL | Format, both Clippy passes, dependency checks and built-in SAST passed. Both cli_ipc_e2e tests failed at bind even with a short temporary directory. Independent Python AF_UNIX bind returned EPERM. |
| Offline all-feature workspace tests | FAIL | 252 passed, 15 failed across five targets. In addition to the CLI and L4 rows, six UDS integration failures, one watcher failure and two daemon smoke failures (recovery status write denied and readiness timeout). Doc test command passed with zero cases. |
| Offline xtask security | PASS | Built-in checks, Semgrep (24 rules, 103 files, zero findings) and Gitleaks passed. cargo-deny, cargo-audit and zizmor unavailable and skipped. |
| cargo machete | BLOCKED | Subcommand absent. |
| Offline backend and watchdog tests | PASS | 35 backend, one watchdog unit and one watchdog smoke test. No live Cocoa restoration in these tests. |
| Offline daemon L4 | FAIL | 35 passed, three socket bind failures and one config watcher startup failure. Watcher cause unresolved. Disk-full hide refusal and hung-app timeout cases passed. |
| Rust oracle, offline | PASS | 13 scenarios, three allowlist entries and upstream patch SHA-256 verified. |
| Swift differential comparison | BLOCKED | Pinned upstream a35cf1960637f0416ecd5375b28ba726a432bc2f available. Driver rejected CLT-only environment missing SwiftUIMacros. CI pins Swift 6.4.3. No parity claim. |
| Hosted WindowServer | FAIL | Signed fixture built. hosted.py saw exit -6 (SIGABRT) waiting for two visible windows. Fixture requires one screen. No evidence of ID discovery, withdrawal or control retention. Abort cause unconfirmed. |
| Accessibility and watchdog | BLOCKED | No isolated single-display session. No PID/ID matching, 8px frame check, events, parking, journal matching, watchdog presence, SIGKILL, restoration or cleanup observed. |
| Extended desktop matrix | NOT TESTED | Baseline unmet. Creation and destruction, layouts, focus, motion, floating, resize, fullscreen, minimize, dialogs, rapid churn, shortcuts, repeats, modes, TOML compatibility, empty bindings, reload and keyboard maps remain open. |
| Displays and lifecycle | NOT TESTED | Workspace moves and persistence, mixed DPI, hotplug, work areas, hangs, lock, sleep, TCC denial, replacement, shutdown and rapid-switch crashes remain open. |

**Crash recovery rate is undefined.** Zero of ten planned trials ran. No evidence about stranded or overwritten windows, leaks or orphaned helpers.

No live performance measurements. TDD §12.2 targets idle CPU below 0.1%, macOS physical footprint below 40 MB, CLI round trip below 5 ms p95 and hotkey dispatch below 16 ms p95. Layout convergence, workspace latency and recovery duration are also unmeasured.

## Independent adversarial review

These are static risk assessments against the commit above. No native reproduction, runtime fix or regression test is claimed. No application code or specification changed.

1. **Critical — unhide can outrun recovery tracking.** In aero-daemon/src/coordinator.rs lines 449–451 and 494–500, dispatch precedes pruning by requested unhide handle. The macOS engine queues work asynchronously (engine.rs lines 1728–1735). A stalled worker could leave a parked window without a journal entry. Test a kill during return to the visible workspace, with a second already-visible window protected against overwrite.
2. **Critical — unchanged parked frame can count as restored.** Both reviewers flagged macOS eui.rs lines 284–299 and native/ax.rs lines 937–943. Applied and Clamped can carry a readback still at the corner. Recovery counts either as success. Verify a refused position write retains the WAL and prevents cleanup.
3. **High — incomplete recovery evidence.** Missing process identity and incomplete AX window enumeration can be mistaken for stale or closed windows (native/ax.rs lines 239–264, 861–868 and 914–916). Inspect partial startup recovery followed by journal replacement (daemon main.rs lines 2027–2040 and 2120–2144). Exercise boot lookup failure, corrupt WAL and TCC loss separately.
4. **High — stale discovery and focus.** A worker can finish a slow batch after process teardown, or return a focus result after frontmost PID changes (native/worker.rs lines 1102–1127, 1357–1430 and 1475–1490). Test handle reuse and cross-app focus during a hung AX read.
5. **Medium — delayed operations.** Review AXRaise failure masked by AXMain success (native/ax.rs lines 511–522), sequential attribute queries and watchdog timeout while the launched recovery process remains alive. AX thread affinity, notification loops, geometry echoes, classification and registration conflicts still need native stress evidence.

The current desktop harness kills after stable parking and compares against pre-hide tiled frames. It does not cover in-flight unhide or an already-visible stale journal entry. Run those separately after the baseline. Stage once in the disposable account, authorize that exact app and preserve its signature through all trials.

## Commands and evidence

The principal commands were run from each clone root as applicable. The scratch retry used a writable temporary Cargo home containing the local registry cache, offline mode and temporary Swift module caches. Semgrep initially failed to load trust anchors and then could not write its log. The retry used the system CA file and a disposable home with version checks and metrics off. No scratch dependency changes are included in the validation branch.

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
HOME="$WORK/semgrep" SSL_CERT_FILE=/etc/ssl/cert.pem SEMGREP_ENABLE_VERSION_CHECK=0 SEMGREP_SEND_METRICS=off SEMGREP_VERSION_CHECK_TIMEOUT=1 cargo xtask security
cargo machete
cargo xtask bundle-macos
cargo xtask diff-oracle --rust-only
cargo xtask diff-oracle --upstream-dir /private/tmp/aerogrid-v030-verify/upstream-a35cf19
bash tests/e2e/macos/build_fixture.sh "$WORK"
cargo build --locked -p aero-backend-macos --example observe_fixture
python3 -B tests/e2e/macos/hosted.py "$WORK/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" target/debug/examples/observe_fixture
cargo tree --locked -p aero-backend-macos -p aero-daemon -p aero-watchdog -p aero-cli -e normal,build --prefix none --format '{p}'
cargo test --locked -p aero-backend-macos -p aero-watchdog --all-features
cargo test --locked -p aero-daemon --test l4_adversarial --all-features
cargo test --workspace --doc --all-features
cargo test --workspace --all-targets --all-features --no-fail-fast
```

Bundle checks used `plutil -lint`, `file`, `codesign --verify --strict --verbose=2`, `otool -L` and `nm -u`. Local logs include hosted.log, audit.log, native-tests.log, l4.log, check2.log, security4.log and full.log. Raw host paths are omitted.
