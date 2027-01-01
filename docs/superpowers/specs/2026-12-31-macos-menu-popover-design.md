# AeroGrid macOS menu bar popover (#345)

Alan selected the full popover. Design pending approval. Full review required because native AppKit events will initiate configuration edits. Baseline: bfe7afd. The current `NSMenu` treats each workspace title and its attached images as one switch target. The Settings picker fix does not change that behavior.

## Approaches

- **Selected:** a native AppKit popover anchored to the existing status item. Separate buttons allow direct editing without dismissing the list. This requires explicit keyboard navigation, sizing, dismissal and error handling.
- **Rejected:** keep the native menu and add app submenus. Less AppKit work, but it cannot deliver the selected inline interaction. Opening Settings on icon click alone also misses the goal.

## Visual and interaction contract

Use the supplied Orbit Racer screenshot as the reference, not as an asset. Aim for a 300 pt wide panel, 15 pt insets, 42 pt rows, 26 pt app icons, system typography, rounded corners, subtle separators, warm light background and system dark equivalent. Use AeroGrid orange for the active check, row tint, selected icon outline and enabled toggle. Respect increased contrast and reduced transparency. Keep the current menu bar label and existing workspace display labels.

```text
AeroGrid                     ● Enabled
  1                        [VS] [Term]
  2                              [🌐²]
✓ G                       [Orbit] [Chat]
  ┌ Orbit Racer                    × ┐
  │ New windows only                 │
  │ Always float                [on] │
  │ Open on                      G › │
  │ Manage app rules…              ↗ │
  └──────────────────────────────────┘
  M                            [Music]
  Empty Workspaces                  ⌄
──────────────────────────────────────
  Pause AeroGrid / Resume AeroGrid
  Settings…                         ⌘,
  Reload Config
  More…                              ›
  Quit AeroGrid
```

- Clicking the workspace label or row background switches workspace and closes the panel. Clicking an icon **never** switches workspace, focuses a window or writes a rule. Expand one editor under that row; clicking it again or × collapses it. Another icon moves the editor. Badge counts above one; overflow opens a list of remaining apps, not an unlabelled truncation. Resolve icons by verified process identity with an accessible fallback. Never derive rule IDs from icons or names.
- Show the effective launch rule, not the current window state. Toggle floating and choose Current (no destination) or an exact workspace name independently. Use labels for display only. Off + Current clears the simple rule. Only new eligible windows are affected. Manage app rules opens Settings focused on the selected app. No new config keys, retroactive movement or custom callback editor.
- Empty Workspaces starts collapsed and expands the existing grid in place. Preserve the desktop's ordering, disabled actions, prominent exit from non-main binding modes, and Secure Input, WAL and login warnings. Keep general App Rules, Recover Windows and Reset Accessibility Permission under More, with existing safeguards. Keep Pause/Resume, Settings, Reload Config and Quit visible. No changes to Linux or Windows menus.
- Constrain to the active screen's visible frame. Scroll the workspace area to keep the editor reachable, including on short displays. Use native button semantics, VoiceOver labels including app name and count, logical Tab order and Return/Space activation. Escape closes a chooser, then the editor, then the popover. Outside click dismisses without cancelling a submitted edit.

## Ownership and persistence

AppKit owns presentation on the main thread. Use `TrayMenuState.mac.by_workspace` and `TrayApp` for grouped icons, counts and live tokens. Discard selections when the representative token disappears or changes identity. Refresh rows in place. Preserve focus and scroll position where possible. Do not retain AppKit borrows across callbacks. Catch panics at FFI boundaries.

Keep the TDD §4 editor-only action boundary. A tray action selects a live window token to present the inline editor; it never carries a write command over public IPC or a bridge. Only a separate local toggle or destination selection authorizes an edit. Revalidate token, exact ID, workspace, session, unlocked state and source revision before accepting that gesture. Allow editing while paused, never while read-only or locked. No filesystem work on the Brain or AppKit thread. Use a bounded off-Brain writer and a single pending edit per editor. Disable conflicting controls until completion; correlate results with the selected token and revision.

Share the Settings rule transformation and guarded save path rather than introducing a second TOML writer. Match Settings across profiles, preserving comments, unrelated keys and complex callbacks. Reject invalid, externally changed or migration-required files and point to Settings. For the first version, if the full Settings editor is already open, defer writes to it rather than risking an unsaved draft: show “Close Settings to edit here” with Manage app rules still available. Serialize editor opening with pending writes. Distinguish saving from reload confirmation. On save failure restore prior values and display the reason; if saved but not accepted, show “Saved, reload unconfirmed” and offer Reload Config. Never report success based on a click alone.

### Proposed conflict policy

Display only the active macOS rule. Use Settings’ shared-rule semantics for ordinary edits, with a short “Shared across platforms” hint. If the Settings fallback differs from the macOS rule, or the write would overwrite a distinct OS-specific choice, disable inline changes and explain “Platform-specific rule. Edit in Settings.” Never import a Windows-only destination or silently remove it. Validate the proposed result using the normal config parser before writing. If a protected callback prevents clearing or changing the effective preference, leave the file untouched and direct the user to Settings with an explanation. Other custom callbacks can still override placement; do not promise that the resulting window will always follow the preference. Cover both conflicts with fixture tests.

## Verification and delivery

Before implementation, review the local editor boundary, config ownership and native lifecycle independently and record contract changes in TDD.md. Builder chooses native controls, exact layout constraints and module boundaries. Test real rule round trips, stop barriers, duplicate IDs, missing icons, stale tokens, competing edits, locked/paused states, reload errors and keyboard dismissal. Exercise the installed signed bundle on macOS: inspect light/dark captures, verify icons and labels hit different targets, configure Finder without opening Settings, reopen to verify persistence, confirm an existing window stays put and a new window follows the rule, then restore the test configuration. Verify recovery controls, overflow and compact screens. A source change or a Settings-only test is not proof the menu shipped.
