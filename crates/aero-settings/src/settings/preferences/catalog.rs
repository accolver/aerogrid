use super::Kind::{
    self, Choice, Labels, Layout, Link, List, Map, Number, Persistent, Toggle, Version,
};

pub(super) struct Field {
    pub page: &'static str,
    pub group: &'static str,
    pub key: &'static str,
    pub title: &'static str,
    pub help: &'static str,
    pub kind: Kind,
}

macro_rules! catalog {
    ($($page:literal => {$($group:literal => {$( $key:literal => ($title:literal, $help:literal, $kind:expr), )+})+})+) => {
        pub(super) const FIELDS: &[Field] = &[
            $($($(Field {page: $page, group: $group, key: $key, title: $title, help: $help, kind: $kind},)+)+)+
        ];
    };
}

catalog! {
    "General" => {
        "Startup & configuration" => {
            "start-at-login" => ("Start at login", "Launch AeroGrid when you sign in.", Toggle(false)),
            "auto-reload-config" => ("Reload automatically", "Apply valid changes when the file is edited elsewhere.", Toggle(false)),
            "config-version" => ("Configuration version", "Version 1 derives workspaces from shortcuts and display assignments. Version 2 uses an explicit list.", Version),
        }
        "Focus" => {
            "focus-follows-mouse.enabled" => ("Focus follows mouse", "Focus the window under the pointer.", Toggle(false)),
        }
        "IPC" => {
            "ipc.require-session-token" => ("Require a session token", "Only allow clients with a valid token to connect.", Toggle(false)),
        }
    }
    "Layout & gaps" => {
        "New tiled windows" => {
            "new-window-placement" => ("Open in", "Use the focused group’s layout or always join the workspace root.", Choice(&["focused", "root"])),
        }
        "Starting layout for new workspaces" => {
            "default-root-container-layout" => ("Starting layout", "Existing workspaces keep their layout, even when empty.", Layout),
            "default-root-container-orientation" => ("Starting orientation", "Auto follows the shape of the display.", Choice(&["auto", "horizontal", "vertical"])),
        }
        "Gaps" => {
            "gaps.inner.horizontal" => ("Horizontal", "Between columns", Number(0)),
            "gaps.inner.vertical" => ("Vertical", "Between rows", Number(0)),
            "gaps.outer.left" => ("Left", "Display edge", Number(0)),
            "gaps.outer.right" => ("Right", "Display edge", Number(0)),
            "gaps.outer.top" => ("Top", "Display edge", Number(0)),
            "gaps.outer.bottom" => ("Bottom", "Display edge", Number(0)),
        }
        "Accordion" => {
            "default-accordion-orientation" => ("Accordion orientation", "Inherit follows the parent container.", Choice(&["auto", "horizontal", "vertical", "inherit"])),
            "accordion-padding" => ("Accordion padding", "Space left visible on overlapping windows.", Number(30)),
        }
        "Container normalization" => {
            "enable-normalization-flatten-containers" => ("Flatten redundant containers", "Remove containers with a single child. Disable to use split commands.", Toggle(true)),
            "enable-normalization-opposite-orientation-for-nested-containers" => ("Alternate nested split directions", "Switch between horizontal and vertical splits.", Toggle(true)),
        }
    }
    "Workspaces" => {
        "Workspace labels" => {
            "workspace-labels" => ("Optional display names", "Show a label next to the ID in workspace menus.", Labels),
        }
        "Persistent workspaces" => {
            "persistent-workspaces" => ("Keep these workspaces available", "These workspaces exist even when empty.", Persistent),
        }
        "Display assignments" => {
            "workspace-to-monitor-force-assignment" => ("Pin workspaces to displays", "Use main, secondary, a display number or a name pattern. This table replaces inherited assignments.", Map),
        }
    }
    "App rules" => {
        "Window detection" => {
            "on-window-detected" => ("Application rules", "Match windows and run commands.", Link("App rules")),
            "app-launch" => ("Application launch rules", "Choose a workspace or open floating for an app ID.", Link("App rules")),
        }
    }
    "Shortcuts" => {
        "Keyboard" => {
            "key-mapping.preset" => ("Key mapping", "Keyboard preset: QWERTY, Dvorak or Colemak.", Link("Shortcuts")),
            "key-mapping.modifier-aliases" => ("Modifier aliases", "Define names for modifier combinations.", Link("Shortcuts")),
            "key-mapping.key-notation-to-key-code" => ("Custom key codes", "Map custom names to key codes.", Link("Shortcuts")),
        }
        "Modes & bindings" => {
            "mode.main.binding" => ("Main mode", "Shortcut keys and actions.", Link("Shortcuts")),
            "mode.service.binding" => ("Service mode", "Shortcuts in additional modes.", Link("Shortcuts")),
            "mode.main.unbind" => ("Remove inherited shortcuts", "Platform overrides only.", Link("Shortcuts")),
            "mode.main.clear-bindings" => ("Clear inherited bindings", "Start a platform mode without inherited shortcuts.", Link("Shortcuts")),
        }
    }
    "Automation" => {
        "Commands" => {
            "after-startup-command" => ("After startup", "Run these commands when AeroGrid starts.", List),
            "on-focus-changed" => ("When focus changes", "Run when a different window gets focus.", List),
            "on-focused-monitor-changed" => ("When the focused display changes", "Run when focus moves to another monitor.", List),
            "on-mode-changed" => ("When the mode changes", "Run when the active shortcut mode changes.", List),
            "exec-on-workspace-change" => ("When the workspace changes", "Executable first, then one argument per row. No shell.", List),
        }
    }
    "Environment" => {
        "Command environment" => {
            "exec.inherit-env-vars" => ("Inherit environment variables", "Pass the daemon’s environment to commands.", Toggle(true)),
            "exec.env-vars" => ("Environment variables", "Use ${NAME} to reference an inherited value. PWD cannot be set.", Map),
            "exec.shell" => ("Shell and arguments", "Used by exec-and-forget. Enter the program first, then one argument per row.", List),
        }
    }
    "Platform" => {
        "macOS" => {
            "automatically-unhide-macos-hidden-apps" => ("Automatically unhide hidden apps", "Restore hidden macOS apps.", Toggle(false)),
            "experimental-native-tabs" => ("Experimental native tabs", "Requires a restart.", Toggle(false)),
        }
        "Windows" => {
            "hide-strategy" => ("Hide windows using", "How to hide windows on inactive workspaces.", Choice(&["cloak", "minimize", "hide"])),
            "hotkey-backend" => ("Hotkey backend", "Use RegisterHotKey if low-level hooks are unavailable.", Choice(&["low-level-hook", "register-hotkey"])),
            "mask-key-vk" => ("Mask virtual key", "Virtual key code from 0 to 255.", Number(232)),
        }
        "Linux" => {
            "key-mapping.use-physical-preset" => ("Use physical key positions", "Match physical keys instead of keyboard symbols.", Toggle(false)),
            "modal-overlay" => ("Show the modal overlay", "KDE Plasma only.", Toggle(true)),
        }
    }
    "All settings" => {
        "Legacy options" => {
            "after-login-command" => ("After login", "Deprecated. Only [] is accepted. Use after-startup-command.", Link("Edit TOML")),
            "non-empty-workspaces-root-containers-layout-on-startup" => ("Startup layout", "Only the legacy value smart is accepted.", Link("Edit TOML")),
            "indent-for-nested-containers-with-the-same-orientation" => ("Nested container indentation", "Removed. Delete this key from the file.", Link("Edit TOML")),
        }
    }
}
