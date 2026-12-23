# v0.2.0 candidate checks on Apple Silicon

- Passed `cargo xtask check`, `cargo xtask diff-oracle --rust-only` (14 scenarios),
  `node --test tests/e2e/linux-wayland/*.test.mjs` (99), and
  `python3 -B tests/e2e/linux-package/test_release.py` (3).
- Passed `cargo xtask security` for built-in checks, Semgrep and Gitleaks.
  cargo-deny, cargo-audit and zizmor were skipped. `cargo machete` was
  unavailable. Verify tools in CI or on a provisioned host
  [#314–317](https://github.com/accolver/aerogrid/issues/314).
  Full Swift oracle still requires Xcode [#26](https://github.com/accolver/aerogrid/issues/26).
- Passed `cargo xtask bundle-macos --release --dmg` with a separate output
  directory and generated cask, `hdiutil verify`, read-only mount,
  `codesign --verify --strict`, plist and Applications link inspection,
  cask checksum comparison and bundled CLI version 0.2.0. Ad-hoc arm64 only.
  Universal notarized plan passed dry run only. No Developer ID available.
  [Live tests](../../../MACOS_NATIVE_VALIDATION.md) used the preceding build.
- Workflow YAML parsed and Bash syntax checks passed. Docker was unavailable.
  The headless Wayland script reached missing dbus-run-session. ESLint,
  shexli and qmllint were absent. Require hosted Linux validation before release.
- Independent review found no high or critical issues. Corrected the documented
  universal DMG filename. Use the bundled CLI for recovery because a standalone
  CLI can still look for legacy app paths.
