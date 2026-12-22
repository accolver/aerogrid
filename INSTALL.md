# Install AeroGrid v0.2.0

This prerelease is in preparation. Once published, choose **v0.2.0** on
[GitHub Releases](https://github.com/accolver/aerogrid/releases). If the
asset for your platform is missing, wait for it or [build from source](README.md).
Save your work, back up your AeroSpace configuration and quit any other tiling
manager before launching AeroGrid. It can move every eligible window.

## Mac · macOS 13 or newer

1. Download **AeroGrid-0.2.0-universal.dmg**. Compare the output of
   `shasum -a 256 AeroGrid-0.2.0-universal.dmg` with the published SHA-256.
2. Open the image, drag **AeroGrid** to **Applications**, then eject the image.
3. Launch **AeroGrid** from Applications. In **System Settings → Privacy & Security → Accessibility**, drag the AeroGrid row into the list and turn it on.
   If dragging fails, click **+**, press **⌘⇧G** and enter `/Applications/AeroGrid.app`.
4. Reopen AeroGrid if prompted. Look for its menu bar icon. To check the connection in Terminal, run
   `/Applications/AeroGrid.app/Contents/MacOS/aerospace list-monitors`.

Use the CLI inside the installed app for recovery. If macOS blocks the download, stop and check the release signature. To roll
back, quit AeroGrid, confirm your windows are visible and restore the previous
app. Remove unused Accessibility entries.

## Linux · x86-64

Download the package for your distribution plus `SHA256SUMS` and
`SHA256SUMS.asc`. Verify the signing key fingerprint against the independently
published project fingerprint. In the download directory, run
`gpg --verify SHA256SUMS.asc SHA256SUMS` and `sha256sum --check --ignore-missing SHA256SUMS`.
Proceed only if the signature is valid and your exact package reports **OK**.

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
