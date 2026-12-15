# macOS native validation · 2026-12-14

**Do not adopt as a daily driver yet.** The locked arm64 build, 267 tests per configuration and native WindowServer smoke passed. The daemon rejected the initial Accessibility check before adoption. Crash recovery remains unverified. Two independent reviewers identified potential loss of recovery information.

## Scope and environment

- GitHub main and local source both resolved to `563f1e40be5a8597300b2df4d2a5b5b8f1eb7b5e`. Validation branch `validation/macos-native` in a separate local clone. [Draft PR #3](https://github.com/accolver/aerogrid/pull/3). Initial report commit `9ae149adcdc4086c3c89011efe88a927ff7b054f` adds documentation only. Its source and lockfile match the tested main commit.
- Apple M4 Pro, arm64, macOS 27.2.1 (26B131). The isolated Aqua session reported one 1800 × 1169 point display at 2×, with AppKit visible frame (0, 90, 1800, 1040). The initial sandbox had exposed zero screens.
- Rust 1.100.1, Cargo 1.100.1, Apple Swift 6.4.2. Xcode Command Line Tools 27.2.0.0.1792721180. Full Xcode unavailable. Tart and Swiftly absent from PATH.
- Verified the local SSH host key, test UID and foreground console. Checked for competing managers and zero visible layer-zero windows. No manager ran in the everyday session. The harness used a temporary config and isolated socket and WAL. No app rebuild or signing after staging.
- Verified the copied daemon, CLI and watchdog SHA-256 hashes against the staged binaries. Daemon hash `bc7b5e445dd478864b867c64fec7d6f026ffc944251efaae8a6e42160fafb9c1`.

## Results

The first sandbox run lacked registry access and failed 15 tests in a separate offline copy. An independent Unix socket bind returned EPERM. The initial fixture aborted before observation. The following results supersede that run using the original unchanged Cargo.lock with normal network and socket access.

| Check | Result | Evidence |
|---|---|---|
| Native debug build, probe and bundle | PASS | arm64 daemon, CLI and watchdog. Valid plist. Signed watchdog, CLI and enclosing app in that order. Individual and outer strict verification passed. |
| Direct linkage | PASS | No direct HIToolbox or ScreenCaptureKit. Watchdog linked only libSystem and libiconv. Daemon imports RegisterEventHotKey. |
| Screen Recording and Input Monitoring prompts | NOT TESTED | No matching request symbols found in import audit. Runtime consent behavior remains unknown. |
| cargo xtask check | PASS | Format, both Clippy passes, dependency checks, built-in SAST, 267 default and 267 all-feature tests, doc test command. The two runs overlap. |
| cargo xtask security | PASS | Built-in checks, Semgrep (24 rules, 103 files, zero findings), Gitleaks and cargo-deny passed. Duplicate version warnings for syn, toml_datetime, toml_edit and winnow. cargo-audit and zizmor unavailable and skipped. |
| cargo machete | PASS | Initially missing. Installed in a temporary prefix alongside cargo-deny. No unused dependencies. |
| Rust oracle | PASS | 13 scenarios, three allowlist entries and upstream patch SHA-256 verified. |
| Swift differential comparison | BLOCKED | Pinned upstream a35cf1960637f0416ecd5375b28ba726a432bc2f available. Driver rejected CLT-only environment missing SwiftUIMacros. Local comparison did not run. |
| Swift differential comparison on macOS CI | PASS | [Exact main commit job](https://github.com/accolver/aerogrid/actions/runs/49471610655/job/152293095126) logged Swift 6.4.3, 13 scenarios matched and three allowlisted divergences verified. This covers the oracle corpus only. |
| Hosted WindowServer | PASS | Two non-minimized AppKit windows reported by the signed fixture. Rust found both IDs on layer zero, then observed withdrawal of the first with the control still visible and unchanged process identity. Layer-zero count returned to zero. |
| Accessibility gate | PASS | Both launches rejected missing trust with exit 2 and no recovery journal. No prompt requested by the harness. |
| Authorized Accessibility and watchdog | BLOCKED | Waiting for trust. No PID/ID matching, 8px frame check, events, parking, journal matching, watchdog presence, SIGKILL, restoration or cleanup observed. |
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

The original run and follow-up used separate build directories. The follow-up installed cargo-machete and cargo-deny under a temporary prefix and added its bin directory to PATH. The hosted test ran over SSH in the isolated account with the signed fixture copied into the staging root. The full test started only after the foreground and isolation checks.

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
cargo install --locked --root "$D/tools" cargo-machete cargo-deny
PATH="$D/tools/bin:$PATH" cargo xtask security
PATH="$D/tools/bin:$PATH" cargo machete
cargo xtask bundle-macos
cargo xtask diff-oracle --rust-only
cargo xtask diff-oracle --upstream-dir /private/tmp/aerogrid-v030-verify/upstream-a35cf19
bash tests/e2e/macos/build_fixture.sh "$WORK"
cargo build --locked -p aero-backend-macos --example observe_fixture
python3 -B tests/e2e/macos/hosted.py "$WORK/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" target/debug/examples/observe_fixture
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh
cargo tree --locked -p aero-backend-macos -p aero-daemon -p aero-watchdog -p aero-cli -e normal,build --prefix none --format '{p}'
cargo test --locked -p aero-backend-macos -p aero-watchdog --all-features
cargo test --locked -p aero-daemon --test l4_adversarial --all-features
cargo test --workspace --doc --all-features
cargo test --workspace --all-targets --all-features --no-fail-fast
```

Bundle checks used `plutil -lint`, `file`, `codesign --verify --strict --verbose=2`, `otool -L` and `nm -u`. Current evidence includes hosted.log, first.log, retry.log, audit.log, xtask check.log, security-local.log and machete-local.log. Host paths are omitted.
