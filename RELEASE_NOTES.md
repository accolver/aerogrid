# AeroGrid v0.3.0 prerelease draft

**Upgrading from v0.2.0?** Save your config, disable the old login item or
service and desktop bridge, then quit the old manager. Confirm all windows
are visible before replacing it. Keep the old installer for rollback.
Follow the [migration guide for this build](https://github.com/accolver/aerogrid/blob/223867bfb398cf02952096ae866126ffd11d9ee3/INSTALL.md#moving-from-v020).

## What's changed

- Use `AeroGrid.app`, `aerogrid`, `aerogrid-daemon` and `aerogrid.service`.
  Update scripts and change `AEROSPACE_*` environment variables to
  `AEROGRID_*`. Existing `~/.aerospace.toml` files still work when there's
  no AeroGrid config. Startup leaves those files intact.
- GNOME and Plasma show occupied workspaces first. GNOME groups duplicate
  app icons with a count. Plasma has an app submenu for mixed workspaces.
  Both can edit layout settings and open a private draft in your editor.
- Wayland handles desktop refreshes during window hiding and overlapping
  wake and lock events. Plasma's service-mode popup can open independently
  of the script window. Standalone X11 now handles lock and sleep events.
- macOS fixes a crash when launching commands and menu helpers. The Secure
  Input warning explains when its owning app has exited and avoids repeated
  alerts. Approve AeroGrid in Accessibility again if macOS prompts you.

## Preview builds

The universal Mac disk image supports Apple Silicon and Intel on macOS 13+.
It is ad-hoc signed and lacks Apple notarization. Linux packages target
Debian sid, Fedora 44 and Arch on x86-64. Refresh your GNOME or KWin bridge
after installation and sign in again.

Publication is on hold pending [Ubuntu recovery validation](https://github.com/accolver/aerogrid/issues/330)
and [release checks](.spec-to-ship/features/v0.3.0/release.md).
Physical Bazzite keyboard and focus tests, mixed displays, endurance runs
and live desktop upgrades remain open. If a window stays hidden, stop the
upgrade and finish recovery before switching versions. Restore the previous
manager, matching bridge and saved config together.
