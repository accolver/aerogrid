# Installation

Check your AeroGrid version before installing. The published v0.2.0 prerelease uses older tool names. The instructions below cover the v0.3.0 source preview.

For **v0.2.0**, use the [prerelease guide](https://github.com/accolver/aerogrid/blob/v0.2.0/INSTALL.md). For a source build, use the [build instructions](https://github.com/accolver/aerogrid#build-from-source-macos--linux) and [platform checklist](https://github.com/accolver/aerogrid/blob/main/INSTALL.md). Preview packages may require a local build.

Before upgrading, back up your config, disable the previous login item and desktop bridge, quit the old manager and confirm all windows have returned. Finish any pending recovery before replacing it. Never run both managers together.

## Windows 10 or 11

Run the x64 MSI for your build. Start **AeroGrid** from the Start menu and look for its icon in the system tray. The per-user installation cannot move elevated windows.

## macOS 13 or later

Open the disk image, drag AeroGrid into Applications and launch the installed copy. Enable AeroGrid under **System Settings → Privacy & Security → Accessibility**. Recheck this permission after an upgrade.

## Linux

Install the package for your distribution. On Wayland, run one bridge command as your normal user:

- GNOME 46–51: `aerogrid install-bridge gnome`
- KDE Plasma 6: `aerogrid install-bridge kde`

Log out and back in. Enable AeroGrid in GNOME Extensions or **System Settings → Window Management → KWin Scripts**. Run `systemctl --user start aerogrid.service`, then `aerogrid list-monitors` from the desktop session.

On X11, follow the [standalone session instructions](https://github.com/accolver/aerogrid/blob/main/INSTALL.md#linux--x86-64). Skip the Wayland bridge.
