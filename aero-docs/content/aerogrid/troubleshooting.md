# Troubleshooting

Start with two ordinary application windows. If they tile correctly, check the affected app’s permissions and rules before changing global settings.

## A window stays outside the grid

Check **Settings → App rules** for **Always float**. Changing it affects newly opened windows. To retile the focused window now, press `Alt` + `Shift` + `;`, then `F`.

On Windows, a standard per-user installation cannot control elevated windows. On macOS, check Accessibility permission for the installed copy of AeroGrid.

## Workspaces do not switch on Wayland

Run `aerogrid list-monitors` inside the desktop session. If no connection is available, check that the [correct desktop bridge](/docs/aerogrid/install/#linux) is enabled and inspect `systemctl --user status aerogrid.service`. Log out and back in after installing a bridge.

## A shortcut opens another action

Check the desktop’s global shortcuts and **Settings → Shortcuts** for conflicts. If the desktop intercepts a chord, type a different binding in the editor. Choose **Save & Reload** and retry from main mode.
