# AeroGrid

**A fast, keyboard-driven tiling window manager for macOS and Linux.**

AeroGrid automatically arranges your windows into clean, non-overlapping tiles and gives you instant virtual workspaces—using the same [AeroSpace](https://github.com/nikitabobko/AeroSpace)-compatible `~/.aerospace.toml` config across macOS, KDE Plasma 6, GNOME, and X11.

<p align="center">
  <img src="./docs/assets/tiling-demo.gif" alt="AeroGrid tiling, floating, and instant workspace switching demo" width="800" />
</p>

---

## What AeroGrid Does

- **Automatic Tiling** — Open windows snap into clean splits with zero overlap. Resize, move, or nest layouts without touching your mouse.
- **Instant Virtual Workspaces** — Jump between workspaces (`Alt+1`–`9`, `Alt+A`–`Z`) with **no animations** and zero delay.
- **Float Anytime** — Pop any window out into floating mode (`Alt+Shift+;` then `F`) or drag it back into the grid whenever you need.
- **One Config, Every Machine** — Drop in your existing `~/.aerospace.toml` on macOS and Linux (KDE Plasma 6 / Bazzite, GNOME 46–51, and X11).

<p align="center">
  <img src="./docs/assets/workspaces-overview.jpg" alt="AeroGrid workspaces and layouts overview" width="800" />
</p>

---

## Installation

### macOS

Download the latest universal `.dmg` from [GitHub Releases](https://github.com/accolver/aerogrid/releases), or install via Homebrew:

```bash
brew install --cask packaging/homebrew/aerogrid.rb
```

On first launch, AeroGrid guides you through granting macOS Accessibility permission and appears in your menu bar.

### Linux (KDE Plasma 6 / Bazzite / Fedora / GNOME)

Install via [Homebrew on Linux](https://brew.sh) (great for Bazzite and Fedora Atomic):

```bash
brew install --formula packaging/homebrew/aerogrid-linux.rb
```

Then install the compositor bridge for your desktop (KDE Plasma 6 or GNOME) and start the background service:

```bash
aerospace install-bridge auto
systemctl --user enable --now aerospace-rs.service
```

> **Note:** On KDE Plasma 6 / GNOME Wayland, log out and back in once after installing the bridge so your compositor loads it.

### Build from Source (macOS & Linux)

```bash
git clone https://github.com/accolver/aerogrid.git
cd aerogrid
cargo build --release --bin aerospaced --bin aerospace
```

---

## Essential Shortcuts

| Action | Default Shortcut |
|---|---|
| Focus left / down / up / right | `Alt + H` / `J` / `K` / `L` |
| Move window left / down / up / right | `Alt + Shift + H` / `J` / `K` / `L` |
| Switch workspace | `Alt + 1..9` or `Alt + A..Z` |
| Move window to workspace | `Alt + Shift + 1..9` or `A..Z` |
| Previous workspace | `Alt + Tab` |
| Resize focused window | `Alt + -` / `Alt + =` |
| Toggle floating / tiling | `Alt + Shift + ;` then `F` |
| Reload config | `Alt + Shift + ;` then `Esc` |

Customize any shortcut, gap, or per-app rule in `~/.aerospace.toml` (see the [full default config](./crates/aero-config/default-config.toml)).

---

## Documentation

- [Default Configuration Reference](./crates/aero-config/default-config.toml) — Every default keybinding, gap, and option
- [Technical Design Document (TDD)](./TDD.md) — Architecture, platform capability matrix, and internals
- [Manual Validation Guide](./MANUAL_VALIDATION.md) — Step-by-step testing checklist
- [macOS Validation & Recovery](./MACOS_NATIVE_VALIDATION.md) · [macOS E2E Tests](./tests/e2e/macos/README.md)
- [Linux Validation & Release Guardrails](./LINUX_NATIVE_VALIDATION.md) · [Linux Wayland E2E Tests](./tests/e2e/linux-wayland/README.md)
