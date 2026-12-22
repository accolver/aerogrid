# v0.2.0 prerelease checklist

**Hold publication.** The first GitHub prerelease increments the workspace
minor from 0.1.0. Engineering milestone numbers continue independently.
See [test results](test-report.md), [dependency review](deps.md) and
[CI diagnosis](debug-report.md).

1. Review the candidate diff and approve an immutable commit. Require green CI,
   desktop, security and package jobs on that commit. Recheck the unresolved
   [Plasma overlay report](https://github.com/accolver/aerogrid/issues/310)
   and [release review](https://github.com/accolver/aerogrid/issues/37).
2. Follow the [Mac build](../../../tests/e2e/macos/README.md#release-packaging-universal--notarization--dmg--homebrew-cask).
   Validate both architectures, Developer ID signatures and notarization of
   the app and image. Check clean install and upgrade
   [#25](https://github.com/accolver/aerogrid/issues/25). Distribute only
   the generated cask with the final image digest. Never ship the template.
3. Run Linux package builds manually on the approved revision. Check all
   three downloaded SHA-256 files, install and roll back on disposable
   desktops [#34](https://github.com/accolver/aerogrid/issues/34).
   Test migration on both platforms [#44](https://github.com/accolver/aerogrid/issues/44).
4. After release approval, sign and verify the v0.2.0 tag. Check the actual
   GitHub source download and generate the external Arch recipe using the
   [Linux preflight](../../../tests/e2e/linux-package/README.md#release-only-preflight-201)
   [#201](https://github.com/accolver/aerogrid/issues/201). Rebuild public
   packages from verified sources. Keep workflow snapshots for inspection only.
5. Assemble the universal DMG, generated cask, Debian, Fedora and Arch packages,
   Arch recipe and .SRCINFO in a clean directory. Generate SHA256SUMS for
   those files and sign with `gpg --armor --detach-sign SHA256SUMS`.
   Publish the key fingerprint independently. Verify all downloads and
   [instructions](../../../INSTALL.md) before publishing with the GitHub
   prerelease flag and [notes](../../../RELEASE_NOTES.md).

On failure, hold the release. For published defects withdraw affected assets,
post rollback guidance and use a new version for corrected binaries.
