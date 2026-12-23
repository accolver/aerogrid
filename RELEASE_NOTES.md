# AeroGrid v0.3.0 prerelease draft

This candidate changes app, command and service names. Before upgrading,
back up your config, quit the old manager, confirm your windows are visible
and disable the old login item or desktop bridge. Follow the
[upgrade and rollback guide](INSTALL.md#moving-from-v020).

- **Linux** — GNOME and Plasma group occupied workspaces first. GNOME resolves icons in Shell and shows counts for duplicate apps. Plasma provides an app submenu for mixed workspaces. Both desktops can edit layout settings and open a private draft in your editor.
- **Wayland** — Changes address hidden windows after a desktop refresh and the Plasma service-mode popup. Physical Bazzite keyboard and focus testing remains open in [#310](https://github.com/accolver/aerogrid/issues/310).
- **X11** — The standalone session now responds to lock and sleep events. It has no desktop panel.
- **macOS** — Use AeroGrid.app and the bundled aerogrid command. Reapprove Accessibility if prompted.

The local universal Mac image uses an ad-hoc signature and lacks notarization.
Linux packages target Debian sid, Fedora 44 and Arch on x86-64. Refresh
your GNOME or KWin bridge after installation and sign in again. Physical
multi-display recovery, long endurance runs and live upgrade and rollback
checks are still pending. Keep your previous installer and config for rollback.
