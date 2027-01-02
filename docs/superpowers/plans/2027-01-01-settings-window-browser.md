# Settings: choose a running window

- [x] Fetch individual window IDs, titles and workspaces on demand over existing bounded IPC. Keep browser titles out of logs and app-wide snapshots.
- [x] Add the searchable browser to App rules. Refresh every second while visible, preserve drafts on refresh, load Workspace and Floating per app, reset Match Title and its text when window identity changes, and discard drafts and undo history on close.
- [x] Keep ordinary app rules on the existing writer. Generate literal title callbacks with an exact app ID, real matcher preview, checked workspace commands and precedence warnings. Preserve the separate exact-title editor.
- [x] Exercise selection in egui and HTML, saved TOML, malformed input and existing preferences. Run independent review, `cargo xtask check`, `cargo xtask security` (built-in checks), `cargo machete` and the Settings build.

External scanners were unavailable on the Linux host. See [#335](https://github.com/accolver/aerogrid/issues/335) and [#350](https://github.com/accolver/aerogrid/issues/350) for the remaining security checks.
