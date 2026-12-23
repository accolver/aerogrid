# v0.2.0 prerelease checklist

**Hold publication.** The first GitHub prerelease increments the workspace
minor from 0.1.0. Engineering milestone numbers continue independently.
See [test results](test-report.md), [dependency review](deps.md) and
[CI diagnosis](debug-report.md).

1. Review the candidate diff and approve an immutable commit. Require green CI,
   desktop, security and package jobs on that commit. Recheck the unresolved
   [Plasma overlay report](https://github.com/accolver/aerogrid/issues/310)
   and [release review](https://github.com/accolver/aerogrid/issues/37).
2. Use the [ad-hoc universal Mac build](../../../tests/e2e/macos/README.md#v020-prerelease).
   The owner approved omitting Developer ID and notarization for this prerelease.
   Verify both architectures, app signature, Gatekeeper first launch, clean
   install and upgrade [#25](https://github.com/accolver/aerogrid/issues/25).
   Omit the cask. Keep Developer ID and notarization as general release goals.
3. Run Linux package builds manually on the approved revision. Check all
   three downloaded SHA-256 files, install and roll back on disposable
   desktops [#34](https://github.com/accolver/aerogrid/issues/34).
   Test migration on both platforms [#44](https://github.com/accolver/aerogrid/issues/44).
4. After release approval, sign and verify the v0.2.0 tag. Check the actual
   GitHub source download and generate the external Arch recipe using the
   [Linux preflight](../../../tests/e2e/linux-package/README.md#release-only-preflight-201)
   [#201](https://github.com/accolver/aerogrid/issues/201). Rebuild public
   packages from verified sources. Keep workflow snapshots for inspection only.
5. Assemble the universal DMG, AeroGrid-signing-key.asc, Debian, Fedora and Arch packages,
   Arch recipe and .SRCINFO in a clean directory. Use release key `507F2EC07DA55B8F95EE5963A174E3573E6D06C3`. Generate SHA256SUMS for
   those files and sign with `gpg --local-user 507F2EC07DA55B8F95EE5963A174E3573E6D06C3 --armor --detach-sign SHA256SUMS`.
   Publish the key fingerprint independently. Verify all downloads and
   [instructions](../../../INSTALL.md) before publishing with the GitHub
   prerelease flag and [notes](../../../RELEASE_NOTES.md).

On failure, hold the release. For published defects withdraw affected assets,
post rollback guidance and use a new version for corrected binaries.
