# Troubleshooting

If Alt + Space does nothing, check whether AeroCast is running and whether your desktop already uses that shortcut.

## Test the launcher directly

Start AeroCast from the applications menu. With the CLI on your path, run these commands from the active desktop session:

```sh
aerocast status --json
aerocast doctor
aerocast toggle
```

On macOS use the [bundled CLI path](/docs/aerocast/install/#macos). If toggle opens the palette, [choose a different hotkey](/docs/aerocast/configuration/#change-the-launcher-shortcut).

## Linux shortcut unavailable

If your compositor cannot register the global hotkey, bind a desktop shortcut to `/usr/bin/aerocast toggle` for a system package installation. Keep the daemon running in your graphical session.

## An optional feature is unavailable

Open **AeroCast Settings → General → Setup & Diagnostics**. Check the desktop integration and permissions listed for that feature. On macOS, review **Privacy & Security** for the installed app.
