# Linux Wayland Window Classification Dump Fixtures (`fixtures/wayland-dumps/`)

Sanitized compositor descriptor snapshots representing real-world Linux Wayland applications across **GNOME Shell (Mutter 46–51)** and **KDE Plasma 6 (KWin 6.0–6.6+)**, including native `xdg_toplevel` and XWayland clients (`TDD.md §8.3, §12.1 L2`, `AGENTS.md §2.2`).

Every `.json` file is validated by `crates/aero-classify/tests/wayland_dumps.rs` across Linux, macOS, and Windows CI with zero compositor dependencies.

## Fixture Policy
- **Zero PII:** No real usernames, file paths, browser URLs, or personal window titles.
- **Coverage:** Normal tiled apps (terminals, browsers, editors, file managers), native fullscreen, dialogs/attached sheets, Picture-in-Picture, JetBrains transients/splashes, Steam XWayland 1×1 helpers, Plasma 6 overlays (`plasmashell`, `krunner`, `applet_popup`, `osd`, `internal_window`), GNOME overlays (`dock`, `notification`, `tooltip`), and KDE multi-activity scoping (`activities: []` = all activities vs. inactive activity).
