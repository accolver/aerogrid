# L5 Real-OS macOS E2E Verification Harness

This harness (`tests/e2e/macos/run_e2e.sh`) verifies `AeroSpaceRS.app` against real macOS 13+ APIs (`AppKit`, `ApplicationServices` / Accessibility, `Carbon` hotkeys, `CoreAudio`, `IOKit`, `SMAppService`, and `aerospaced-watchdog` crash recovery).

## Prerequisites

1. **macOS 13 (Ventura) or newer** with an interactive GUI desktop session (physical Mac or Tart macOS VM).
2. **Accessibility Permission (TCC):**
   - Stage the bundle once (`cargo xtask bundle-macos`), then grant Accessibility trust to `AeroSpaceRS.app` in **System Settings → Privacy & Security → Accessibility**.
3. **No competing window manager running** (quit upstream `AeroSpace.app` before running so Carbon hotkeys and AX observers do not collide).

## Running

```bash
chmod +x tests/e2e/macos/run_e2e.sh
./tests/e2e/macos/run_e2e.sh
```

## What It Verifies

1. **Bundle Packaging & Binary Audits:** `cargo xtask bundle-macos` staging into the stable TCC-trusted `target/debug/AeroSpaceRS.app` (override with `AEROSPACE_E2E_APP_DIR`), 10-framework `otool -arch all -L` ban audit on `aerospaced-watchdog` and `aerospace` (plus zero `ScreenCaptureKit`/`HIToolbox` on `AeroSpaceRS`), and strictly inside-out `/usr/bin/codesign --verify --strict`.
2. **Real Cocoa Fixtures, Live IPC, `volume --no-gui`, & `subscribe`:** Opens two real TextEdit fixture windows (`AeroGrid-E2E-1`, `AeroGrid-E2E-2`), launches `AeroSpaceRS` with isolated `--config-path`, `--socket`, `--wal-path`, and `--no-ax-prompt`, verifies adoption on workspace `1`, CoreAudio `volume --no-gui mute-toggle` round-trip, live `subscribe` JSONL events, and switching to workspace `2` (confirming isolated WAL creation before crash).
3. **`SIGKILL` Watchdog Recovery:** Kills `AeroSpaceRS` with `kill -9` and polls (bounded convergence, zero blind sleeps) until `aerospaced-watchdog` invokes `/usr/bin/open -g -n <bundle> --args --recover-only`, deletes the isolated `recovery.json`, and restores both TextEdit fixture windows back onscreen with valid non-parked bounds.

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
