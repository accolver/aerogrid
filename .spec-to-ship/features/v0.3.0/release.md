# AeroGrid v0.3.0 release preparation

**Hold publication.** Full review applies because the candidate changes
installation, command names and desktop integration since v0.2.0.
The local application and package revision is `e881f6e`. This report is a
separate documentation change. No tag, deployment or waiver is approved.
The v0.2.0 signing exception was specific to that release.

See the [draft notes](../../../RELEASE_NOTES.md), [migration and rollback
guide](../../../INSTALL.md) and [dependency review](deps.md).

## Local evidence

| Check | Result |
| --- | --- |
| `cargo xtask check` | Passed on e881f6e with a clean target directory. Reused binaries initially referred to an old worktree's fixture path. |
| `cargo xtask security` | Built-in checks, Semgrep and Gitleaks passed. Three tools skipped locally as detailed in the dependency review. |
| Linux compiler checks | Strict all-target, all-feature Clippy for the daemon and Wayland backend passed targeting aarch64-unknown-linux-gnu. |
| Bridge checks | 163 Node tests, ESLint, shexli and cargo-machete passed in disposable Linux. |
| Linux native suites | 49 Xvfb tests, 40 Wayland unit tests, 19 D-Bus integration tests, two additional Wayland backend checks and four editor tests passed with all features. |
| Debian package on GNOME Shell 51 | All 19 headless GTK lifecycle checks passed with the extracted release binaries. Both windows returned to their original frames after SIGKILL. |
| Parser smoke | All four existing libFuzzer binaries ran 1,000 iterations each in a scratch checkout. No coverage instrumentation or sanitizer claim. |
| Desktop interaction | Xvfb selected the editor row using Zenity and confirmed GNOME Terminal waited for a child. Fixed a markup warning in the settings prompt. |
| Review | Independent review found a missing-icon case. A failing regression test now passes with the metadata check. No high or critical findings. |
| Mac package | Universal development DMG passed hdiutil verification, read-only mount, Applications link, strict signature and lipo checks for three binaries. Both native and Rosetta CLIs reported 0.3.0. Link audit found no direct ScreenCaptureKit or HIToolbox and no AppKit in the watchdog. |
| Linux packages | Debian sid, Fedora 44 and Arch x86-64 passed offline build, dynamic link and file checks, installation, both version checks, two GNOME and KDE bridge installs with file comparison, and removal in disposable containers. All four candidate SHA-256 files verified locally. |
| Linux preflight | Three release tests passed. The offline verifier accepted the local Git archive and a temporary checksum-pinned recipe. GitHub tag provenance remains outstanding in [#201](https://github.com/accolver/aerogrid/issues/201). |

## Hosted baseline

At 3e64c89, GitHub completed the GNOME 51, KWin 6.6 and security workflows.
The [CI](https://github.com/accolver/aerogrid/actions/runs/51397295014),
[desktop](https://github.com/accolver/aerogrid/actions/runs/51397294961) and
[oracle](https://github.com/accolver/aerogrid/actions/runs/51397295264)
workflows failed because no hosted Mac runner accepted those jobs.
See [#324](https://github.com/accolver/aerogrid/issues/324) and the separate
[checkout action warning](https://github.com/accolver/aerogrid/issues/328).

## Follow-up on the local branch

The preview packages above predate these fixes. Rebuild from an approved
commit before testing distribution.

- 67e62ce replaced child-side fork hooks with Darwin spawn attributes. The
  atfork regression failed on the original launcher and passed after the
  change. The four exec tests passed in 25 default and 25 all-feature runs
  during a release build. No new daemon crash reports appeared.
- c6d3bb2 passed three Secure Input tests for stale ownership, PID reuse
  and unreaped children. Verify the physical HUD and menu in a disposable
  session under [#320](https://github.com/accolver/aerogrid/issues/320).
- 9616aca passed `cargo xtask check`, local security checks, an Apple Silicon
  release build, actionlint and offline workflow review. Pedantic zizmor
  reported 25 informational suggestions and zero low or higher findings.
  Verify hosted checkout on Linux, macOS and Windows under
  [#328](https://github.com/accolver/aerogrid/issues/328).

## Before publication

1. Confirm the local child-launch fix on the hosted macOS runner. The direct
   and dispatcher tests failed on 9db6c11 despite 20 subsequent focused passes.
   Crash reports show a Foundation abort during fork before either shell ran.
   Track [#56](https://github.com/accolver/aerogrid/issues/56) and
   [#196](https://github.com/accolver/aerogrid/issues/196).
2. Verify physical GNOME and Plasma interaction, including mixed apps, empty
   workspaces, editor confirmation and key focus on Bazzite
   ([#327](https://github.com/accolver/aerogrid/issues/327),
   [#325](https://github.com/accolver/aerogrid/issues/325),
   [#326](https://github.com/accolver/aerogrid/issues/326),
   [#310](https://github.com/accolver/aerogrid/issues/310)).
   Complete [endurance](https://github.com/accolver/aerogrid/issues/33)
   and [mixed-display recovery](https://github.com/accolver/aerogrid/issues/28).
3. Require hosted CI, desktop, oracle and security results on the approved
   revision. Local commits have no hosted results. Complete the
   [release review](https://github.com/accolver/aerogrid/issues/37).
4. Verify [Mac signing, notarization and upgrades](https://github.com/accolver/aerogrid/issues/25)
   and [Linux desktop install and rollback](https://github.com/accolver/aerogrid/issues/34).
   The local artifacts under `target/aerogrid-0.3.0-candidate/` are generated
   previews. Keep them out of Git and release uploads.
5. Obtain maintainer approval for the exact commit and tag. Rebuild from the
   approved source, verify downloaded archive provenance and sign the checksum
   manifest before publishing. Link the tagged installation guide in the GitHub release notes. Verify downloads and startup from a clean account.

## Rollback and monitoring

The maintainer should check window restoration, workspace switching,
service-mode exit and editor saves immediately after installation. If windows
remain hidden or settings are lost, stop rollout. Restore windows with the
current manager, stop its login item or service, disable its bridge, and restore
the previous installer, corresponding bridge and backed-up config. Confirm a
single manager is active and visible windows and shortcuts work before resuming.
