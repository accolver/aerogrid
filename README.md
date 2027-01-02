<p align="center">
  <img src="./docs/assets/aerogrid.svg" alt="AeroGrid logo" width="96" height="96" />
</p>

<h1 align="center">AeroGrid</h1>

<p align="center"><strong>A fast, keyboard-driven tiling window manager for macOS, Linux, and Windows.</strong></p>

AeroGrid automatically arranges your windows into clean, non-overlapping tiles and gives you instant virtual workspaces—using the same [AeroSpace](https://github.com/nikitabobko/AeroSpace)-compatible `~/.aerospace.toml` config across macOS, KDE Plasma 6, GNOME, X11, and Windows 10/11.

<p align="center">
  <img src="./docs/assets/tiling-demo.gif" alt="AeroGrid tiling, floating, and instant workspace switching demo" width="800" />
</p>

---

## What AeroGrid Does

- **Automatic Tiling** — Open windows snap into clean splits with zero overlap. Resize, move, or nest layouts without touching your mouse.
- **Instant Virtual Workspaces** — Jump between workspaces (`Alt+1`–`9`, `Alt+A`–`Z`) with **no animations** and zero delay.
- **Float Anytime** — Pop any window out into floating mode (`Alt+Shift+;` then `F`) or drag it back into the grid whenever you need.
- **One Config, Every Machine** — Drop in your existing `~/.aerospace.toml` on macOS, Linux (KDE Plasma 6 / Bazzite, GNOME 46–51, and X11), and Windows 10/11.

<p align="center">
  <img src="./docs/assets/workspaces-overview.jpg" alt="AeroGrid workspaces and layouts overview" width="800" />
</p>

---

## Installation

For published v0.2.0 downloads use the [prerelease instructions](https://github.com/accolver/aerogrid/blob/v0.2.0/INSTALL.md). The commands below use the renamed tools in this checkout. See the [upgrade guide](INSTALL.md) before switching.

### Windows (Windows 10/11 x64)

1. Double-click `AeroGrid-<version>-x64.msi` — installs per-user (`uiAccess="false"`) with no admin rights or PowerShell required. Same-version rebuilds upgrade in place.
2. Launch **AeroGrid** from the Start Menu. It also starts automatically on login and runs in your taskbar system tray.
3. Uninstall anytime from Windows **Settings → Apps → Installed apps**.

> **Note:** Default per-user and portable builds ship unsigned with `uiAccess="false"`, so elevated (admin) windows cannot be moved across UIPI boundaries. Undocumented `IApplicationView::SetCloak` hiding is build-gated to verified Windows 10/11 builds; other builds use conservative fallbacks (see [Windows Validation](./WINDOWS_NATIVE_VALIDATION.md)).

### macOS

The v0.3.0 universal DMG is a local development preview. The Homebrew cask template points to a future release. To try the current checkout, use the source build instructions below.

On first launch, AeroGrid guides you through granting macOS Accessibility permission and appears in your menu bar.

### Linux (KDE Plasma 6 / Bazzite / Fedora / GNOME)

On Bazzite and Fedora Atomic, [Homebrew on Linux](https://brew.sh) can install AeroGrid in user space. The formula builds the latest remote `main` branch. Run this from a checkout of the repository.

```bash
brew install --formula packaging/homebrew/linux/aerogrid.rb
```

Run `aerogrid install-bridge kde` for Plasma 6 or `aerogrid install-bridge gnome` for GNOME. Log out and back in, then enable AeroGrid Bridge in your desktop settings.

Link and start the Homebrew user service.

```bash
mkdir -p ~/.config/systemd/user
ln -sf "$(brew --prefix aerogrid)/share/systemd/user/aerogrid.service" ~/.config/systemd/user/aerogrid.service
systemctl --user daemon-reload
systemctl --user enable --now aerogrid.service
```

### macOS menu bar

Click the workspace name in the menu bar. In the popover, click a workspace
label to switch to it, or click an **app icon** to edit that app without
switching workspaces. A badge counts multiple windows of the same app.

- **Always float** and **Open on** apply to new windows, not existing ones.
  Choose **Current** and turn off floating to clear a simple rule.
- **Manage app rules…** opens Settings with the app selected. Close Settings
  before editing directly in the popover. Use Settings for platform-specific
  rules, protected callbacks or the first save of a new configuration.
- Expand **Empty Workspaces** to choose an unused workspace. **More** contains
  recovery and Accessibility controls.

### Linux workspace menus

Both Wayland menus put occupied workspaces first and collect empty ones under **Empty Workspaces**. GNOME groups windows by app icon and shows a count for repeated apps. It falls back to a window total when an icon is unavailable or more than six apps share a workspace. Plasma shows app names and counts alongside the workspace. Use **App Rules…** to open AeroGrid Settings directly to per-app launch rules.

### Build from Source (macOS & Linux)

```bash
git clone https://github.com/accolver/aerogrid.git
cd aerogrid
cargo build --locked --release --bin aerogrid-daemon --bin aerogrid
```

On Linux, also build the settings editor and recovery watchdog:

```bash
cargo build --locked --release --bin aerogrid-settings --bin aerogrid-watchdog
```

The binaries are in `target/release/`. Building does not install a desktop bridge or start a service.

---

## Use AeroGrid with an AI agent

Add this entry to a local MCP client's configuration. Use an absolute path
to `aerogrid` if the client doesn't inherit your shell's `PATH`.

```json
{
  "mcpServers": {
    "aerogrid": { "command": "aerogrid", "args": ["mcp"] }
  }
}
```

Try “List my windows by workspace” or “Check this TOML on all five
platform profiles.” The default tools inspect the desktop and validate
proposals. Add `--allow-control` to move windows, `--allow-config-read`
to inspect your settings, or `--allow-config-write` to preview, save and
reload changes. **Only grant write access to trusted agents:** settings
can run commands. The CLI offers the same tools through `aerogrid agent`.

See the [agent guide](docs/agents.md) for examples, permissions and troubleshooting.

## Settings and app preferences

Open **Settings…** from the tray, or launch `aerogrid-settings` directly
(also available as `aerogrid-daemon --settings`). The editor follows the desktop’s
light or dark appearance. Settings edits apply across platforms and save
automatically as you edit, reloading the running daemon. Editing a shared
option reconciles its platform overrides; use **Edit TOML** (or **Open in External Editor**
from its header) for platform-specific customizations.
With no daemon running, the offline editor saves to disk.
**Revert** reads the file again.

- **Workspaces** gives an existing ID an optional label and pins workspaces to
  connected displays, `main`, or `secondary`. `[M] Music` still uses
  `M` in commands, assignments, and shortcuts.
- **Shortcuts** lets you record or type a binding in a mode (pausing AeroGrid
  hotkeys while recording), warns and asks for confirmation before overwriting
  an existing binding, and edits its commands.
- **Layout & gaps** separates where new windows join a workspace from the
  starting layout for new workspaces, and configures unified Inner and Outer gaps.
- In **App rules → Manage defaults**, choose a running app or enter an app ID to set
  **Start floating** and **Open on**. Simple
  `if.app-id`-only `[[on-window-detected]]` rules appear here automatically;
  App rules override them and replace or remove them on edit. These can be
  combined and apply to future eligible windows, before custom window-detection
  callbacks. Launching a routed app switches to its destination; additional
  windows do not trigger that switch.
- Open **App rules** to see running windows under **Active windows**. Search by title
  or app on the left. The list refreshes every second while visible. It shows
  windows, not background processes. Selecting an app loads its saved workspace
  and **Floating** setting on the right. Use **Update rule** to change an existing
  default. Refreshing the list won't discard edits. With **Match Title**
  off, the rule applies to the entire app. Turn it on to match a literal title
  with **Contains**, **Equals** or **Starts with**. These comparisons ignore case.
  Selecting a different window clears the checkbox, even within the same app.
  **Add rule** adds the rule to your draft. Review the title text before saving:
  it becomes part of your config. Earlier callbacks can stop a later match.
- **Saved rules** below the window selector lists app defaults and title matches,
  even for closed apps. Choose **Delete** and confirm **Delete rule** to remove
  one. Use **Edit TOML** for more complex callbacks, which stay hidden here.

For case-sensitive, exact launch titles, select the app in **App rules → Manage defaults** and choose a window title. For example, to keep Steam tiled but open its Friends List floating on workspace `S`:

```toml
[window-launch.steam."Friends List"]
layout = "floating"
workspace = "S"
```

The title must match exactly when the window opens. Windows with the same app ID and title share a rule. If the title changes later, AeroGrid won't move the window. Only saved titles go into your config, so check for private information before sharing it. A window rule replaces both app settings: `layout = "default"` uses AeroGrid's normal classification, `"tiling"` requests a tile, and omitting `workspace` uses normal placement. Remove the window rule to inherit the app settings again. Custom callbacks can still override placement.

In **Settings → Workspaces**, choose a **Default screen** for each workspace.
**Automatic** follows normal placement. A disconnected screen is remembered
and used again when it returns. You can still move a workspace manually.
Explicit display pins override defaults. The `workspace-default-monitor` table
stores OS output identifiers, which can change when you switch ports.

For example, to label workspace `M` and open an app there floating:

```toml
[workspace-labels]
M = "Music"

[app-launch."org.example.Player"]
floating = true
workspace = "M"
```

Use the app’s exact ID. These tables are AeroGrid extensions; Settings offers
to make an AeroGrid copy when editing a discovered AeroSpace file, and quietly
migrates `config-version = 1` configs to `config-version = 2` on save while
preserving their derived `persistent-workspaces`.

## Essential Shortcuts

| Action | Default Shortcut |
|---|---|
| Focus left / down / up / right | `Alt + H` / `J` / `K` / `L` |
| Move window left / down / up / right | `Alt + Shift + H` / `J` / `K` / `L` |
| Switch workspace | `Alt + 1..9` or `Alt + A..Z` |
| Move window to workspace | `Alt + Shift + 1..9` or `A..Z` |
| Previous workspace | `Alt + Tab` |
| Resize focused window | `Alt + -` / `Alt + =` |
| Decrease / increase inner gaps | `Alt + Shift + -` / `Alt + Shift + =` |
| Decrease / increase outer gaps | `Ctrl + Alt + Shift + -` / `Ctrl + Alt + Shift + =` |
| Toggle floating / tiling | `Alt + Shift + ;` then `F` |
| Reload config | `Alt + Shift + ;` then `Esc` |

On KDE Wayland, AeroGrid floats extension windows it recognizes in standard Brave, Chrome, Chromium and Edge profiles. It checks installed extension directory names at startup, not extension contents. Restart the daemon after installing an extension. To tile an extension instead, use `run = 'layout tiling'` in a matching `[[on-window-detected]]` rule.

On KDE Wayland, hold a resize or gap shortcut to keep adjusting it at KDE’s keyboard repeat rate. Release to stop. Only relative adjustments repeat, so `gaps outer +5` repeats but `gaps outer 10` runs once.

Customize any shortcut, gap, or per-app rule in `~/.aerogrid.toml` (see the [full default config](./crates/aero-config/default-config.toml)).

---

AeroGrid reads your existing `~/.aerospace.toml` when no AeroGrid config exists.

## Documentation

- [Default Configuration Reference](./crates/aero-config/default-config.toml) — Every default keybinding, gap, and option
- [Technical Design Document (TDD)](./TDD.md) — Architecture, platform capability matrix, and internals
- [Manual Validation Guide](./MANUAL_VALIDATION.md) — Step-by-step testing checklist
- [macOS Validation & Recovery](./MACOS_NATIVE_VALIDATION.md) · [macOS E2E Tests](./tests/e2e/macos/README.md)
- [Linux Validation & Release Guardrails](./LINUX_NATIVE_VALIDATION.md) · [Linux Wayland E2E Tests](./tests/e2e/linux-wayland/README.md)
- [Windows Validation & Packaging](./WINDOWS_NATIVE_VALIDATION.md) · [Windows E2E Tests](./tests/e2e/windows/README.md)
