# Linux packages and dotfile migration (#34, #44)

## Hosted package builds

[Linux package builds](../../../.github/workflows/linux-packages.yml) runs on
package-related PR paths or manual dispatch. Each amd64 job vendors the locked
checkout as `builder`, then starts a fresh offline container to run
`dpkg-buildpackage -b`, `rpmbuild -bb` or `makepkg`. It extracts the resulting
package and checks eleven paths, modes, both binary identities and versions,
ELF dependencies and nine static assets against source. Debian also checks
the generated `postinst` for opt-in service activation without executing it.
Manual dispatch retains each inspected package and its SHA-256 for seven
days as a workflow artifact. PR jobs do not upload packages. Neither path
installs or publishes them. The vendored checkout is a local snapshot.
Public distribution still requires the original tag archive, Arch checksum,
signatures and desktop activation tests. These jobs cover amd64 only.
Distro images are digest-pinned. Package managers use current distro repos.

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

The harness expects both builds to use the same executable and bridge names.
For current builds, set `BASELINE` to an earlier **post-rename** commit that
differs in both bridge implementations. For the historical comparison against
`33406f5`, run the [v0.2.0 instructions and harness](https://github.com/accolver/aerogrid/blob/v0.2.0/tests/e2e/linux-package/README.md)
from that tag in a separate checkout. For migration across the rename see
[INSTALL.md](../../../INSTALL.md).

Run from the repository root on Debian as a **non-root** user. Requires the
Rust workspace toolchain, Git history including the chosen baseline, make, Python 3,
dpkg-dev, binutils, Xvfb and dbus-daemon. Use trusted source trees only:
the binaries execute as your user, not in a chroot.

```bash
set -euo pipefail
unset CARGO_TARGET_DIR
mkdir -p target
baseline=$(mktemp -d "$PWD/target/baseline.XXXXXXXX")
trap 'rm -rf -- "$baseline"' EXIT
git archive "${BASELINE:?select a post-rename baseline}" | tar -x -C "$baseline"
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

## Full Debian packages, including maintainer scripts

On Debian 13 amd64, add debhelper compat 13, init-system-helpers and PRoot
to the prerequisites above. Run as a non-root user with ptrace available.
Use **only trusted builds**: PRoot redirects paths, not a security boundary.
The installed applications still run as your user with host libraries.
From the repository root, in Bash:

```bash
set -euo pipefail
unset CARGO_TARGET_DIR
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
i=0
for rev in "${BASELINE:?select a post-rename baseline}" "$(git rev-parse HEAD)"; do
    i=$((i+1))
    src=$work/$i
    mkdir "$src"
    git archive "$rev" | tar -x -C "$src"
    cp -r "$src/packaging/linux/debian" "$src/"
    sed -i "1s/([^)]*)/(0.3.0-1~local$i+git$(git rev-parse --short "$rev"))/" "$src/debian/changelog"
    (cd "$src" && dpkg-buildpackage -us -uc -b)
done
python3 -B tests/e2e/linux-package/lifecycle.py --deb-pair "$work"/aerogrid_*_amd64.deb
```

The two arguments are the older and newer `.deb`, in increasing Debian
version order. Both bridge implementations must differ. The test copies
dpkg, Perl, deb-systemd-helper and supporting tools into a private root,
adds the host init-system-helpers dependency record and runs dpkg there.
This executes the generated scripts with empty `DPKG_ROOT`, a private
environment, only `/dev/null` bound and no running systemd. It checks the
contents and atomic replacement of Debian 13 helper state, absence of global enablement, installed
files against extracted package bytes, and the same X11 and migration
checks as above. It also verifies the intermediate `config-files` state
after removal and purges it before the fresh install and direct purge.
A third profile reinstalls the newer package directly from `config-files`
and then purges. Prior opt-in and live activation are separate [#82](https://github.com/accolver/aerogrid/issues/82)
checks.

**PASS** on Debian 13 amd64 with debhelper 13.24.2, local unsigned builds
`0.5.0-1~local1+git66e5a0b` → `0.5.0-1~local2+git35586c9` → rollback.
The recorded build used `dpkg-buildpackage -d -us -uc -b` because the tools
were privately extracted rather than registered in the host dpkg database.
Both reported CLI 0.1.0. Downgrade and nonempty `/usr/bin` and `/usr/lib`
warnings are expected (the private root retains its own tools). This tests
repository revisions, not historical releases, apt resolution or live login.

## Operator notes

For each Wayland upgrade or rollback:

1. Save your work. Logging out closes your Wayland clients. Stop `aerogrid-daemon`
   normally and confirm hidden windows have returned. If you configured
   automatic startup, pause it until the bridge is ready.
2. Disable the AeroGrid extension in GNOME or the KWin script in Plasma,
   then change the package version.
3. As the desktop user, run `aerogrid install-bridge gnome` or
   `aerogrid install-bridge kde` with the **newly installed** CLI. A copy
   in `$XDG_DATA_HOME` (normally `~/.local/share`) can shadow `/usr/share`.
4. Log out and start a fresh Wayland session. Enable the bridge, start
   `aerogrid-daemon` and restore your previous startup preference.

An in-session toggle can leave old code running. In [private upgrade and
rollback tests](https://github.com/accolver/aerogrid/issues/34#issuecomment-7885722848),
GNOME 48.7 retained its extension object and KWin 6.3.6 retained the original
compiled QML even though the installed files matched and focus worked.
Fresh compositor sessions loaded the requested revisions.

- `dpkg` does not own `~/.aerogrid.toml` or the per-user bridge directories
  `gnome-shell/extensions/aerogrid@aerogrid.io` and
  `kwin/scripts/aerogrid`. Purging the package leaves them in place.
  For full removal disable the bridges in the corresponding desktop and
  remove only those user copies after saving local edits.

## Earlier lightweight run — Debian 13 amd64, dpkg 1.22.22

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
release distribution, desktop login and compositor enablement;
[#44](https://github.com/accolver/aerogrid/issues/44) covers migration on real
clean accounts, prompts and physical shortcuts. During this earlier run `dh`, `rpmbuild`, `makepkg`,
`nix`, `systemctl`, `gnome-extensions`, `kwriteconfig6` and `qdbus6` were
absent. No system install, login, compositor activation or physical shortcut
registration was attempted.
