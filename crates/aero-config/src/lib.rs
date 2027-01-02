#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Configuration schema, full 26-key verbatim upstream TOML parser, 5-profile `[os.*]`
//! sequential layering, dual keymap synthesis, and diagnostics (`TDD.md §4`).

pub mod keymap;
pub mod parser;
pub mod schema;

pub use keymap::{
    CompiledBinding, KeyCode, KeyMappingConfig, KeyPreset, ModeConfig, Modifiers,
    export_platform_keymap, format_canonical_key_id,
};
pub use parser::{default_config, parse_config_str};
pub use schema::{
    AppLaunchRule, CONFIG_REGEX_SIZE_LIMIT_BYTES, ConfigDiagnostic, ConfigVersion,
    DefaultAccordionOrientationConfig, DefaultRootLayoutConfig, DefaultRootOrientationConfig,
    DiagnosticSeverity, DynamicConfigValue, ExecConfig, FocusFollowsMouseConfig, GapsConfig,
    IpcConfig, KdeConfig, LegacyWindowMatcher, LinuxConfig, NewWindowPlacementConfig,
    ParseConfigResult, ParseOptions, PerMonitorValue, SourceSpan, SynthesizedConfig, TargetOs,
    TargetProfile, WindowDetectedCallback, WindowDetectedMatcher, WindowLaunchLayout,
    WindowLaunchRule, WindowsConfig, WindowsHideStrategy, WindowsHotkeyBackend,
    compile_case_insensitive_regex, is_legacy_aerospace_config_path, resolve_monitor_description,
    should_merge_defaults_for_paths, simple_app_launch_shell,
};

