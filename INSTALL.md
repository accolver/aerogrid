# Install AeroGrid v0.2.0

This prerelease is in preparation. Once published, choose **v0.2.0** on
[GitHub Releases](https://github.com/accolver/aerogrid/releases). If the
asset for your platform is missing, wait for it or [build from source](README.md).
Save your work, back up your AeroSpace configuration and quit any other tiling
manager before launching AeroGrid. It can move every eligible window.

## Verify your download

Download the installer for your platform plus `SHA256SUMS`, `SHA256SUMS.asc`
and `AeroGrid-signing-key.asc` from the same release. The release key fingerprint is
`507F 2EC0 7DA5 5B8F 95EE 5963 A174 E357 3E6D 06C3`.
Check it against the [maintainer’s GitHub keys](https://github.com/accolver.gpg).
With GnuPG installed, run these commands in the download folder.

```sh
gpg --show-keys --fingerprint AeroGrid-signing-key.asc
# Continue only if the full fingerprint matches.
gpg --import AeroGrid-signing-key.asc
gpg --verify SHA256SUMS.asc SHA256SUMS
```

Require a good signature from that fingerprint. Then check the installer
as described below. Stop if the signature or checksum fails.

## Mac · macOS 13 or newer

This universal build runs on Apple Silicon and Intel. It is ad-hoc signed
and has no Apple Developer ID or Apple notarization. The GPG signature
verifies the release manifest independently of macOS.

1. Run `shasum -a 256 AeroGrid-0.2.0-universal.dmg` and compare the full
   result with its entry in the verified manifest.
2. Open the image, drag **AeroGrid** to **Applications**, then eject the image.
3. Launch **AeroGrid** from Applications. If macOS says it cannot verify
   the developer and you trust the verified download, open **System Settings
   → Privacy & Security**, scroll to **Security**, select **Open Anyway**
   for AeroGrid and confirm. Stop if macOS reports malware or a damaged app.
   See [Apple’s guidance](https://support.apple.com/en-us/102445).
4. Under **Privacy & Security → Accessibility**, drag the AeroGrid row into
   the list and enable it. Alternatively click **+**, press **⌘⇧G** and
   enter `/Applications/AeroGrid.app`.
5. Reopen AeroGrid if prompted. Check the menu bar icon or run
   `/Applications/AeroGrid.app/Contents/MacOS/aerospace list-monitors`.

Use the bundled CLI for recovery. To roll back, quit AeroGrid, confirm your
windows are visible and restore the previous app. Remove unused Accessibility entries.

## Linux · x86-64

Run `sha256sum --check --ignore-missing SHA256SUMS` and confirm your
exact package reports **OK** before installing.

| Distribution | Install one package |
|---|---|
| Debian sid | `sudo apt install ./aerogrid_0.2.0-1_amd64.deb` |
| Fedora 44 | `sudo dnf install ./aerogrid-0.2.0-1.x86_64.rpm` |
| Arch | `sudo pacman -U ./aerogrid-0.2.0-1-x86_64.pkg.tar.zst` |

**Wayland** — As your normal user, run `aerospace install-bridge gnome`
for GNOME 46–51 or `aerospace install-bridge kde` for Plasma 6. Log out
and back in. Enable the AeroGrid bridge in GNOME Extensions or **System
Settings → Window Management → KWin Scripts**. Run
`systemctl --user start aerospace-rs.service` for this session.

**X11** — Select **AeroGrid (X11)** on the login screen for a standalone
session. Have a terminal shortcut configured first. Keep your existing
desktop session available as a fallback.

Run `aerospace list-monitors` from the active session. To roll back on
Wayland, stop the service, disable the bridge, reinstall the previous package
and [refresh its bridge](tests/e2e/linux-package/README.md#operator-notes).
On X11, log out and select your previous desktop.
