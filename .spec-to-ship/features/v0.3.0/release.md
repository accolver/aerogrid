# AeroGrid v0.3.0 prerelease preparation

**Hold publication.** The candidate is pushed main at
[223867b](https://github.com/accolver/aerogrid/commit/223867bfb398cf02952096ae866126ffd11d9ee3).
Full review applies because names, desktop integration and installation
changed since v0.2.0. No tag or publication approval is recorded for this
version. The earlier signing and CI exceptions applied only to v0.2.0.

See the [release notes](../../../RELEASE_NOTES.md), [migration guide](../../../INSTALL.md),
[dependency evidence](deps.md) and [failure investigation](debug-report.md).

## Evidence for the pushed revision

| Check | Result |
| --- | --- |
| [CI](https://github.com/accolver/aerogrid/actions/runs/51414061605) | Windows and MSRV passed. Ubuntu passed default features but hit a 50 ms WAL timeout with all features. [#330](https://github.com/accolver/aerogrid/issues/330) remains open despite 22 passing KWin checks and 20 focused repeats locally. Hosted macOS queued. |
| [Desktop](https://github.com/accolver/aerogrid/actions/runs/51414061630) | GNOME, GNOME 48 and KDE passed. Optional refresh skipped. AppKit queued. [KWin 6.6](https://github.com/accolver/aerogrid/actions/runs/51414061620) and [GNOME 51](https://github.com/accolver/aerogrid/actions/runs/51414061653) passed. |
| [Security](https://github.com/accolver/aerogrid/actions/runs/51414061645) | All seven jobs passed. Local Mac `cargo xtask check` and `cargo xtask security` passed with the external tool coverage detailed in deps.md. |
| [Oracle](https://github.com/accolver/aerogrid/actions/runs/51414061766) | Queued. `cargo xtask diff-oracle --rust-only` passed 14 scenarios, four allowlist entries and the patch hash. Full local run against a35cf19 blocked by missing SwiftUIMacros in Command Line Tools. |
| Mac package | Universal development DMG passed hdiutil verification and read-only mount. Checked Applications link, strict ad-hoc signatures, both slices and linked libraries for all three binaries. Native and Rosetta CLIs reported 0.3.0. No Developer ID identity or notarization. |
| Mac regressions | Rosetta passed six backend and four daemon tests covering launch and Secure Input. Six unplug harness tests passed. Both Cocoa fixtures compiled. No live session or physical unplug test. |
| [Linux packages](https://github.com/accolver/aerogrid/actions/runs/51414214631) | Debian, Fedora and Arch amd64 passed builds, checksums, offline fresh install, versions, files, two installs of each bridge, removal, replacement of v0.2.0 and rollback. Checked legacy file removal and config retention on upgrade. Verified the previous installers against their signed manifest. |
| GNOME 51 | Extracted Debian binaries passed all 19 headless lifecycle checks, including restoration of both original frames after SIGKILL. |
| Archive | Three Python release tests and an offline rehearsal with a local Git archive and temporary pinned recipe passed. Tag provenance remains open in [#201](https://github.com/accolver/aerogrid/issues/201). |

## Local follow-up

The test-only clock correction (0b9695f) for [#331](https://github.com/accolver/aerogrid/issues/331)
and a Clippy assertion cleanup (25f9e92) are outside the staged build.
No shipped code changed. On Linux the all-feature workspace passed 702 tests
with one existing compositor helper ignored (#191). After the assertion
cleanup, strict Linux Clippy on l4_adversarial and all 231 tests in that
target passed again. Independent review found no blockers.
Local `cargo xtask check`, `cargo xtask security` and
`cargo machete crates xtask fuzz` passed. Keep generated installers outside
Git under `target/aerogrid-v0.3.0-223867b/staging/`. All four files passed
`shasum -a 256 -c SHA256SUMS`. This local manifest is unsigned.

## Before publishing

1. Require passing Ubuntu, macOS, AppKit and Swift oracle jobs for the
   selected revision. Verify checkout and runner availability under
   [#324](https://github.com/accolver/aerogrid/issues/324) and
   [#328](https://github.com/accolver/aerogrid/issues/328).
2. Complete [Mac distribution and upgrades](https://github.com/accolver/aerogrid/issues/25),
   [native recovery](https://github.com/accolver/aerogrid/issues/26),
   [Linux desktop rollback](https://github.com/accolver/aerogrid/issues/34)
   and [independent release review](https://github.com/accolver/aerogrid/issues/37).
   Resolve or explicitly defer physical interaction (#310, #325–327),
   mixed displays (#28) and endurance (#24, #33) with the maintainer.
3. Obtain approval for the exact commit and distribution method. Create
   the signed tag, rebuild from verified tagged source, verify installer
   provenance, sign the checksum manifest and update the tagged guide
   link. Test clean downloads before announcing the prerelease.

## Rollback and monitoring

The maintainer should verify one active manager, workspace switching,
service-mode exit, editor saves and window restoration after installation.
If settings disappear or windows remain hidden, stop rollout. Complete
recovery with the current manager before quitting it. Disable its service
and bridge, then restore the previous package, bridge and saved config.
Verify visible windows and working shortcuts before resuming.
