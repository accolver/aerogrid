# L5 Real-OS macOS E2E Verification Harness

This test verifies adoption, tiling, parking and watchdog recovery with real
AppKit windows. The hosted `Desktop validation` job runs the signed fixture
and checks the Rust backend's WindowServer layer snapshot before and after
one window is withdrawn, keeping the other as a control. The full watchdog
scenario needs an Accessibility-authorized Aqua session.

## Prerequisites

1. **Dedicated disposable macOS 13+ Aqua login**, preferably a Tart VM, with
   one display, no other window manager, and no unrelated application windows.
   Start the test over SSH as the logged-in GUI user to keep Terminal out of
   the layout. The daemon manages all eligible windows even with isolated IPC.
   Install Python 3, Rust and Xcode Command Line Tools.
2. **Accessibility Permission (TCC):**
   - Stage the bundle once (`cargo xtask bundle-macos`), then grant Accessibility trust to `AeroSpaceRS.app` in **System Settings → Privacy & Security → Accessibility**.
3. Leave that bundle in place until the test finishes. Re-signing it can
   invalidate the Accessibility grant. Set `AEROSPACE_E2E_APP_DIR` to the
   containing directory if using an already signed build.

## Running

```bash
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh
```

The test launches the signed bundle through macOS LaunchServices. Running
the inner executable directly from SSH can fail Accessibility checks even
after the user authorizes the app. The launcher tracks the exact invocation,
checks the server PID on the private socket before the crash, and reads the
actual exit status from Darwin kqueue. On failure, inspect `daemon.log`
and `test.log` in the retained directory. Keep the test account in the
foreground throughout the run.

## What It Verifies

1. Verify the existing daemon bundle and helpers, then build a separate
   `AeroGridFixture.app` in a private directory under `~/.local/state`.
2. Compare both AppKit window numbers with CLI results for the fixture PID.
   Verify the actual frames against the screen work area and configured gaps.
3. Subscribe to workspace changes, switch to workspace 2 and require both
   windows to reach their own journaled corner positions before `SIGKILL`.
4. Observe the same windows returning to their saved frames and the watchdog
   clearing the journal. On failure the printed directory retains the reports,
   log and any surviving WAL for diagnosis.

## Release Packaging (Universal + Notarization + DMG + Homebrew Cask)

On a macOS release host with Developer ID certificate and `xcrun notarytool store-credentials` keychain profile configured:

```bash
cargo build --locked --release --target aarch64-apple-darwin --bin aerospaced --bin aerospaced-watchdog --bin aerospace
cargo build --locked --release --target x86_64-apple-darwin  --bin aerospaced --bin aerospaced-watchdog --bin aerospace

cargo xtask bundle-macos \
  --release \
  --version 0.3.0 \
  --universal target/aarch64-apple-darwin/release target/x86_64-apple-darwin/release \
  --identity "Developer ID Application: <Org> (<TeamID>)" \
  --notarize "<keychain-profile>" \
  --dmg \
  --cask-out packaging/homebrew/aerogrid.rb
```
