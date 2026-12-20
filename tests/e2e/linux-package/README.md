# Linux packages and dotfile migration (#34, #44)

## Hosted package builds

[Linux package builds](../../../.github/workflows/linux-packages.yml) runs on
package-related PR paths or manual dispatch. Each amd64 job vendors the locked
checkout as `builder`, then starts a fresh offline container to run
`dpkg-buildpackage -b`, `rpmbuild -bb` or `makepkg`. It extracts the resulting
package and checks ten paths, modes, both binary identities and versions,
ELF dependencies and eight static assets against source. Debian also checks
the generated `postinst` for opt-in service activation without executing it.
Nothing is installed on the runner or published.

This uses local source archives: no `v0.5.0` tag was available. Package
recipes target 0.5.0 while the workspace reports 0.1.0. Release version
alignment, a real Arch source checksum (currently `SKIP`), signed downloads,
arm64 and desktop activation remain outside this smoke test. Distro images
are digest-pinned; package managers install tools from current distro repos.

## Release-only preflight (#201)

Use a trusted full local clone and Python 3.11+. Before distribution, record
the approved **full commit ID** independently. Confirm the published `v<V>`
tag resolves to it (use the peeled commit for an annotated tag). Verify
signatures per [TDD](../../../TDD.md) and obtain the **original** bytes from
`https://github.com/accolver/aerogrid/archive/refs/tags/v<V>.tar.gz` (RPM
`Source0` and Arch `source`). Never substitute a local repack or CI snapshot.

From the repository root, set `commit` to that approved ID, `archive` to the
download and `dist` to a separate, empty distribution directory:

```bash
set -euo pipefail
digest=$(sha256sum < "$archive" | cut -d' ' -f1)
git --no-replace-objects show "$commit:packaging/linux/PKGBUILD" |
  sed "s/^sha256sums=('SKIP')$/sha256sums=('$digest')/" > "$dist/PKGBUILD"
python3 tests/e2e/linux-package/release.py "$commit" "$archive" "$dist/PKGBUILD"
```

Ship the checked **external** recipe and regenerate `.SRCINFO` from it. The
archived template cannot contain its own archive's hash. The gate checks the
pinned workspace, lockfile, KWin and distribution versions, Debian suite and
source declarations. It compares a single bounded gzip stream to Git's exact
tar for that commit (including commit marker, prefix, modes and contents),
without extracting files or running recipes. Investigate any format drift.
The checksum covers the compressed download; recheck if GitHub regenerates it.
Offline success cannot establish tag availability, download origin or signing.

Run the offline controls independently with
`python3 tests/e2e/linux-package/test_release.py`. These use disposable Git
commits, no tags. The candidate builds above do not invoke the release gate.

## Local Debian lifecycle

Run from the repository root on Debian as a **non-root** user. Requires the
Rust workspace toolchain, Git history including `33406f5`, make, Python 3,
dpkg-dev, binutils, Xvfb and dbus-daemon. Use trusted source trees only:
the binaries execute as your user, not in a chroot.

```bash
set -euo pipefail
unset CARGO_TARGET_DIR
mkdir -p target
baseline=$(mktemp -d "$PWD/target/baseline.XXXXXXXX")
trap 'rm -rf -- "$baseline"' EXIT
git archive 33406f5409b117104cee1cfff56dc705327899c7 | tar -x -C "$baseline"
make -C "$baseline" -f packaging/linux/debian/rules override_dh_auto_build
make -f packaging/linux/debian/rules override_dh_auto_build
python3 tests/e2e/linux-package/lifecycle.py "$baseline"
```

The baseline predates changes to **both** GNOME `extension.js` and KWin
`contents/ui/main.qml`. The test rejects a baseline without those differences.
Each checkout supplies its own release binaries, embedded bridges, Debian
rules, control and data. The test substitutes a changelog with local Debian
revisions `0.1.0-1` and `0.1.0-2`, runs the install override, `dpkg-shlibdeps`,
`dpkg-gencontrol` and `dpkg-deb`. These are unsigned test packages, not
published releases or a full debhelper build.

`dpkg --root` operates on a temporary directory with a dedicated database
seeded with the host's libc6 and libgcc-s1 status records. The installed
binaries use host libraries. This checks package dependencies against those
records, not repository resolution. A disposable HOME inside that root
survives across transactions. No system account is created.

## Operator notes

- Stop the daemon before upgrading or rolling back. A user bridge under
  `~/.local/share` can shadow the packaged copy in `/usr/share`. Repeat
  `aerospace install-bridge gnome` or `aerospace install-bridge kde` with
  the matching installed binary after **each** change, including rollback.
- `dpkg` does not own `~/.aerospace.toml` or the per-user bridge directories
  `gnome-shell/extensions/aerospace-rs@aerospace-rs.io` and
  `kwin/scripts/aerospace-rs`. Purging the package leaves them in place.
  For full removal disable the bridges in the corresponding desktop and
  remove only those user copies after saving local edits.

## Recorded run — Debian 13 amd64, dpkg 1.22.22

**PASS** `33406f5` → `2c2512c` → `33406f5` → remove, then clean
`2c2512c` install in a second profile → purge. Both release builds reported
CLI `0.1.0`, GNOME bridge `1` (Shell 46–51 in metadata), KWin `0.5.0`.
`dpkg-shlibdeps` warned about Debian's merged-usr loader diversion and
generated `libc6 (>= 2.39), libgcc-s1 (>= 4.2)` for both. The downgrade
warning was expected. An initial harness run failed before packaging because
`dpkg-gencontrol` defaulted to `debian/tmp`; the rerun used the actual
`debian/aerogrid` staging directory.

- Four installed states: checked dpkg status/version and ten files (bytes
  and modes), including the X session and user service launch directives.
  `readelf -d` found neither libxcb nor libxkbcommon in the daemon.
- Both user bridge installers ran twice per state. All six files matched
  that revision. Package replacement alone retained the **previous** user
  copies. Both removal paths cleared `/usr` payloads and preserved user data.
- Four X11 starts under authenticated Xvfb on a private D-Bus session:
  discovered `~/.aerospace.toml`, reloaded the v2 fixture with README resize
  bindings, triggered `cmd-h = []`, switched main → service → main via
  `trigger-binding`, stopped by SIGTERM (exit 0, process group gone, lock
  available). No permission prompts or missing commands on this path.
  The TOML remained byte-identical.

Still open: [#34](https://github.com/accolver/aerogrid/issues/34) covers
distribution builds, login/service activation and compositor enablement;
[#44](https://github.com/accolver/aerogrid/issues/44) covers migration on real
clean accounts, prompts and physical shortcuts. `dh`, `rpmbuild`, `makepkg`,
`nix`, `systemctl`, `gnome-extensions`, `kwriteconfig6` and `qdbus6` were
absent. No system install, login, compositor activation or physical shortcut
registration was attempted.
