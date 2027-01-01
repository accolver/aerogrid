# Installation

Choose an AeroCast installer for your system and verify it against SHA256SUMS from the same release. If a package is unavailable, follow the source build guide.

Check [releases](https://github.com/accolver/aerocast/releases) for your platform. The [installation guide](https://github.com/accolver/aerocast/blob/main/docs/install.md) covers verification and [building from source](https://github.com/accolver/aerocast/blob/main/docs/install.md#build-from-source).

## Windows

Use the x64 setup executable on Windows 10 or 11 with Direct3D 11 and a current graphics driver. Launch **AeroCast** from the Start menu.

## macOS

On Apple silicon with macOS 13 or later, open the DMG, drag AeroCast into Applications and launch the installed copy. Grant access only for features you use. To check the bundled command-line tool, run:

```sh
/Applications/AeroCast.app/Contents/MacOS/aerocast doctor
```

## Linux

The amd64 Debian package targets Ubuntu 24.04 or compatible desktops with glibc 2.39 or newer and Vulkan. With only the verified AeroCast package in the download directory, run:

```sh
sudo apt install ./aerocast_*_amd64.deb
```

Start AeroCast from the applications menu or run `aerocast-daemon` in a desktop terminal. In another terminal run `aerocast doctor`.

## Check the launcher

Press `Alt` + `Space`. If the palette stays hidden, see [shortcut troubleshooting](/docs/aerocast/troubleshooting/).
