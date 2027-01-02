# Grouped App Rules

Group live and saved titles under the app ID. Use the existing `list-windows --json` query, not a new snapshot format. Save only user-selected titles, never window IDs. Match the initial title once: late title changes must not move a window after placement.

- [x] Validate `[window-launch]` across all five profiles. A pair replaces both app fields, including explicit Default / Current.
- [x] Exercise Steam, legacy callback precedence, manual replay, first-title behavior and unsafe windows through the daemon harness.
- [x] Test shared edits with inactive overlays, escaped titles, saved offline rules and stale drafts.
- [x] Verify the Settings UI under Xvfb and two GTK windows with the same Steam ID in isolated KWin. The main client tiled on `1`; Friends List floated on `2`.
- [x] Run independent review and local workspace checks. Full Swift and native macOS verification require [#26](https://github.com/accolver/aerogrid/issues/26) and [#336](https://github.com/accolver/aerogrid/issues/336). Track interactive Windows checks in [#353](https://github.com/accolver/aerogrid/issues/353) and Plasma modal and QML checks in [#354](https://github.com/accolver/aerogrid/issues/354).
