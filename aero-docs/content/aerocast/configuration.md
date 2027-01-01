# Configuration

Search for AeroCast Settings in the launcher to configure keyboard shortcuts, desktop integration and optional features. File-based settings live in ~/.aerocast.toml.

## Change the launcher shortcut

Choose a chord your desktop leaves free. To use Ctrl + Space, update the existing general section of your configuration:

```toml
[general]
hotkey = "ctrl-space"
```

Run **Reload Config** from the palette and test the new shortcut. If the palette is hidden, run `aerocast toggle`.

## Bind a command

Open **Settings → Shortcuts** or highlight a result, open its Actions menu and press `F2` on an action. Check for conflicts with other desktop tools before assigning a global shortcut.

## Clipboard history

Clipboard history is opt-in. Review what you copy before enabling storage on a shared computer. To enable it, set the following in your config and reload:

```toml
[clipboard]
enabled = true
```

Type `cb` and press `Enter` to browse entries. Check the [clipboard guide](https://github.com/accolver/aerocast/blob/main/docs/CLIPBOARD.md) for storage and paste behavior.
