# Configuration

New AeroGrid source builds store settings in ~/.aerogrid.toml. If no AeroGrid configuration exists, the manager can still read a legacy ~/.aerospace.toml or XDG configuration.

Open **Settings** from the tray or menu bar, or run `aerogrid-settings`. Choose **Save & Reload** to apply edits. **Revert** reads the saved file again. With the daemon stopped, the editor saves changes to disk.

## Open an app on a specific workspace

1. Open the workspace menu and select a running app.
2. Choose **Open on → M** to route new windows to workspace M.
3. Enable **Always float** if you want them to float there.

These choices save immediately. They affect future eligible windows. Existing windows stay in place. To review or remove the rule later, open **Settings → App rules**.

## Edit TOML

Back up the file before editing. This example labels M and adds a launch rule. Replace the example app ID with the exact ID of your app. Merge entries into any existing tables.

```toml
[workspace-labels]
M = "Music"

[app-launch."org.example.Player"]
floating = true
workspace = "M"
```

These tables are AeroGrid extensions. If Settings finds an AeroSpace file, use its option to make an AeroGrid copy. To reload a hand-edited configuration, press `Alt` + `Shift` + `;`, then `Esc`.