/// Embedded `AeroGrid` `default-config.toml` (`config-version = 2`).
pub const DEFAULT_CONFIG_TOML: &str = include_str!("../default-config.toml");

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    use aero_cli_args::{CmdArgs, LogicalWorkspaceName, Shell};
    use aero_platform::{BackendCapabilities, CoordSpace, MonitorInfo, Rect};

    use super::*;

    fn mac_opts() -> ParseOptions {
        let mut inherited_env = BTreeMap::new();
        inherited_env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
        inherited_env.insert("HOME".to_owned(), "/Users/tester".to_owned());
        ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env,
            running_experimental_native_tabs: None,
            merge_defaults: false,
        }
    }

    #[test]
    fn launch_and_label_overlays_replace_only_matching_entries() {
        let result = parse_config_str(
            r"
config-version = 2
[workspace-labels]
M = 'Music'
X = 'Shared'
[app-launch.'org.example.Player']
floating = true
workspace = 'M'
[app-launch.Other]
floating = true
[os.linux.workspace-labels]
M = 'Linux'
[os.linux.app-launch.'org.example.Player']
workspace = 'L'
[os.linux.kde.app-launch.'org.example.Player']
floating = true
",
            &mac_opts(),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let summary = TargetProfile::ALL.map(|profile| {
            let cfg = &result.profiles[&profile];
            assert_eq!(cfg.workspace_labels["X"], "Shared");
            assert!(cfg.app_launch["Other"].floating);
            assert_eq!(cfg.persistent_workspaces.len(), 0);
            let rule = &cfg.app_launch["org.example.Player"];
            (
                profile.as_str(),
                &cfg.workspace_labels["M"],
                rule.floating,
                &rule.workspace,
            )
        });
        insta::assert_json_snapshot!(summary, @r###"
        [
          [
            "macos",
            "Music",
            true,
            "M"
          ],
          [
            "linux/x11",
            "Linux",
            false,
            "L"
          ],
          [
            "linux/gnome",
            "Linux",
            false,
            "L"
          ],
          [
            "linux/kde",
            "Linux",
            true,
            null
          ],
          [
            "windows",
            "Music",
            true,
            "M"
          ]
        ]
        "###);
    }

    #[test]
    fn window_launch_overlays_replace_whole_pairs_and_preserve_literal_keys() {
        let result = parse_config_str(
            r"
config-version = 2
[window-launch.' com.Steam '.'Friends List']
layout = 'floating'
workspace = 'M'
[window-launch.' com.Steam '.' Friends List ']
layout = 'tiling'
[window-launch.' com.Steam '.'friends list']
layout = 'default'
[window-launch.' com.steam '.'Friends List']
layout = 'tiling'
[os.linux.window-launch.' com.Steam '.'Friends List']
layout = 'tiling'
[os.linux.wayland.window-launch.' com.Steam '.'Friends List']
layout = 'floating'
workspace = 'W'
[os.linux.kde.window-launch.' com.Steam '.'Friends List']
layout = 'default'
",
            &mac_opts(),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let summary = TargetProfile::ALL.map(|profile| {
            let rules = &result.profiles[&profile].window_launch;
            assert_eq!(rules.len(), 2);
            let titles = &rules[" com.Steam "];
            assert_eq!(titles.len(), 3);
            assert_eq!(titles[" Friends List "].layout, WindowLaunchLayout::Tiling);
            assert_eq!(titles["friends list"], WindowLaunchRule::default());
            assert_eq!(
                rules[" com.steam "]["Friends List"].layout,
                WindowLaunchLayout::Tiling
            );
            let rule = &titles["Friends List"];
            (profile.as_str(), rule.layout, &rule.workspace)
        });
        insta::assert_json_snapshot!(summary, @r###"
        [
          [
            "macos",
            "Floating",
            "M"
          ],
          [
            "linux/x11",
            "Tiling",
            null
          ],
          [
            "linux/gnome",
            "Floating",
            "W"
          ],
          [
            "linux/kde",
            "Default",
            null
          ],
          [
            "windows",
            "Floating",
            "M"
          ]
        ]
        "###);
    }

    #[test]
    fn window_launch_rejects_malformed_pairs_without_overriding_valid_rules() {
        for invalid in [
            "window-launch = []",
            "window-launch.' '.Title.layout = 'tiling'",
            r#"window-launch."app\t".Title.layout = 'tiling'"#,
            "window-launch.App = false",
            "window-launch.App.''.layout = 'tiling'",
            r#"window-launch.App."Title\n".layout = 'tiling'"#,
            "window-launch.App.Title = 1",
            "window-launch.App.Title.workspace = 'M'",
            "window-launch.App.Title.layout = true",
            "window-launch.App.Title.layout = 'tiles'",
            "window-launch.App.Title = { layout = 'tiling', workspace = '_reserved' }",
            "window-launch.App.Title = { layout = 'tiling', workspace = 2 }",
            "window-launch.App.Title = { layout = 'tiling', run = 'close' }",
        ] {
            let parsed = parse_config_str(
                &format!(
                    "config-version = 2\nwindow-launch.App.Title.layout = 'floating'\nos.windows.{invalid}"
                ),
                &mac_opts(),
            );
            assert_eq!(parsed.errors.len(), 1, "{invalid}: {:?}", parsed.errors);
            assert!(
                parsed.errors[0]
                    .backtrace
                    .starts_with("os.windows.window-launch")
            );
            for cfg in parsed.profiles.values() {
                assert_eq!(cfg.window_launch.len(), 1, "{invalid}");
                assert_eq!(cfg.window_launch["App"].len(), 1, "{invalid}");
                assert_eq!(
                    cfg.window_launch["App"]["Title"].layout,
                    WindowLaunchLayout::Floating,
                    "{invalid}"
                );
            }
        }
    }

    #[test]
    fn workspace_defaults_merge_by_id_across_profiles() {
        let result = parse_config_str(
            "config-version = 2\nworkspace-default-monitor.M = 'DP-1'\nworkspace-default-monitor.X = 'shared'\nos.linux.workspace-default-monitor.M = 'HDMI-1'\nos.linux.kde.workspace-default-monitor.M = ''",
            &mac_opts(),
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let defaults = TargetProfile::ALL.map(|profile| {
            let map = &result.profiles[&profile].workspace_default_monitor;
            assert!(
                map.iter()
                    .any(|(name, id)| name.as_str() == "X" && id == "shared")
            );
            map.iter()
                .find(|(name, _)| name.as_str() == "M")
                .map(|(_, id)| id)
        });
        insta::assert_json_snapshot!(defaults, @r###"
        [
          "DP-1",
          "HDMI-1",
          "HDMI-1",
          "",
          "DP-1"
        ]
        "###);
    }

    #[test]
    fn launch_and_label_diagnostics_reject_invalid_entries() {
        for invalid in [
            "workspace-default-monitor = false",
            "workspace-default-monitor.M = 1",
            "workspace-default-monitor.'bad name' = 'DP-1'",
            "workspace-default-monitor.M = \"D\\nP\"",
            "workspace-labels = false",
            "workspace-labels.M = 12",
            "workspace-labels.'bad name' = 'Music'",
            "app-launch = []",
            "app-launch.''.floating = true",
            "app-launch.X = true",
            "app-launch.X.workspace = '_reserved'",
            "app-launch.X.workspace = 3",
            "app-launch.X.floating = 'yes'",
            "os.windows.app-launch.X.run = 'close'",
        ] {
            let parsed = parse_config_str(invalid, &mac_opts());
            assert!(!parsed.errors.is_empty(), "{invalid}");
        }
    }

    #[test]
    fn mac_and_kde_repeat_only_single_relative_resize_or_gap_steps() {
        let parsed = parse_config_str(
            r"
config-version = 2
[mode.main.binding]
alt-a = 'resize width +4'
alt-b = 'resize height -7'
alt-c = 'resize width 500'
alt-d = 'close'
alt-e = ['resize width +4', 'close']
alt-f = 'gaps inner +5'
alt-g = 'gaps outer -5'
alt-h = 'gaps all 10'
alt-i = 'gaps inner +0'
alt-j = ['gaps inner +5', 'gaps outer -5']
cmd-h = []
",
            &mac_opts(),
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for profile in TargetProfile::ALL {
            let map = parsed.profiles[&profile]
                .keymaps
                .iter()
                .find(|m| m.mode == "main")
                .unwrap_or_else(|| panic!("missing main mode"));
            assert_eq!(map.bindings.len(), 11);
            for b in &map.bindings {
                assert_eq!(
                    b.repeatable,
                    !matches!(profile, TargetProfile::MacOs | TargetProfile::LinuxKde)
                        || matches!(
                            b.raw_notation.as_str(),
                            "alt-a" | "alt-b" | "alt-f" | "alt-g"
                        ),
                    "{profile:?} {}",
                    b.raw_notation
                );
            }
        }
    }

    #[test]
    fn five_profile_capabilities_match_canonical_55_cell_tdd_matrix() {
        use BackendCapabilities as Cap;

        assert_eq!(TargetProfile::ALL.len(), 5);
        let all_bits = [
            Cap::MODAL_SINGLE_KEYS,
            Cap::MODAL_SWALLOWS_UNBOUND,
            Cap::DYNAMIC_HOTKEY_RELOAD,
            Cap::POINTER_WARP,
            Cap::POINTER_QUERY,
            Cap::FOCUS_FOLLOWS_MOUSE,
            Cap::ASYNC_CONFIGURE,
            Cap::NATIVE_FULLSCREEN,
            Cap::NATIVE_MINIMIZE,
            Cap::WORKSPACE_CLEAN_UNMAP,
            Cap::VOLUME_CONTROL,
            Cap::LOGIN_ITEM,
            Cap::TRAY_ICON,
        ];
        let expected: [(TargetProfile, [bool; 13]); 5] = [
            (
                TargetProfile::MacOs,
                [
                    true, false, true, true, true, true, false, true, true, false, true, true, true,
                ],
            ),
            (
                TargetProfile::LinuxX11,
                [
                    true, false, true, true, true, true, false, true, true, true, true, false,
                    false,
                ],
            ),
            (
                TargetProfile::LinuxGnome,
                [
                    true, true, true, true, true, false, true, true, true, true, true, true, true,
                ],
            ),
            (
                TargetProfile::LinuxKde,
                [
                    false, false, true, false, false, false, true, true, true, true, true, true,
                    true,
                ],
            ),
            (
                TargetProfile::Windows,
                [
                    true, false, true, true, true, true, true, false, true, true, true, true, true,
                ],
            ),
        ];

        for (profile, flags) in expected {
            let actual = profile.default_capabilities();
            for (bit, should_be_set) in all_bits.into_iter().zip(flags) {
                assert_eq!(
                    actual.contains(bit),
                    should_be_set,
                    "capability mismatch for {profile:?} bit {bit:?}"
                );
            }
        }
    }

    #[test]
    fn default_config_parses_cleanly_with_zero_errors_and_31_workspaces() {
        for profile in TargetProfile::ALL {
            let opts = ParseOptions {
                active_profile: profile,
                ..mac_opts()
            };
            let res = default_config(&opts);
            assert!(
                res.errors.is_empty(),
                "profile {profile:?} errors: {:?}",
                res.errors
            );
            assert!(
                res.warnings.is_empty(),
                "profile {profile:?} warnings: {:?}",
                res.warnings
            );
            assert!(res.allow_reload_config());
            let active = res.active_config();
            assert_eq!(active.version, ConfigVersion::V2);
            assert!(
                active.start_at_login,
                "profile {profile:?} must default start-at-login to true"
            );
            assert!(
                active.auto_reload_config,
                "profile {profile:?} must default auto-reload-config to true"
            );
        }

        let res = default_config(&mac_opts());
        let mac = res.active_config();
        assert_eq!(mac.version, ConfigVersion::V2);
        assert_eq!(mac.persistent_workspaces.len(), 31);
        assert_eq!(mac.accordion_padding, 30);
        assert!(mac.modes.contains_key("main"));
        assert!(mac.modes.contains_key("service"));
        assert_eq!(
            mac.exec.resolved_env.get("PATH").map(String::as_str),
            Some("/opt/homebrew/bin:/opt/homebrew/sbin:/usr/bin:/bin")
        );
        assert!(mac.modes["main"].bindings.contains_key("alt-tab"));
        assert!(mac.modes["main"].bindings.contains_key("alt-shift-period"));
        assert!(mac.modes["main"].bindings.contains_key("alt-shift-comma"));
        assert!(!mac.modes["main"].bindings.contains_key("alt-slash"));
        assert!(!mac.modes["main"].bindings.contains_key("alt-comma"));
        assert_eq!(mac.on_focused_monitor_changed.flatten().len(), 1);

        let gnome = &res.profiles[&TargetProfile::LinuxGnome];
        assert_eq!(
            gnome.on_focused_monitor_changed.flatten().len(),
            1,
            "GNOME supports POINTER_WARP and must keep move-mouse default"
        );
        let kde = &res.profiles[&TargetProfile::LinuxKde];
        assert_eq!(
            kde.on_focused_monitor_changed.flatten().len(),
            0,
            "KDE does not support POINTER_WARP and must clear move-mouse default"
        );

        let win = &res.profiles[&TargetProfile::Windows];
        assert!(
            !win.modes["main"].bindings.contains_key("alt-tab"),
            "Windows default config must leave native Alt+Tab unbound"
        );
        assert!(win.modes["main"].bindings.contains_key("alt-shift-tab"));
    }

    #[test]
    fn resize_steps_use_embedded_defaults_or_explicit_toml() {
        use aero_cli_args::{
            ResizeDimensionArg,
            ResizeUnitsArg::{Add, Subtract},
        };

        let custom = parse_config_str(
            "config-version = 2\n[mode.main.binding]\nalt-minus = 'resize smart -25'\nalt-equal = 'resize smart +75'\n",
            &mac_opts(),
        );
        for (config, shrink, grow) in [(default_config(&mac_opts()), 50, 50), (custom, 25, 75)] {
            assert!(config.errors.is_empty(), "{:?}", config.errors);
            for profile in TargetProfile::ALL {
                let main = &config.profiles[&profile].modes["main"];
                for (key, units) in [("alt-minus", Subtract(shrink)), ("alt-equal", Add(grow))] {
                    let shell = &main.bindings[key].commands;
                    assert_eq!(
                        shell,
                        &Shell::Cmd(CmdArgs::Resize {
                            dimension: ResizeDimensionArg::Smart,
                            units,
                            window_id: None,
                        }),
                        "{profile:?} {key}"
                    );
                    assert!(keymap::is_relative_resize(shell));
                }
            }
        }
    }

    #[test]
    fn default_gap_bindings_adjust_inner_and_outer_gaps_by_five_across_all_profiles() {
        use aero_cli_args::{
            GapsTargetArg,
            ResizeUnitsArg::{Add, Subtract},
        };

        let config = default_config(&mac_opts());
        assert!(config.errors.is_empty(), "{:?}", config.errors);
        for profile in TargetProfile::ALL {
            let main = &config.profiles[&profile].modes["main"];
            for (key, target, units) in [
                ("alt-shift-minus", GapsTargetArg::Inner, Subtract(5)),
                ("alt-shift-equal", GapsTargetArg::Inner, Add(5)),
                ("alt-ctrl-shift-minus", GapsTargetArg::Outer, Subtract(5)),
                ("alt-ctrl-shift-equal", GapsTargetArg::Outer, Add(5)),
            ] {
                let shell = &main.bindings[key].commands;
                assert_eq!(
                    shell,
                    &Shell::Cmd(CmdArgs::Gaps { target, units }),
                    "{profile:?} {key}"
                );
                assert!(keymap::is_relative_resize(shell));
            }
        }
    }

    #[test]
    fn empty_config_parses_as_v1_with_deprecation_warning_and_empty_modes() {
        let res = parse_config_str("", &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].message.contains("config-version = 1"));
        assert!(res.active_config().modes.is_empty());
        assert!(
            res.active_config().persistent_workspaces.is_empty(),
            "unexpected workspaces: {:?}",
            res.active_config().persistent_workspaces
        );
    }

    #[test]
    fn syntax_error_prevents_reload_and_reports_line_col_span() {
        let res = parse_config_str("config-version = 2\nbad = [1, 2\n", &mac_opts());
        assert!(!res.allow_reload_config());
        assert_eq!(res.errors.len(), 1);
        assert!(res.errors[0].prevent_reload);
        assert!(res.errors[0].span.is_some());
    }

    #[test]
    fn unknown_key_suggests_levenshtein_match_and_preserves_reload() {
        let toml = "config-version = 2\nacordion-padding = 12\n";
        let res = parse_config_str(toml, &mac_opts());
        assert!(res.allow_reload_config());
        assert_eq!(res.errors.len(), 1);
        assert!(
            res.errors[0]
                .message
                .contains("Did you mean 'accordion-padding'?"),
            "msg: {}",
            res.errors[0].message
        );
        assert_eq!(res.errors[0].span, Some(SourceSpan { line: 2, column: 1 }));
    }

    #[test]
    fn non_empty_table_rules_and_deprecated_keys_match_upstream() {
        let toml = r"
config-version = 2
after-login-command = []
non-empty-workspaces-root-containers-layout-on-startup = 'smart'
default-root-container-layout = 'list'
gaps = {}
exec = {}
key-mapping = {}
focus-follows-mouse = {}
[mode.main]
";
        let res = parse_config_str(toml, &mac_opts());
        assert!(res.allow_reload_config());
        assert_eq!(
            res.active_config().default_root_container_layout,
            DefaultRootLayoutConfig::Tiles
        );
        assert_eq!(res.errors.len(), 5, "errors: {:?}", res.errors);

        let bad_deprecated = r"
config-version = 2
after-login-command = ['workspace 1']
non-empty-workspaces-root-containers-layout-on-startup = 'tiles'
indent-for-nested-containers-with-the-same-orientation = true
";
        let res2 = parse_config_str(bad_deprecated, &mac_opts());
        assert_eq!(res2.errors.len(), 3, "errors: {:?}", res2.errors);
    }

    #[test]
    fn exec_env_vars_self_ref_cross_ref_pwd_homebrew_and_windows_warning() {
        // Homebrew PATH still prepended on macOS when ONLY exec.shell is set.
        let only_shell = r"
config-version = 2
[exec]
shell = ['/bin/zsh', '-c']
";
        let res = parse_config_str(only_shell, &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        assert_eq!(
            res.active_config()
                .exec
                .resolved_env
                .get("PATH")
                .map(String::as_str),
            Some("/opt/homebrew/bin:/opt/homebrew/sbin:/usr/bin:/bin")
        );
        assert_eq!(res.active_config().exec.shell, vec!["/bin/zsh", "-c"]);

        // Self-reference allowed, cross-reference to mutated var forbidden, PWD forbidden.
        let mut opts = mac_opts();
        opts.inherited_env
            .insert("FOO".to_owned(), "orig_foo".to_owned());
        opts.inherited_env
            .insert("BAR".to_owned(), "orig_bar".to_owned());
        let env_toml = r#"
config-version = 2
[exec]
inherit-env-vars = false
[exec.env-vars]
PATH = "/custom:${PATH}"
FOO = "${FOO}:extra"
BAR = "${FOO}:cross"
PWD = "/tmp"
"#;
        let res2 = parse_config_str(env_toml, &opts);
        assert_eq!(res2.errors.len(), 2, "errors: {:?}", res2.errors);
        assert_eq!(
            res2.active_config()
                .exec
                .resolved_env
                .get("PATH")
                .map(String::as_str),
            Some("/custom:/usr/bin:/bin")
        );
        assert_eq!(
            res2.active_config()
                .exec
                .resolved_env
                .get("FOO")
                .map(String::as_str),
            Some("orig_foo:extra")
        );
        // Forbidden PWD MUST NOT leak into resolved_env!
        assert!(!res2.active_config().exec.resolved_env.contains_key("PWD"));

        // Windows warning when inherit-env-vars = false omits SYSTEMROOT etc.
        let win_opts = ParseOptions {
            active_profile: TargetProfile::Windows,
            ..ParseOptions::default()
        };
        let win_res = parse_config_str(
            "config-version = 2\n[exec]\ninherit-env-vars = false\n",
            &win_opts,
        );
        assert!(win_res.errors.is_empty(), "errors: {:?}", win_res.errors);
        assert!(
            win_res
                .warnings
                .iter()
                .any(|w| w.profile == Some(TargetProfile::Windows)
                    && w.message.contains("SYSTEMROOT")),
            "warnings: {:?}",
            win_res.warnings
        );
    }

    #[test]
    fn sequential_os_overlay_unbind_modifier_aliases_and_cmd_h_swallow() {
        let toml = r"
config-version = 2
persistent-workspaces = ['1', '2']

[key-mapping.modifier-aliases]
mod = 'alt'

[gaps.inner]
horizontal = 10
vertical = 10

[gaps.outer]
top = 8

[mode.main.binding]
mod-h = 'focus left'
mod-j = 'focus down'
cmd-h = []
mod-1 = 'workspace 1'

[os.linux.key-mapping.modifier-aliases]
mod = 'super'

[os.linux.gaps.outer]
top = 24

[os.linux.mode.main]
unbind = ['cmd-h']

[os.linux.mode.main.binding]
mod-2 = 'workspace 2'

[os.linux.kde]
modal-overlay = true
";
        let res = parse_config_str(toml, &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);

        // macOS keeps cmd-h = [] grab-and-swallow and mod = alt.
        let mac = &res.profiles[&TargetProfile::MacOs];
        assert!(mac.modes["main"].bindings.contains_key("cmd-h"));
        assert_eq!(mac.modes["main"].bindings["cmd-h"].commands, Shell::Empty);
        assert!(mac.modes["main"].bindings.contains_key("alt-h"));
        assert_eq!(mac.gaps.outer_top, DynamicConfigValue::Constant(8));

        // Linux cleanly removed cmd-h BEFORE switching mod -> super (no collision!),
        // kept inner gaps = 10 while overriding outer.top = 24, and remapped mod-h -> cmd-h.
        let linux_x11 = &res.profiles[&TargetProfile::LinuxX11];
        assert!(linux_x11.modes["main"].bindings.contains_key("cmd-h"));
        assert_eq!(
            linux_x11.modes["main"].bindings["cmd-h"].description_with_key_notation,
            "mod-h"
        );
        assert_ne!(
            linux_x11.modes["main"].bindings["cmd-h"].commands,
            Shell::Empty
        );
        assert!(linux_x11.modes["main"].bindings.contains_key("cmd-2"));
        assert_eq!(
            linux_x11.gaps.inner_horizontal,
            DynamicConfigValue::Constant(10)
        );
        assert_eq!(linux_x11.gaps.outer_top, DynamicConfigValue::Constant(24));

        // KDE inherited linux + enabled modal-overlay.
        let kde = &res.profiles[&TargetProfile::LinuxKde];
        assert!(kde.linux.kde.modal_overlay);
    }

    #[test]
    fn top_level_unbind_and_overlay_config_version_are_rejected() {
        let toml = r"
config-version = 2
[mode.main]
unbind = ['alt-h']
[mode.main.binding]
alt-h = 'focus left'

[os.linux]
config-version = 1
";
        let res = parse_config_str(toml, &mac_opts());
        assert_eq!(res.errors.len(), 2, "errors: {:?}", res.errors);
        assert!(
            res.errors
                .iter()
                .any(|e| e.message.contains("only allowed inside [os.*]"))
        );
        assert!(res.errors.iter().any(|e| e.message.contains("file-global")));
    }

    #[test]
    fn dvorak_preset_does_not_double_remap_linux_logical_keys() {
        let toml = r"
config-version = 2
[key-mapping]
preset = 'dvorak'

[mode.main.binding]
alt-h = 'focus left'

[os.linux.x11.key-mapping]
use-physical-preset = true
";
        let res = parse_config_str(toml, &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);

        // macOS uses ANSI physical key: Dvorak 'h' is physical QWERTY 'j'.
        let mac = &res.profiles[&TargetProfile::MacOs];
        assert!(mac.modes["main"].bindings.contains_key("alt-j"));
        assert_eq!(
            mac.modes["main"].bindings["alt-j"].logical_key,
            Some(KeyCode::H)
        );
        assert_eq!(
            mac.modes["main"].bindings["alt-j"].ansi_physical_key,
            KeyCode::J
        );

        // Linux GNOME (default use-physical-preset = false) uses logical key 'h' -> 'alt-h'.
        let gnome = &res.profiles[&TargetProfile::LinuxGnome];
        assert!(gnome.modes["main"].bindings.contains_key("alt-h"));

        // Linux X11 opted in to use-physical-preset = true -> physical 'alt-j'.
        let x11 = &res.profiles[&TargetProfile::LinuxX11];
        assert!(x11.modes["main"].bindings.contains_key("alt-j"));
    }

    #[test]
    fn v1_persistent_workspaces_derived_independently_per_profile_after_overlay() {
        let toml = r"
[workspace-to-monitor-force-assignment]
9 = 'main'

[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'move-node-to-workspace 2'

[os.linux.mode.main]
unbind = ['alt-2']

[os.linux.mode.main.binding]
alt-3 = 'workspace 3'
";
        let res = parse_config_str(toml, &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);

        let mac_ws: Vec<&str> = res.profiles[&TargetProfile::MacOs]
            .persistent_workspaces
            .iter()
            .map(LogicalWorkspaceName::as_str)
            .collect();
        let linux_ws: Vec<&str> = res.profiles[&TargetProfile::LinuxX11]
            .persistent_workspaces
            .iter()
            .map(LogicalWorkspaceName::as_str)
            .collect();
        assert_eq!(mac_ws, vec!["1", "2", "9"]);
        assert_eq!(linux_ws, vec!["1", "3", "9"]);
    }

    #[test]
    fn flatten_and_split_cross_field_error_and_dynamic_gaps_resolution() {
        let toml = r"
config-version = 2
enable-normalization-flatten-containers = true

[gaps.outer]
top = [{ monitor.main = 12 }, { monitor.'dell.*' = 24 }, 4]

[mode.main.binding]
alt-s = 'split horizontal'
";
        let res = parse_config_str(toml, &mac_opts());
        assert!(
            res.errors
                .iter()
                .any(|e| e.message.contains("usage of 'split'")),
            "errors: {:?}",
            res.errors
        );

        let monitors = vec![
            MonitorInfo {
                id: "mon-1".to_owned(),
                name: "Built-in Retina Display".to_owned(),
                rect: Rect::new(0, 0, 1440, 900),
                work_area: Rect::new(0, 25, 1440, 875),
                scale_factor: 2.0,
                coord_space: CoordSpace::Logical,
                appkit_screen_index: None,
                tiling_height_inset: 1,
                is_primary: true,
            },
            MonitorInfo {
                id: "mon-2".to_owned(),
                name: "Dell U2723QE".to_owned(),
                rect: Rect::new(1440, 0, 2560, 1440),
                work_area: Rect::new(1440, 0, 2560, 1440),
                scale_factor: 1.0,
                coord_space: CoordSpace::Logical,
                appkit_screen_index: None,
                tiling_height_inset: 1,
                is_primary: false,
            },
        ];
        let gaps = &res.active_config().gaps;
        assert_eq!(
            gaps.outer_top.resolve_for_monitor(&monitors[0], &monitors),
            12
        );
        assert_eq!(
            gaps.outer_top.resolve_for_monitor(&monitors[1], &monitors),
            24
        );
    }

    #[test]
    fn on_window_detected_modern_legacy_os_filter_and_error_discard() {
        let toml = r#"
config-version = 2

[[on-window-detected]]
if = "test %{app-id} = 'org.mozilla.firefox' && test %{window-title} ~= 'Picture-in-Picture'"
os = ['macos', 'linux']
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.apple.finder'
os = 'macos'
check-further-callbacks = true
run = ['layout floating', 'move-node-to-workspace F']

[[on-window-detected]]
run = 'layout floating'
"#;
        let res = parse_config_str(toml, &mac_opts());
        // Entry 3 omits `if` without `check-further-callbacks = true` -> error and entry discarded.
        assert_eq!(res.errors.len(), 1, "errors: {:?}", res.errors);
        assert_eq!(
            res.profiles[&TargetProfile::MacOs].on_window_detected.len(),
            2
        );
        assert_eq!(
            res.profiles[&TargetProfile::LinuxX11]
                .on_window_detected
                .len(),
            1
        );
        assert_eq!(
            res.profiles[&TargetProfile::Windows]
                .on_window_detected
                .len(),
            0
        );
        assert!(matches!(
            res.profiles[&TargetProfile::MacOs].on_window_detected[0].matcher,
            WindowDetectedMatcher::Command(_)
        ));
        assert!(matches!(
            res.profiles[&TargetProfile::MacOs].on_window_detected[1].matcher,
            WindowDetectedMatcher::Legacy(_)
        ));
    }

    #[test]
    fn snapshot_cross_platform_five_profile_synthesis() {
        let toml = r"
config-version = 2
persistent-workspaces = ['1', '2', '3']
accordion-padding = 24
focus-follows-mouse.enabled = true

[ipc]
require-session-token = true

[key-mapping]
preset = 'colemak'
[key-mapping.modifier-aliases]
mod = 'alt'

[gaps.inner]
horizontal = 8
vertical = 8
[gaps.outer]
top = 10

[mode.main.binding]
mod-h = 'focus left'
mod-j = 'focus down'
cmd-h = []
mod-1 = 'workspace 1'

[os.linux.key-mapping.modifier-aliases]
mod = 'super'
[os.linux.gaps.outer]
top = 28
[os.linux.mode.main]
unbind = ['cmd-h']
[os.linux.mode.main.binding]
mod-2 = 'workspace 2'

[os.linux.kde]
modal-overlay = true

[os.windows]
hide-strategy = 'cloak'
hotkey-backend = 'low-level-hook'
mask-key-vk = 232
";
        let res = parse_config_str(toml, &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);

        let summary: BTreeMap<&str, serde_json::Value> = TargetProfile::ALL
            .into_iter()
            .map(|p| {
                let c = &res.profiles[&p];
                let bindings: BTreeMap<&str, (&str, Option<&str>, &str)> = c.modes["main"]
                    .bindings
                    .iter()
                    .map(|(k, b)| {
                        (
                            k.as_str(),
                            (
                                b.description_with_key_notation.as_str(),
                                b.logical_key.map(KeyCode::as_str),
                                b.ansi_physical_key.as_str(),
                            ),
                        )
                    })
                    .collect();
                (
                    p.as_str(),
                    serde_json::json!({
                        "require_session_token": c.ipc.require_session_token,
                        "outer_top": c.gaps.outer_top,
                        "inner_horizontal": c.gaps.inner_horizontal,
                        "exec_shell": c.exec.shell,
                        "kde_modal_overlay": c.linux.kde.modal_overlay,
                        "windows_mask_vk": c.windows.mask_key_vk,
                        "bindings": bindings,
                    }),
                )
            })
            .collect();

        insta::assert_json_snapshot!("five_profile_synthesis", summary);
    }

    #[test]
    fn snapshot_diagnostics_formatting() {
        let toml = r"
config-version = 2
acordion-padding = 12
[mode.main]
unbind = ['alt-h']
[mode.main.binding]
alt-h = 'focus left'
alt-bad = 'focus sideways'
";
        let res = parse_config_str(toml, &mac_opts());
        let formatted: Vec<String> = res
            .errors
            .iter()
            .map(ConfigDiagnostic::format_upstream)
            .collect();
        insta::assert_json_snapshot!("config_diagnostics_formatting", formatted);
        assert!(res.allow_reload_config());
        assert!(!matches!(
            res.active_config().after_startup_command,
            Shell::Cmd(CmdArgs::Split { .. })
        ));
    }

    #[test]
    fn fuzz_smoke_hostile_toml_inputs_never_panic() {
        let hostile = [
            "",
            "\0\0\0",
            "[[[[[[",
            "config-version = 999999999999999999",
            "accordion-padding = 999999999999999999",
            "[gaps.outer]\ntop = [{ monitor.'[' = 1 }, 0]\n",
            "[mode.main.binding]\n'---' = ''\n'alt-' = 'focus left'\n'-h' = 'focus right'\n",
            "[os.linux.mode.main]\nunbind = ['*', 'nonexistent-key', 'bad---']\nbinding = {}\n",
            "[os.windows]\nhide-strategy = 'bogus'\nhotkey-backend = 'bogus'\nmask-key-vk = 999\n",
            "[[on-window-detected]]\nif = \"test %{window-title} ~= '['\"\nrun = ['exec-and-forget echo hi']\n",
            "[exec.env-vars]\nA = '${UNCLOSED'\nB = '$$'\nPWD = '/'\n",
        ];
        let opts = mac_opts();
        for input in hostile {
            let res = parse_config_str(input, &opts);
            assert_eq!(res.profiles.len(), TargetProfile::ALL.len());
        }
    }

    #[test]
    fn overlay_exec_env_merges_and_invalid_overlay_does_not_clobber_base() {
        let toml = r"
config-version = 2
on-focused-monitor-changed = ['move-mouse monitor-lazy-center']

[gaps.outer]
top = 12

[exec.env-vars]
EDITOR = 'nvim'
SHARED = 'base'

[os.linux.exec.env-vars]
BROWSER = 'firefox'
SHARED = 'linux'

[os.linux.gaps.outer]
top = 'not-an-int'

[os.linux]
on-focused-monitor-changed = 'bogus-cmd'
";
        let res = parse_config_str(toml, &mac_opts());
        let linux = &res.profiles[&TargetProfile::LinuxX11];
        // Base EDITOR preserved while overlay added BROWSER and overrode SHARED.
        assert_eq!(
            linux.exec.resolved_env.get("EDITOR").map(String::as_str),
            Some("nvim")
        );
        assert_eq!(
            linux.exec.resolved_env.get("BROWSER").map(String::as_str),
            Some("firefox")
        );
        assert_eq!(
            linux.exec.resolved_env.get("SHARED").map(String::as_str),
            Some("linux")
        );
        // Invalid overlay fields MUST NOT clobber valid base gaps or hooks.
        assert_eq!(linux.gaps.outer_top, DynamicConfigValue::Constant(12));
        assert_ne!(linux.on_focused_monitor_changed, Shell::Empty);
    }

    #[test]
    fn unbind_cmd_h_plus_mod_super_switch_plus_override_mod_h_has_zero_warnings() {
        let toml = r"
config-version = 2
[key-mapping.modifier-aliases]
mod = 'alt'
[mode.main.binding]
mod-h = 'focus left'
cmd-h = []

[os.linux.key-mapping.modifier-aliases]
mod = 'super'
[os.linux.mode.main]
unbind = ['cmd-h']
[os.linux.mode.main.binding]
mod-h = 'focus --boundaries all-monitors-outer-frame left'
";
        let linux_opts = ParseOptions {
            active_profile: TargetProfile::LinuxX11,
            ..mac_opts()
        };
        let res = parse_config_str(toml, &linux_opts);
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        let x11 = &res.profiles[&TargetProfile::LinuxX11];
        assert!(x11.modes["main"].bindings.contains_key("cmd-h"));
        assert_eq!(
            x11.modes["main"].bindings["cmd-h"].description_with_key_notation,
            "mod-h"
        );
    }

    #[test]
    fn experimental_native_tabs_retains_startup_value_and_four_layer_linux_chain_works() {
        let toml = r"
config-version = 2
experimental-native-tabs = true
[gaps.outer]
top = 4
[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'

[os.linux.gaps.outer]
top = 8
[os.linux.wayland.gaps.outer]
top = 16
[os.linux.gnome.mode.main]
unbind = '*'
[os.linux.gnome.mode.main.binding]
super-1 = 'workspace 1'
[os.linux.kde.mode.main]
binding = {}
[[on-window-detected]]
if = 'true'
run = 'move-mouse window-force-center'
";
        let mut opts = mac_opts();
        opts.running_experimental_native_tabs = Some(false);
        let res = parse_config_str(toml, &opts);
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        // Startup value `false` MUST be retained despite config requesting `true`.
        assert!(!res.active_config().experimental_native_tabs);
        assert!(
            res.warnings
                .iter()
                .any(|w| w.backtrace == "experimental-native-tabs")
        );
        // 4-layer Linux chain: base(4) -> linux(8) -> wayland(16), GNOME wiped via `unbind = '*'`.
        assert_eq!(
            res.profiles[&TargetProfile::LinuxX11].gaps.outer_top,
            DynamicConfigValue::Constant(8)
        );
        assert_eq!(
            res.profiles[&TargetProfile::LinuxGnome].gaps.outer_top,
            DynamicConfigValue::Constant(16)
        );
        assert_eq!(
            res.profiles[&TargetProfile::LinuxGnome].modes["main"]
                .bindings
                .len(),
            1
        );
        // KDE empty overlay `binding = {}` warning AND `on-window-detected` `move-mouse` warning.
        assert!(
            res.warnings
                .iter()
                .any(|w| w.profile == Some(TargetProfile::LinuxKde)
                    && w.message.contains("binding = {}"))
        );
        assert!(
            res.warnings
                .iter()
                .any(|w| w.profile == Some(TargetProfile::LinuxKde)
                    && w.message.contains("POINTER_WARP"))
        );
    }

    #[test]
    fn monitor_secondary_fallback_mirrored_ids_and_empty_monitor_desc_rejected() {
        // Two monitors with neither `is_primary == true` and identical `(0, 0)` mirrored coords!
        let monitors = vec![
            MonitorInfo {
                id: "disp-a".to_owned(),
                name: "Display A".to_owned(),
                is_primary: false,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 0, 1920, 1080),
                coord_space: CoordSpace::Logical,
                scale_factor: 1.0,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            },
            MonitorInfo {
                id: "disp-b".to_owned(),
                name: "Display B".to_owned(),
                is_primary: false,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 0, 1920, 1080),
                coord_space: CoordSpace::Logical,
                scale_factor: 1.0,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            },
        ];
        let main = resolve_monitor_description(&aero_cli_args::MonitorDescription::Main, &monitors);
        let secondary =
            resolve_monitor_description(&aero_cli_args::MonitorDescription::Secondary, &monitors);
        assert_eq!(main.map(|m| m.id.as_str()), Some("disp-a"));
        assert_eq!(secondary.map(|m| m.id.as_str()), Some("disp-b"));

        let dyn_gap = DynamicConfigValue::PerMonitor {
            rules: vec![PerMonitorValue::new(
                aero_cli_args::MonitorDescription::Main,
                20,
            )],
            default: 5,
        };
        assert_eq!(dyn_gap.resolve_for_monitor(&monitors[0], &monitors), 20);
        assert_eq!(dyn_gap.resolve_for_monitor(&monitors[1], &monitors), 5);

        // Empty monitor description rejected in both workspace force-assignment and gaps.
        let bad = r"
config-version = 2
[workspace-to-monitor-force-assignment]
w7 = ['', 'main']
[gaps.outer]
top = [{ monitor.'' = 10 }, 0]
";
        let res = parse_config_str(bad, &mac_opts());
        assert_eq!(res.errors.len(), 2, "errors: {:?}", res.errors);
    }

    #[test]
    fn upstream_i3_like_example_and_large_unknown_key_stress_stay_fast() {
        let i3_toml = r#"
config-version = 2
persistent-workspaces = []
enable-normalization-flatten-containers = false
enable-normalization-opposite-orientation-for-nested-containers = false
on-focused-monitor-changed = ['move-mouse monitor-lazy-center']

[mode.main.binding]
alt-enter = '''exec-and-forget osascript -e 'tell application "Terminal" to activate' '''
alt-j = 'focus --wrap-around left'
alt-h = 'split horizontal'
alt-v = 'split vertical'
alt-f = 'fullscreen'
alt-s = 'layout v_accordion'
alt-w = 'layout h_accordion'
alt-e = 'layout tiles horizontal vertical'
alt-shift-space = 'layout floating tiling'
alt-r = 'mode resize'

[mode.resize.binding]
h = 'resize width -50'
j = 'resize height +50'
enter = 'mode main'
esc = 'mode main'
"#;
        let res = parse_config_str(i3_toml, &mac_opts());
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);

        // H5: 2000 unknown keys + one huge 10_000-byte unknown key must complete quickly in O(N log N).
        let mut stress = String::from("config-version = 2\n");
        for i in 0..2000 {
            let _ = writeln!(stress, "unknown_key_{i} = {i}");
        }
        stress.push_str(&"x".repeat(10_000));
        stress.push_str(" = 1\n");
        let stress_res = parse_config_str(&stress, &mac_opts());
        assert_eq!(stress_res.errors.len(), 2001);
    }

    #[test]
    fn new_window_placement_defaults_to_focused_and_supports_root_override() {
        let default_res = parse_config_str("config-version = 2\n", &mac_opts());
        assert_eq!(default_res.errors, [] as [ConfigDiagnostic; 0]);
        assert_eq!(
            default_res.active_config().new_window_placement,
            NewWindowPlacementConfig::Focused
        );

        let root_res = parse_config_str(
            "config-version = 2\nnew-window-placement = 'root'\n",
            &mac_opts(),
        );
        assert_eq!(root_res.errors, [] as [ConfigDiagnostic; 0]);
        assert_eq!(
            root_res.active_config().new_window_placement,
            NewWindowPlacementConfig::Root
        );

        let overlay_res = parse_config_str(
            "config-version = 2\n[os.macos]\nnew-window-placement = 'root'\n",
            &mac_opts(),
        );
        assert_eq!(overlay_res.errors, [] as [ConfigDiagnostic; 0]);
        assert_eq!(
            overlay_res.active_config().new_window_placement,
            NewWindowPlacementConfig::Root
        );

        let invalid_res = parse_config_str(
            "config-version = 2\nnew-window-placement = 'nope'\n",
            &mac_opts(),
        );
        assert_eq!(invalid_res.errors.len(), 1);
    }

    #[test]
    fn default_accordion_orientation_defaults_to_auto_and_validates_values() {
        let default_res = parse_config_str("config-version = 2\n", &mac_opts());
        assert_eq!(default_res.errors, [] as [ConfigDiagnostic; 0]);
        assert_eq!(
            default_res.active_config().default_accordion_orientation,
            DefaultAccordionOrientationConfig::Auto
        );

        for (raw, expected) in [
            ("auto", DefaultAccordionOrientationConfig::Auto),
            ("horizontal", DefaultAccordionOrientationConfig::Horizontal),
            ("vertical", DefaultAccordionOrientationConfig::Vertical),
            ("inherit", DefaultAccordionOrientationConfig::Inherit),
        ] {
            let res = parse_config_str(
                &format!("config-version = 2\ndefault-accordion-orientation = '{raw}'\n"),
                &mac_opts(),
            );
            assert_eq!(res.errors, [] as [ConfigDiagnostic; 0]);
            assert_eq!(res.active_config().default_accordion_orientation, expected);
        }

        let overlay = parse_config_str(
            "config-version = 2\n[os.macos]\ndefault-accordion-orientation = 'vertical'\n",
            &mac_opts(),
        );
        assert_eq!(overlay.errors, [] as [ConfigDiagnostic; 0]);
        assert_eq!(
            overlay.active_config().default_accordion_orientation,
            DefaultAccordionOrientationConfig::Vertical
        );

        let bad = parse_config_str(
            "config-version = 2\ndefault-accordion-orientation = 'diagonal'\n",
            &mac_opts(),
        );
        assert_eq!(bad.errors.len(), 1);
    }

    #[test]
    fn simple_app_launch_shell_accepts_simple_and_rejects_compound_or_flagged() {
        let parse_run = |raw: &str| {
            let res = parse_config_str(
                &format!(
                    "config-version = 2\n[[on-window-detected]]\nif.app-id = 'com.example.App'\nrun = {raw}\n"
                ),
                &mac_opts(),
            );
            assert!(res.errors.is_empty(), "errors for {raw}: {:?}", res.errors);
            res.active_config().on_window_detected[0].run.clone()
        };

        let ws = |name: &str| {
            LogicalWorkspaceName::parse(name).unwrap_or_else(|e| panic!("workspace {name}: {e}"))
        };

        // Accepted: single layout floating, single move-node-to-workspace, and Seq combining both.
        assert_eq!(
            simple_app_launch_shell(&parse_run("'layout floating'")),
            Some(AppLaunchRule {
                floating: true,
                workspace: None,
            })
        );
        assert_eq!(
            simple_app_launch_shell(&parse_run("'move-node-to-workspace 2'")),
            Some(AppLaunchRule {
                floating: false,
                workspace: Some(ws("2")),
            })
        );
        assert_eq!(
            simple_app_launch_shell(&parse_run(
                "['layout floating', 'move-node-to-workspace S']"
            )),
            Some(AppLaunchRule {
                floating: true,
                workspace: Some(ws("S")),
            })
        );

        // Rejected: empty shell.
        assert_eq!(simple_app_launch_shell(&Shell::Empty), None);

        // Rejected: compound Pipe / And / Or shells.
        let float_cmd = parse_run("'layout floating'");
        let move_cmd = parse_run("'move-node-to-workspace 2'");
        assert_eq!(
            simple_app_launch_shell(&Shell::Pipe(vec![float_cmd.clone(), move_cmd.clone()])),
            None
        );
        assert_eq!(
            simple_app_launch_shell(&Shell::And(vec![float_cmd.clone(), move_cmd.clone()])),
            None
        );
        assert_eq!(
            simple_app_launch_shell(&Shell::Or(vec![float_cmd, move_cmd])),
            None
        );

        // Rejected: flags on move-node-to-workspace or layout.
        for rejected in [
            "'move-node-to-workspace --focus-follows-window 2'",
            "'move-node-to-workspace --fail-if-noop 2'",
            "'layout floating --for-next-detected-window'",
            "'layout floating --fail-if-noop'",
            "'layout tiling'",
            "'layout floating tiling'",
            "'layout floating && move-node-to-workspace 2'",
            "'layout floating || move-node-to-workspace 2'",
            "'layout floating | move-node-to-workspace 2'",
        ] {
            assert_eq!(
                simple_app_launch_shell(&parse_run(rejected)),
                None,
                "expected {rejected} to be rejected"
            );
        }
    }

    #[test]
    fn simple_window_launch_matches_only_exact_anchored_literal_placement() {
        for (pattern, extra, run, matches) in [
            ("^Friends List$", "", "'layout tiling'", true),
            ("^Friends List$", "", "'layout floating'", true),
            ("^Friends List$", "", "'move-node-to-workspace M'", true),
            (
                "^Friends List$",
                "check-further-callbacks = true",
                "['layout floating', 'move-node-to-workspace M']",
                true,
            ),
            ("Friends List", "", "'layout floating'", false),
            ("^Friends List", "", "'layout floating'", false),
            ("^Friends.*$", "", "'layout floating'", false),
            ("^Friends List$", "os = 'macos'", "'layout floating'", false),
            (
                "^Friends List$",
                "if.workspace = 'M'",
                "'layout floating'",
                false,
            ),
            (
                "^Friends List$",
                "if.app-name-regex-substring = 'Steam'",
                "'layout floating'",
                false,
            ),
            (
                "^Friends List$",
                "if.during-aerospace-startup = false",
                "'layout floating'",
                false,
            ),
            (
                "^Friends List$",
                "",
                "'layout tiling --fail-if-noop'",
                false,
            ),
            ("^Friends List$", "", "'layout floating && close'", false),
        ] {
            let parsed = parse_config_str(
                &format!(
                    "config-version = 2\n[[on-window-detected]]\nif.app-id = 'Steam'\nif.window-title-regex-substring = '{pattern}'\n{extra}\nrun = {run}"
                ),
                &mac_opts(),
            );
            assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
            let callback = &parsed.active_config().on_window_detected[0];
            assert_eq!(
                callback.simple_window_launch_matches("Steam", "Friends List"),
                matches,
                "{pattern} {extra} {run}"
            );
            assert!(!callback.simple_window_launch_matches("steam", "Friends List"));
            assert!(!callback.simple_window_launch_matches("Steam", "friends list"));
            assert!(!callback.simple_window_launch_matches("Steam", "Friends.*"));
        }
        let parsed = parse_config_str(
            r"config-version = 2
[[on-window-detected]]
if.app-id = 'Steam'
if.window-title-regex-substring = '^Friends \(1\)\.$'
run = 'layout floating'
[[on-window-detected]]
if.app-id = 'Steam'
if.window-title-regex-substring = '^$'
run = 'layout floating'
",
            &mac_opts(),
        );
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let callbacks = &parsed.active_config().on_window_detected;
        assert!(callbacks[0].simple_window_launch_matches("Steam", "Friends (1)."));
        assert!(!callbacks[1].simple_window_launch_matches("Steam", ""));
    }

    #[test]
    fn simple_window_launch_matches_literal_punctuation_not_regex_syntax() {
        for (pattern, title, expected) in [
            ("^Steam - Chat$", "Steam - Chat", true),
            (r"^Steam \- Chat$", "Steam - Chat", true),
            (r"^#1 & ~2 - Chat\.exe$", "#1 & ~2 - Chat.exe", true),
            (r"^Chat\\-1$", r"Chat\-1", true),
            ("^Steam.Chat$", "Steam.Chat", false),
            ("^Steam|Chat$", "Steam|Chat", false),
            ("^Steam [Chat]$", "Steam [Chat]", false),
            (r"^Steam \d$", "Steam d", false),
            (r"^Steam\<$", "Steam<", false),
            (r"^Steam\$", "Steam", false),
        ] {
            let parsed = parse_config_str(
                &format!(
                    "config-version = 2\n[[on-window-detected]]\nif.app-id = 'Steam'\nif.window-title-regex-substring = '{pattern}'\nrun = 'layout floating'"
                ),
                &mac_opts(),
            );
            assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
            assert_eq!(
                parsed.active_config().on_window_detected[0]
                    .simple_window_launch_matches("Steam", title),
                expected,
                "{pattern} for {title}"
            );
        }
    }

    #[test]
    fn simple_app_launch_rule_checks_matchers_os_filter_and_app_id() {
        let ws = |name: &str| {
            LogicalWorkspaceName::parse(name).unwrap_or_else(|e| panic!("workspace {name}: {e}"))
        };
        let parsed = parse_config_str(
            r"
config-version = 2

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
run = ['layout floating', 'move-node-to-workspace 2']

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
if.window-title-regex-substring = 'Quick Add'
run = 'move-node-to-workspace Q'

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
os = ['macos']
run = 'layout floating'

[[on-window-detected]]
if = 'true'
run = 'move-node-to-workspace 5'
",
            &mac_opts(),
        );
        assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
        let cbs = &parsed.active_config().on_window_detected;
        assert_eq!(cbs.len(), 4);

        // 0: simple if.app-id-only rule accepted.
        assert!(!cbs[0].simple_window_launch_matches("com.todoist.mac.Todoist", "Quick Add"));
        assert_eq!(
            cbs[0].simple_app_launch_rule(),
            Some((
                "com.todoist.mac.Todoist",
                AppLaunchRule {
                    floating: true,
                    workspace: Some(ws("2")),
                }
            ))
        );
        // 1: title regex rejected.
        assert_eq!(cbs[1].simple_app_launch_rule(), None);
        // 2: non-empty os_filter rejected.
        assert_eq!(cbs[2].simple_app_launch_rule(), None);
        // 3: modern command matcher rejected.
        assert_eq!(cbs[3].simple_app_launch_rule(), None);

        // Blank and control-character app_ids are rejected.
        for bad_id in ["", "   ", "com.example\nApp", "com.example\tApp"] {
            let cb = WindowDetectedCallback {
                matcher: WindowDetectedMatcher::Legacy(LegacyWindowMatcher {
                    app_id: Some(bad_id.to_owned()),
                    workspace: None,
                    app_name_regex_substring: None,
                    window_title_regex_substring: None,
                    during_aerospace_startup: None,
                }),
                check_further_callbacks: false,
                run: cbs[0].run.clone(),
                os_filter: Vec::new(),
            };
            assert_eq!(
                cb.simple_app_launch_rule(),
                None,
                "expected app_id {bad_id:?} to be rejected"
            );
        }
    }

    #[test]
    fn effective_app_launch_rule_prefers_app_launch_and_respects_callback_barriers() {
        let ws = |name: &str| {
            LogicalWorkspaceName::parse(name).unwrap_or_else(|e| panic!("workspace {name}: {e}"))
        };
        let parsed = parse_config_str(
            r"
config-version = 2

[app-launch.'com.override.App']
floating = true
workspace = '2'

[[on-window-detected]]
if.app-id = 'com.override.App'
run = 'move-node-to-workspace S'

[[on-window-detected]]
if.app-id = 'com.combined.App'
check-further-callbacks = true
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.combined.App'
run = 'move-node-to-workspace C'

[[on-window-detected]]
if.app-id = 'com.combined.App'
run = 'move-node-to-workspace IGNORED'

[[on-window-detected]]
if = 'true'
run = 'move-node-to-workspace 9'

[[on-window-detected]]
if.app-id = 'com.blocked.App'
run = 'layout floating'
",
            &mac_opts(),
        );
        assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
        let cfg = parsed.active_config();

        // Explicit [app-launch] wins over simple [[on-window-detected]].
        assert_eq!(
            cfg.effective_app_launch_rule("com.override.App"),
            Some(AppLaunchRule {
                floating: true,
                workspace: Some(ws("2")),
            })
        );

        // Unmigrated simple callbacks combine when check-further-callbacks = true
        // and stop when check-further-callbacks = false.
        assert_eq!(
            cfg.effective_app_launch_rule("com.combined.App"),
            Some(AppLaunchRule {
                floating: true,
                workspace: Some(ws("C")),
            })
        );

        // Preceding catch-all callback with check-further-callbacks = false acts as a barrier.
        assert_eq!(cfg.effective_app_launch_rule("com.blocked.App"), None);
        assert_eq!(cfg.effective_app_launch_rule("com.unknown.App"), None);
    }

    #[test]
    fn default_config_includes_floating_toggle_and_join_with_main_bindings() {
        use aero_cli_args::{DirectionArg, LayoutDescription};

        let config = default_config(&mac_opts());
        assert!(config.errors.is_empty(), "{:?}", config.errors);
        for profile in TargetProfile::ALL {
            let main = &config.profiles[&profile].modes["main"];
            assert_eq!(
                main.bindings["alt-shift-slash"].commands,
                Shell::Cmd(CmdArgs::Layout {
                    toggle_between: vec![LayoutDescription::Floating, LayoutDescription::Tiling],
                    window_id: None,
                    workspace: None,
                    root: false,
                    fail_if_noop: false,
                    for_next_detected_window: false,
                }),
                "{profile:?} alt-shift-slash"
            );
            for (key, direction) in [
                ("alt-ctrl-shift-h", DirectionArg::Left),
                ("alt-ctrl-shift-j", DirectionArg::Down),
                ("alt-ctrl-shift-k", DirectionArg::Up),
                ("alt-ctrl-shift-l", DirectionArg::Right),
            ] {
                assert_eq!(
                    main.bindings[key].commands,
                    Shell::Cmd(CmdArgs::JoinWith {
                        direction,
                        window_id: None,
                    }),
                    "{profile:?} {key}"
                );
            }
        }
    }

    #[test]
    fn merge_defaults_inherits_defaults_overrides_and_clears_with_empty_string() {
        let mut opts = mac_opts();
        opts.merge_defaults = true;

        // Minimal native aerogrid.toml with only [app-launch] inherits v2 + all defaults cleanly.
        let minimal = parse_config_str(
            r#"
[app-launch."com.mitchellh.ghostty"]
workspace = "C"
"#,
            &opts,
        );
        assert!(minimal.errors.is_empty(), "errors: {:?}", minimal.errors);
        assert!(
            minimal.warnings.is_empty(),
            "warnings: {:?}",
            minimal.warnings
        );
        let mac = minimal.active_config();
        assert_eq!(mac.version, ConfigVersion::V2);
        assert_eq!(mac.persistent_workspaces.len(), 31);
        assert!(mac.modes["main"].bindings.contains_key("alt-shift-slash"));
        assert!(mac.modes["main"].bindings.contains_key("alt-ctrl-shift-h"));
        assert!(mac.modes["service"].bindings.contains_key("f"));
        assert_eq!(
            mac.exec.resolved_env.get("PATH").map(String::as_str),
            Some("/opt/homebrew/bin:/opt/homebrew/sbin:/usr/bin:/bin")
        );
        assert!(
            !minimal.profiles[&TargetProfile::Windows].modes["main"]
                .bindings
                .contains_key("alt-tab")
        );
        assert_eq!(
            minimal.profiles[&TargetProfile::LinuxKde]
                .on_focused_monitor_changed
                .flatten()
                .len(),
            0
        );

        // Override, clear with exact "", and preserve [] / " " / [""] as Shell::Empty.
        let customized = parse_config_str(
            r#"
[mode.main.binding]
alt-shift-slash = 'fullscreen'
alt-ctrl-shift-h = ''
alt-tab = ""
cmd-h = []
cmd-j = " "
cmd-k = [""]
"#,
            &opts,
        );
        assert!(
            customized.errors.is_empty(),
            "errors: {:?}",
            customized.errors
        );
        assert!(
            customized.warnings.is_empty(),
            "warnings: {:?}",
            customized.warnings
        );
        let main = &customized.active_config().modes["main"];
        assert!(matches!(
            main.bindings["alt-shift-slash"].commands,
            Shell::Cmd(CmdArgs::Fullscreen { .. })
        ));
        assert!(!main.bindings.contains_key("alt-ctrl-shift-h"));
        assert!(!main.bindings.contains_key("alt-tab"));
        assert!(main.bindings.contains_key("alt-ctrl-shift-j"));
        assert_eq!(main.bindings["cmd-h"].commands, Shell::Empty);
        assert_eq!(main.bindings["cmd-j"].commands, Shell::Empty);
        assert_eq!(main.bindings["cmd-k"].commands, Shell::Empty);
    }

    #[test]
    fn merge_defaults_edge_cases_v1_empty_table_invalid_clear_and_redeclaration() {
        let mut opts = mac_opts();
        opts.merge_defaults = true;

        // Explicit config-version = 1 must NOT fail on inherited default persistent-workspaces.
        let v1 = parse_config_str("config-version = 1\n", &opts);
        assert!(v1.errors.is_empty(), "errors: {:?}", v1.errors);
        assert_eq!(v1.active_config().version, ConfigVersion::V1);
        assert!(
            v1.warnings
                .iter()
                .any(|w| w.message.contains("config-version = 1"))
        );

        // Top-level mode.main.binding = {} leaves defaults intact without an [os.*] warning.
        let empty_tbl = parse_config_str("[mode.main]\nbinding = {}\n", &opts);
        assert!(empty_tbl.errors.is_empty(), "{:?}", empty_tbl.errors);
        assert!(empty_tbl.warnings.is_empty(), "{:?}", empty_tbl.warnings);
        assert!(
            empty_tbl.active_config().modes["main"]
                .bindings
                .contains_key("alt-shift-slash")
        );

        // Invalid key syntax on "" clear errors.
        let bad_key = parse_config_str("[mode.main.binding]\nbogus-key = ''\n", &opts);
        assert_ne!(
            bad_key.errors.len(),
            0,
            "expected invalid key error for bogus-key = ''"
        );

        // Same-layer clear + bind collision via modifier-aliases errors even when keymap changed.
        let collision = parse_config_str(
            r#"
[key-mapping.modifier-aliases]
mod = 'alt'

[mode.main.binding]
alt-h = ""
mod-h = 'focus up'
"#,
            &opts,
        );
        assert!(
            collision
                .errors
                .iter()
                .any(|e| e.message.contains("Binding redeclaration")),
            "expected redeclaration error, got: {:?}",
            collision.errors
        );

        // Dvorak preset re-resolves surviving defaults without leaking default spans on collision.
        let dvorak = parse_config_str("[key-mapping]\npreset = 'dvorak'\n", &opts);
        assert!(dvorak.errors.is_empty(), "{:?}", dvorak.errors);
        assert!(
            dvorak.active_config().modes["main"]
                .bindings
                .contains_key("alt-shift-z")
        );

        // Clearing `alt-q = ""` while remapping `q = 'w'` must remove only `alt-q` (workspace Q),
        // never double-removing `alt-w` (workspace W).
        let remap_clear = parse_config_str(
            r#"
[key-mapping.key-notation-to-key-code]
q = 'w'

[mode.main.binding]
alt-q = ""
alt-shift-q = ""
"#,
            &opts,
        );
        assert!(remap_clear.errors.is_empty(), "{:?}", remap_clear.errors);
        let main = &remap_clear.active_config().modes["main"];
        assert!(
            main.bindings.contains_key("alt-w"),
            "alt-w (workspace W) must survive when alt-q is cleared with q = 'w'"
        );
    }

    #[test]
    fn should_merge_defaults_for_paths_distinguishes_native_and_legacy_configs() {
        use std::path::Path;

        assert!(!should_merge_defaults_for_paths(None, None));
        assert!(!should_merge_defaults_for_paths(
            Some(Path::new("/home/u/.aerospace.toml")),
            None
        ));
        assert!(!should_merge_defaults_for_paths(
            Some(Path::new("/home/u/.config/aerospace/aerospace.toml")),
            None
        ));
        assert!(!should_merge_defaults_for_paths(
            Some(Path::new("/home/u/.aerogrid.toml")),
            Some(Path::new("/home/u/dotfiles/aerospace.toml"))
        ));
        assert!(should_merge_defaults_for_paths(
            Some(Path::new("/home/u/.aerogrid.toml")),
            Some(Path::new("/home/u/.aerogrid.toml"))
        ));
        assert!(should_merge_defaults_for_paths(
            Some(Path::new("/home/u/.config/aerogrid/aerogrid.toml")),
            None
        ));
    }
}
