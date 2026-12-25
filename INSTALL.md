# Install AeroGrid

**Using the published v0.2.0 prerelease?** Follow the [instructions for that download](https://github.com/accolver/aerogrid/blob/v0.2.0/INSTALL.md).
The new names below apply to [builds from this source tree](README.md).
The package examples refer to the unpublished v0.3.0 candidate.

## Moving from v0.2.0

1. Save work, back up your config and disable the old login item. On Wayland,
   run `systemctl --user disable --now aerospace-rs.service` if you used it.
   Disable the old GNOME extension (`aerospace-rs@aerospace-rs.io`) or KWin
   script (`aerospace-rs`). Log out of an old standalone X11 session.
2. Quit the old manager and check that all windows have returned. If recovery
   is pending, finish it with the old build before replacing it. Keep the
   recovery file intact. Never run both managers or both bridges together.
3. Install the new build. On macOS, approve AeroGrid again in Accessibility
   and re-enable launch at login if desired. On Linux, follow the bridge
   instructions below and run `systemctl --user daemon-reload` before starting
   the new unit. Bazzite users with Linuxbrew should follow the [Linuxbrew formula](packaging/homebrew/linux/aerogrid.rb)'s
   caveats to link `aerogrid.service` first.
4. Use `aerogrid` for CLI commands. Update scripts, explicit executable paths
   and `AEROSPACE_*` settings to `AEROGRID_*`. Existing `~/.aerospace.toml`
   and XDG configs remain readable when no AeroGrid config exists. New files
   default to `~/.aerogrid.toml`. Startup does not rewrite your files.

## Verify a published download

These steps apply once a release with a signed manifest is published.
Local v0.3.0 previews have unsigned checksums. Run `shasum -a 256 -c SHA256SUMS`
in the staging folder or `shasum -a 256 -c *.sha256` beside the individual
checksums to detect accidental changes. Only use a preview you built or
obtained from a trusted source.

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

## Windows · Windows 10/11 (x64)

1. Double-click `AeroGrid-<version>-x64.msi` to install AeroGrid for your user
   account (no administrator rights or PowerShell commands required).
2. Launch **AeroGrid** from the Start Menu. It also starts automatically when
   you sign in to Windows and appears in your taskbar system tray.
3. Optional: uninstall anytime from Windows **Settings → Apps → Installed apps**
   (this cleanly removes the binaries, Start Menu shortcut, user `PATH` entry,
   and Startup entry).

## Mac · macOS 13 or newer

The local universal preview runs on Apple Silicon and Intel. It uses an
ad-hoc signature and lacks Apple notarization. No v0.3.0 Homebrew cask
or signed download is available yet.

1. Run `shasum -a 256 AeroGrid-0.3.0-universal.dmg` and compare the full
   result with the local build checksum or the verified release manifest.
2. Open the image, drag **AeroGrid** to **Applications**, then eject the image.
3. Launch **AeroGrid** from Applications. If macOS says it cannot verify
   the developer and you trust the build, open **System Settings
   → Privacy & Security**, scroll to **Security**, select **Open Anyway**
   for AeroGrid and confirm. Stop if macOS reports malware or a damaged app.
   See [Apple’s guidance](https://support.apple.com/en-us/102445).
4. Under **Privacy & Security → Accessibility**, drag the AeroGrid row into
   the list and enable it. Alternatively click **+**, press **⌘⇧G** and
   enter `/Applications/AeroGrid.app`.
5. Reopen AeroGrid if prompted. Check the menu bar icon or run
   `/Applications/AeroGrid.app/Contents/MacOS/aerogrid list-monitors`.

Use the bundled CLI for recovery. To roll back, quit AeroGrid, confirm your
windows are visible and restore the previous app. Remove unused Accessibility entries.

## Linux · x86-64

For a published release, run `sha256sum --check --ignore-missing SHA256SUMS` and confirm your
exact package reports **OK** before installing.

| Distribution | Install one package |
|---|---|
| Debian sid | `sudo apt install ./aerogrid_0.3.0-1_amd64.deb` |
| Fedora 44 | `sudo dnf install ./aerogrid-0.3.0-1.x86_64.rpm` |
| Arch | `sudo pacman -U ./aerogrid-0.3.0-1-x86_64.pkg.tar.zst` |

**Wayland** — As your normal user, run `aerogrid install-bridge gnome`
for GNOME 46–51 or `aerogrid install-bridge kde` for Plasma 6. Log out
and back in. Enable the AeroGrid bridge in GNOME Extensions or **System
Settings → Window Management → KWin Scripts**. Run
`systemctl --user start aerogrid.service` for this session.

For menu-based settings, install Zenity on GNOME or KDialog on Plasma. Open in Editor also uses GNOME Terminal or Konsole respectively.

**X11** — Select **AeroGrid (X11)** on the login screen for a standalone
session. Have a terminal shortcut configured first. Keep your existing
desktop session available as a fallback.

Run `aerogrid list-monitors` from the active session. To roll back on
Wayland, stop the service, disable the bridge, reinstall the previous package
and [refresh its bridge](tests/e2e/linux-package/README.md#operator-notes).
On X11, log out and select your previous desktop.
