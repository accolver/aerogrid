use super::{
    AUTOSAVE_GUI_DEBOUNCE, AUTOSAVE_RAW_DEBOUNCE, Result, Settings, Snapshot, TargetProfile, io,
    parse_options, preferences,
};
use aero_cli_args::LogicalWorkspaceName;
use aero_config::{ConfigVersion, parse_config_str};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::time::Instant;
use toml_edit::DocumentMut;

fn ws_set(list: &[LogicalWorkspaceName]) -> BTreeSet<LogicalWorkspaceName> {
    list.iter().cloned().collect()
}

fn snapshot_for(path: std::path::PathBuf, profile: TargetProfile) -> Snapshot {
    Snapshot {
        profile,
        path: Some(path),
        explicit: true,
        native_tabs: false,
        workspaces: Vec::new(),
        monitors: Vec::new(),
        apps: Vec::new(),
        focus_app: None,
        open_app_rules: false,
    }
}

#[test]
fn legacy_overlay_edits_require_migration_even_without_app_rules() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerospace.toml");
    let original = "config-version = 2\n";
    io(fs::write(&path, original))?;
    #[cfg(unix)]
    let selected = {
        let link = dir.path().join(".aerogrid.toml");
        io(std::os::unix::fs::symlink(&path, &link))?;
        link
    };
    #[cfg(not(unix))]
    let selected = path.clone();
    let snapshot = snapshot_for(selected, TargetProfile::LinuxX11);
    for edit in [
        "[os.linux]\nauto-reload-config = true",
        "[os.linux.mode.main.binding]\nalt-m = 'workspace M'",
    ] {
        let mut editor = Settings::open(snapshot.clone(), None)?;
        editor.raw = Some(format!("{original}{edit}\n"));
        editor.save(false)?;
        assert!(editor.is_confirm_copy());
        assert!(
            editor.save(true).is_err(),
            "explicit legacy path must be switched by the user"
        );
        assert_eq!(io(fs::read_to_string(&path))?, original);
    }
    Ok(())
}

#[test]
fn save_quietly_migrates_v1_aerogrid_config_to_v2_and_preserves_workspaces() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    let original = "\
# header comment
config-version = 1 # keep me
after-login-command = []
default-root-container-layout = 'accordion'

[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
alt-0 = 'workspace 10'
alt-m = 'workspace M'
";
    io(fs::write(&path, original))?;
    let snapshot = snapshot_for(path.clone(), TargetProfile::MacOs);
    let mut editor = Settings::open(snapshot.clone(), None)?;
    editor.raw = Some(original.replace("'accordion'", "'tiles'"));
    editor.save(false)?;

    assert!(
        editor.error.is_none(),
        "unexpected warning/error: {:?}",
        editor.error
    );
    assert!(
        !editor.dirty(),
        "Edit TOML tab must stay clean after migration"
    );
    let saved = io(fs::read_to_string(&path))?;
    assert!(saved.contains("config-version = 2 # keep me"), "{saved}");
    assert!(saved.contains("# header comment"), "{saved}");
    assert!(saved.contains("after-login-command = []"), "{saved}");

    let parsed = parse_config_str(&saved, &parse_options(&snapshot));
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.active_config().version, ConfigVersion::V2);
    let names: Vec<&str> = parsed
        .active_config()
        .persistent_workspaces
        .iter()
        .map(LogicalWorkspaceName::as_str)
        .collect();
    assert!(
        names.contains(&"10"),
        "expected custom workspace 10: {names:?}"
    );
    assert!(names.contains(&"M"), "expected workspace M: {names:?}");
    assert_eq!(names.len(), 32, "expected 31 defaults + 10: {names:?}");
    Ok(())
}

#[test]
fn v1_migration_omits_empty_persistent_workspaces_and_handles_table_first_configs() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerospace.toml");
    io(fs::write(&path, "[gaps]\ninner.horizontal = 4\n"))?;
    let snapshot = snapshot_for(path.clone(), TargetProfile::MacOs);
    let opts = parse_options(&snapshot);
    let raw = io(fs::read_to_string(&path))?;
    let before = parse_config_str(&raw, &opts);
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    assert!(preferences::migrate_v1_to_v2(&mut doc, &before, &opts));
    let saved = doc.to_string();
    assert!(!saved.contains("persistent-workspaces"), "{saved}");
    let parsed = parse_config_str(&saved, &opts);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.active_config().version, ConfigVersion::V2);
    assert_eq!(
        parsed.active_config().persistent_workspaces,
        Vec::<LogicalWorkspaceName>::new()
    );
    Ok(())
}

#[test]
fn v1_migration_dvorak_preset_does_not_fabricate_os_overlays() -> Result<()> {
    let raw = "\
[key-mapping]
preset = 'dvorak'

[mode.main.binding]
alt-s = 'workspace S'
alt-d = 'workspace D'
";
    let snapshot = snapshot_for(
        std::path::PathBuf::from(".aerospace.toml"),
        TargetProfile::MacOs,
    );
    let opts = parse_options(&snapshot);
    let parsed = parse_config_str(raw, &opts);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    assert!(preferences::migrate_v1_to_v2(&mut doc, &parsed, &opts));
    let migrated = doc.to_string();
    assert!(
        !migrated.contains("[os."),
        "Dvorak config without overlays must not fabricate [os.*] tables:\n{migrated}"
    );
    let reparsed = parse_config_str(&migrated, &opts);
    assert!(reparsed.errors.is_empty(), "{:?}", reparsed.errors);
    assert!(reparsed.warnings.is_empty(), "{:?}", reparsed.warnings);
    for profile in TargetProfile::ALL {
        assert_eq!(
            ws_set(&reparsed.profiles[&profile].persistent_workspaces),
            ws_set(&parsed.profiles[&profile].persistent_workspaces),
            "profile mismatch for {profile:?}"
        );
    }
    Ok(())
}

#[test]
fn v1_migration_preserves_os_overlays_without_fabricating_sibling_tables_or_warnings() -> Result<()>
{
    let raw = "\
on-focused-monitor-changed = ['move-mouse monitor-lazy-center']

[mode.main.binding]
alt-1 = 'workspace 1'

[os.macos.mode.main.binding]
alt-2 = 'workspace 2'
";
    let mut outputs = Vec::new();
    for active in [TargetProfile::MacOs, TargetProfile::Windows] {
        let snapshot = snapshot_for(std::path::PathBuf::from(".aerospace.toml"), active);
        let opts = parse_options(&snapshot);
        let before = parse_config_str(raw, &opts);
        assert!(before.errors.is_empty(), "{:?}", before.errors);
        let mut doc: DocumentMut = raw
            .parse()
            .map_err(|e: toml_edit::TomlError| e.to_string())?;
        assert!(preferences::migrate_v1_to_v2(&mut doc, &before, &opts));
        let migrated = doc.to_string();
        assert!(!migrated.contains("windows"), "{migrated}");
        assert!(!migrated.contains("linux"), "{migrated}");
        let after = parse_config_str(&migrated, &opts);
        assert!(after.errors.is_empty(), "{:?}", after.errors);
        assert!(
            after.warnings.is_empty(),
            "unexpected warnings on {active:?}: {:?}",
            after.warnings
        );
        for profile in TargetProfile::ALL {
            assert_eq!(
                ws_set(&after.profiles[&profile].persistent_workspaces),
                ws_set(&before.profiles[&profile].persistent_workspaces),
                "profile mismatch for {profile:?}"
            );
        }
        outputs.push(migrated);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "migration output must be OS-independent"
    );
    Ok(())
}

#[test]
fn v1_migration_handles_linux_overlay_hierarchy_and_inline_or_dotted_tables() -> Result<()> {
    for raw in [
        "\
[mode.main.binding]
alt-1 = 'workspace 1'

[os.linux.mode.main.binding]
alt-2 = 'workspace 2'

[os.linux.wayland.mode.main.binding]
alt-3 = 'workspace 3'

[os.linux.gnome.mode.main.binding]
alt-4 = 'workspace 4'

[os.linux.x11.mode.main]
unbind = ['alt-1', 'alt-2']
",
        "os = { macos = { mode = { main = { binding = { alt-2 = 'workspace 2' } } } } }\n[mode.main.binding]\nalt-1 = 'workspace 1'\n",
        "os.macos.mode.main.binding.alt-2 = 'workspace 2'\n[mode.main.binding]\nalt-1 = 'workspace 1'\n",
    ] {
        let snapshot = snapshot_for(
            std::path::PathBuf::from(".aerospace.toml"),
            TargetProfile::LinuxGnome,
        );
        let opts = parse_options(&snapshot);
        let before = parse_config_str(raw, &opts);
        assert!(before.errors.is_empty(), "{:?}", before.errors);
        let mut doc: DocumentMut = raw
            .parse()
            .map_err(|e: toml_edit::TomlError| e.to_string())?;
        assert!(preferences::migrate_v1_to_v2(&mut doc, &before, &opts));
        let migrated = doc.to_string();
        let after = parse_config_str(&migrated, &opts);
        assert!(
            after.errors.is_empty(),
            "migrated:\n{migrated}\nerrors: {:?}",
            after.errors
        );
        for profile in TargetProfile::ALL {
            assert_eq!(
                ws_set(&after.profiles[&profile].persistent_workspaces),
                ws_set(&before.profiles[&profile].persistent_workspaces),
                "profile mismatch for {profile:?}\nmigrated:\n{migrated}"
            );
        }
    }
    Ok(())
}

#[test]
fn upgrade_v1_surfaces_errors_on_invalid_config_and_migrates_valid_config() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let invalid_path = dir.path().join("invalid.toml");
    io(fs::write(
        &invalid_path,
        "config-version = 1\nunknown-key = 1\n",
    ))?;
    let mut invalid = Settings::open(snapshot_for(invalid_path, TargetProfile::MacOs), None)?;
    invalid.upgrade_v1();
    assert!(
        invalid.error.is_some(),
        "invalid config must surface validation error on Upgrade to 2"
    );
    assert!(invalid.doc.to_string().contains("config-version = 1"));

    let valid_path = dir.path().join("valid.toml");
    io(fs::write(
        &valid_path,
        "config-version = 1\n[mode.main.binding]\nalt-1 = 'workspace 1'\n",
    ))?;
    let mut valid = Settings::open(snapshot_for(valid_path, TargetProfile::MacOs), None)?;
    valid.error = Some("stale".into());
    valid.upgrade_v1();
    assert!(valid.error.is_none(), "{:?}", valid.error);
    assert!(valid.doc.to_string().contains("config-version = 2"));
    assert!(valid.doc.to_string().contains("persistent-workspaces"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn copy_to_native_quietly_migrates_discovered_v1_aerospace_toml_without_modifying_legacy()
-> Result<()> {
    const MARKER: &str = "AEROGRID_SETTINGS_V1_COPY_HOME";
    if let Some(dir) = std::env::var_os(MARKER) {
        let home = std::path::PathBuf::from(dir);
        let legacy = home.join(".aerospace.toml");
        let native = home.join(".aerogrid.toml");
        let original = "[mode.main.binding]\nalt-1 = 'workspace 1'\nalt-m = 'workspace M'\n";
        io(fs::write(&legacy, original))?;
        let snapshot = Snapshot {
            profile: TargetProfile::MacOs,
            path: Some(legacy.clone()),
            explicit: false,
            native_tabs: false,
            workspaces: Vec::new(),
            monitors: Vec::new(),
            apps: Vec::new(),
            focus_app: None,
            open_app_rules: false,
        };
        let mut editor = Settings::open(snapshot.clone(), None)?;
        editor.save(false)?;
        assert!(editor.is_confirm_copy());
        assert!(!native.exists());

        editor.save(true)?;
        assert!(editor.error.is_none(), "{:?}", editor.error);
        assert!(!editor.source.is_legacy());
        assert!(!editor.dirty());
        assert_eq!(io(fs::read_to_string(&legacy))?, original);

        let copied = io(fs::read_to_string(&native))?;
        let parsed = parse_config_str(&copied, &parse_options(&snapshot));
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.active_config().version, ConfigVersion::V2);
        let names: Vec<&str> = parsed
            .active_config()
            .persistent_workspaces
            .iter()
            .map(LogicalWorkspaceName::as_str)
            .collect();
        assert_eq!(names, vec!["1", "M"]);
        return Ok(());
    }
    let dir = io(tempfile::tempdir())?;
    let status = io(std::process::Command::new(io(std::env::current_exe())?)
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join(".config"))
        .env(MARKER, dir.path())
        .args([
            "--exact",
            "settings::tests::copy_to_native_quietly_migrates_discovered_v1_aerospace_toml_without_modifying_legacy",
        ])
        .status())?;
    assert!(status.success());
    Ok(())
}

#[test]
fn autosave_debounces_gui_and_raw_edits_flushes_and_avoids_legacy_loop() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(&path, "config-version = 2\n"))?;
    let mut editor = Settings::open(snapshot_for(path.clone(), TargetProfile::MacOs), None)?;

    // GUI edit schedules 350ms debounce and saves on deadline.
    editor.doc["start-at-login"] = toml_edit::value(true);
    let t0 = Instant::now();
    let rem = editor.tick_autosave(t0);
    assert_eq!(rem, Some(AUTOSAVE_GUI_DEBOUNCE));
    assert!(editor.dirty());
    assert!(editor.tick_autosave(t0 + AUTOSAVE_GUI_DEBOUNCE).is_none());
    assert!(!editor.dirty());
    assert!(io(fs::read_to_string(&path))?.contains("start-at-login = true"));

    // Raw TOML edit schedules 800ms debounce and can be flushed immediately (e.g. on close).
    editor.navigate("Edit TOML");
    editor.raw = Some("config-version = 2\nauto-reload-config = true\n".into());
    let t1 = Instant::now();
    assert_eq!(editor.tick_autosave(t1), Some(AUTOSAVE_RAW_DEBOUNCE));
    editor.flush_autosave();
    assert!(!editor.dirty());
    assert!(io(fs::read_to_string(&path))?.contains("auto-reload-config = true"));

    // Invalid raw TOML records last_failed_text so autosave does not loop.
    editor.raw = Some("config-version = 2\nunknown-key = 1\n".into());
    let t2 = Instant::now();
    assert!(editor.tick_autosave(t2).is_some());
    assert!(editor.tick_autosave(t2 + AUTOSAVE_RAW_DEBOUNCE).is_none());
    assert!(editor.error.is_some());
    assert!(editor.dirty());
    assert!(editor.autosave.last_failed_text.is_some());
    assert!(
        editor
            .tick_autosave(t2 + AUTOSAVE_RAW_DEBOUNCE * 2)
            .is_none()
    );

    // Legacy file: cancelling copy dialog pauses autosave instead of looping.
    let legacy = dir.path().join(".aerospace.toml");
    io(fs::write(&legacy, "config-version = 2\n"))?;
    let mut legacy_editor = Settings::open(snapshot_for(legacy, TargetProfile::MacOs), None)?;
    legacy_editor.doc["start-at-login"] = toml_edit::value(true);
    let t3 = Instant::now();
    assert!(legacy_editor.tick_autosave(t3).is_some());
    assert!(
        legacy_editor
            .tick_autosave(t3 + AUTOSAVE_GUI_DEBOUNCE)
            .is_none()
    );
    assert!(legacy_editor.is_confirm_copy());
    // Simulate user clicking Cancel in the legacy copy modal.
    legacy_editor.confirm = None;
    legacy_editor.autosave.legacy_prompted = true;
    assert!(
        legacy_editor
            .tick_autosave(t3 + AUTOSAVE_GUI_DEBOUNCE * 2)
            .is_none()
    );
    assert!(!legacy_editor.is_confirm_copy());
    Ok(())
}

#[test]
fn default_screen_retries_incomplete_update_and_preserves_draft() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(&path, "config-version = 2\n"))?;
    let owner = io(File::create_new(dir.path().join("owner")))?;
    io(owner.try_lock().map_err(std::io::Error::other))?;
    let mut editor = Settings::open(
        snapshot_for(path, TargetProfile::LinuxX11),
        Some(dir.path().to_owned()),
    )?;
    editor.raw = Some("# pending".into());
    let ctx = super::egui::Context::default();
    let poll = |editor: &mut Settings| -> Result<()> {
        editor.poll = Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .ok_or("clock underflow")?;
        editor.poll_session(&ctx);
        Ok(())
    };
    io(fs::write(dir.path().join("monitors"), "["))?;
    poll(&mut editor)?;
    let reading = dir.path().join("reading-monitors");
    assert!(reading.exists());
    io(fs::write(
        reading,
        r#"[{"index":1,"name":"DP-1","is_primary":true}]"#,
    ))?;
    poll(&mut editor)?;
    assert_eq!(editor.snapshot.monitors[0].name, "DP-1");
    assert_eq!(editor.raw.as_deref(), Some("# pending"));
    Ok(())
}

#[test]
fn default_screen_picker_saves_exact_output_and_clears_without_renaming() -> Result<()> {
    use eframe::egui::{self, Event, PointerButton, Pos2, RawInput, Shape};
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(
        &path,
        "config-version = 2\npersistent-workspaces = ['M.1']\nworkspace-labels.'M.1' = 'Music'\n",
    ))?;
    let mut snapshot = snapshot_for(path.clone(), TargetProfile::LinuxX11);
    for index in 1..=2 {
        snapshot.monitors.push(aero_daemon::desktop::MonitorSnap {
            output_id: Some(format!("DP-{index}")),
            index,
            name: "Panel".into(),
            is_primary: index == 1,
        });
    }
    let mut editor = Settings::open(snapshot, None)?;
    editor.navigate("Workspaces");
    let ctx = egui::Context::default();
    super::design::install(&ctx);
    let render = |editor: &mut Settings, events| {
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(960., 780.),
            )),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| editor.panel(ctx))
            .shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.pos + t.galley.mesh_bounds.center().to_vec2(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let click = |editor: &mut Settings, label: &str| -> Result<()> {
        render(editor, vec![]);
        let rows = render(editor, vec![]);
        let pos = rows
            .iter()
            .find(|(text, _)| text == label)
            .ok_or_else(|| format!("Missing {label}: {rows:?}"))?
            .1;
        render(editor, vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            render(
                editor,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
            );
        }
        Ok(())
    };
    let rows = render(&mut editor, vec![]);
    assert!(rows.iter().any(|(s, _)| s == "[M.1] Music"));
    assert!(!rows.iter().any(|(s, _)| s == "Menu preview"));
    click(&mut editor, "Automatic")?;
    click(&mut editor, "2 · Panel")?;
    editor.save(false)?;
    let saved = io(fs::read_to_string(&path))?;
    let parsed = parse_config_str(&saved, &parse_options(&editor.snapshot));
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let config = parsed.active_config();
    assert_eq!(
        config.workspace_default_monitor[&config.persistent_workspaces[0]],
        "DP-2"
    );
    editor.snapshot.monitors.pop();
    click(&mut editor, "Disconnected · DP-2")?;
    click(&mut editor, "Automatic")?;
    editor.save(false)?;
    let saved = io(fs::read_to_string(path))?;
    let parsed = parse_config_str(&saved, &parse_options(&editor.snapshot));
    assert!(parsed.active_config().workspace_default_monitor.is_empty());
    assert_eq!(parsed.active_config().workspace_labels["M.1"], "Music");
    Ok(())
}

#[test]
fn custom_rules_open_the_current_draft_on_every_profile() -> Result<()> {
    use eframe::egui::{Context, Event, PointerButton, Pos2, RawInput, Shape};

    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    let original = "config-version = 2\n";
    io(fs::write(&path, original))?;
    for profile in [
        TargetProfile::MacOs,
        TargetProfile::LinuxX11,
        TargetProfile::LinuxGnome,
        TargetProfile::LinuxKde,
        TargetProfile::Windows,
    ] {
        let mut editor = Settings::open(snapshot_for(path.clone(), profile), None)?;
        editor.navigate("App rules");
        let ctx = Context::default();
        super::design::install(&ctx);
        let render = |editor: &mut Settings, events| {
            let input = RawInput {
                screen_rect: Some(eframe::egui::Rect::from_min_size(
                    Pos2::ZERO,
                    eframe::egui::vec2(720.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| editor.panel(ctx))
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    Shape::Text(text) => Some((
                        text.galley.text().to_owned(),
                        text.pos + text.galley.mesh_bounds.center().to_vec2(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let click = |editor: &mut Settings, pos| {
            render(editor, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                render(
                    editor,
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: PointerButton::Primary,
                            pressed,
                            modifiers: eframe::egui::Modifiers::default(),
                        },
                    ],
                );
            }
        };
        render(&mut editor, vec![]);
        let hidden = render(&mut editor, vec![]);
        assert!(!hidden.iter().any(|(t, _)| t == "Open configuration file"));
        editor.rules.enable_complex_editor();
        render(&mut editor, vec![]);
        let empty = render(&mut editor, vec![]);
        let Some((_, open)) = empty.iter().find(|(t, _)| t == "Open configuration file") else {
            panic!("missing configuration button");
        };
        click(&mut editor, *open);
        assert_eq!(editor.raw.as_deref(), Some(original));
        editor.navigate("App rules");
        render(&mut editor, vec![]);
        let Some((_, help)) = empty.iter().find(|(t, _)| t == "View documentation") else {
            panic!("missing documentation link");
        };
        click(&mut editor, *help);
        let guide = render(&mut editor, vec![]);
        let Some((example, _)) = guide
            .iter()
            .find(|(t, _)| t.starts_with("[[on-window-detected]]"))
        else {
            panic!("missing TOML example");
        };
        let draft = format!("{original}# unsaved\n{example}\n");
        let parsed = parse_config_str(&draft, &parse_options(&editor.snapshot));
        assert_eq!(parsed.errors.len(), 0, "{:?}", parsed.errors);
        editor.doc = draft
            .parse()
            .map_err(|e: toml_edit::TomlError| e.to_string())?;
        let rows = render(&mut editor, vec![]);
        for label in ["1 rule", "Title: Picture-in-Picture", "Floating"] {
            assert!(rows.iter().any(|(t, _)| t == label), "{label}");
        }
        let Some((_, edit)) = rows.iter().find(|(t, _)| t == "Edit configuration file") else {
            panic!("missing configuration button");
        };
        click(&mut editor, *edit);
        assert_eq!(editor.page, "Edit TOML");
        assert_eq!(editor.raw.as_deref(), Some(draft.as_str()));
        assert_eq!(io(fs::read_to_string(&path))?, original);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "L5 macOS v0.3: requires a running AeroGrid daemon with a live Finder window"]
fn live_running_app_picker() -> Result<()> {
    use eframe::egui::{self, Event, PointerButton, Shape};
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(&path, "config-version = 2\n"))?;
    let mut snap = snapshot_for(path, TargetProfile::MacOs);
    snap.open_app_rules = true;
    let owner = io(fs::File::create(dir.path().join("owner")))?;
    io(owner.lock())?;
    let mut editor = Settings::open(snap, Some(dir.path().to_owned()))?;
    let ctx = egui::Context::default();
    super::design::install(&ctx);
    let frame = |editor: &mut Settings, events| {
        ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    editor
                        .rules
                        .ui(ui, &mut editor.doc, &mut editor.snapshot, true, true);
                });
            },
        )
        .shapes
        .into_iter()
        .filter_map(|s| match s.shape {
            Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos + egui::vec2(5., 5.))),
            _ => None,
        })
        .collect::<Vec<_>>()
    };
    for label in ["Add app", "Choose a running app", "Choose a running app"] {
        // Simulate a stale snapshot on both opens, not just the first one.
        editor.snapshot.apps.clear();
        let items = frame(&mut editor, vec![]);
        let pos = items
            .iter()
            .find(|(t, _)| t.contains(label))
            .unwrap_or_else(|| panic!("missing {label}"))
            .1;
        frame(&mut editor, vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                &mut editor,
                vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                }],
            );
        }
        if label == "Add app" {
            continue;
        }
        let start = Instant::now();
        loop {
            let labels = frame(&mut editor, vec![]);
            if labels.iter().any(|(t, _)| t.contains("com.apple.finder")) {
                break;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(2),
                "Finder missing"
            );
        }
        ctx.memory_mut(egui::Memory::close_popup);
    }
    assert!(!editor.dirty());
    Ok(())
}

#[test]
fn focus_app_opens_app_rules_and_highlights_both_unconfigured_and_configured_apps() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(
        &path,
        "config-version = 2\n[app-launch.\"com.example.Existing\"]\nfloating = true\n",
    ))?;

    for app_id in ["com.example.Unconfigured", "com.example.Existing"] {
        let mut snap = snapshot_for(path.clone(), TargetProfile::MacOs);
        snap.focus_app = Some(app_id.into());
        let mut editor = Settings::open(snap, None)?;
        assert_eq!(editor.page, "App rules");
        assert_eq!(editor.rules.highlighted(), Some(app_id));

        // Rendering the page with an unconfigured or configured focus_app succeeds without modifying doc.
        let before = editor.doc.to_string();
        let ctx = eframe::egui::Context::default();
        super::design::install(&ctx);
        let _ = ctx.run(eframe::egui::RawInput::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                assert!(
                    !editor
                        .rules
                        .ui(ui, &mut editor.doc, &mut editor.snapshot, false, true)
                );
            });
        });
        assert_eq!(editor.doc.to_string(), before);
    }
    Ok(())
}

#[test]
fn recording_signal_file_tracks_start_stop_page_switch_unfocus_and_drop() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let config_path = dir.path().join(".aerogrid.toml");
    io(fs::write(&config_path, "config-version = 2\n"))?;
    let session_dir = dir.path().join("session");
    io(fs::create_dir(&session_dir))?;
    let owner_lock = io(File::options()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(session_dir.join("owner")))?;
    io(owner_lock.try_lock().map_err(std::io::Error::other))?;
    let signal = session_dir.join("recording");

    {
        let mut editor = Settings::open(
            snapshot_for(config_path, TargetProfile::MacOs),
            Some(session_dir.clone()),
        )?;
        editor.navigate("Shortcuts");
        editor.shortcuts.start_recording_for_test();
        editor.sync_recording_signal(true);
        assert!(signal.is_file(), "recording signal file must be created");

        // Losing focus stops recording and removes the signal file.
        editor.sync_recording_signal(false);
        assert!(!editor.shortcuts.is_recording());
        assert!(!signal.exists(), "signal file must be removed on unfocus");

        // Starting again then switching pages removes the signal file.
        editor.shortcuts.start_recording_for_test();
        editor.sync_recording_signal(true);
        assert!(signal.is_file());
        editor.navigate("General");
        editor.sync_recording_signal(true);
        assert!(
            !signal.exists(),
            "signal file must be removed on page switch"
        );

        // Starting again then typing in Search stops recording so clearing Search does not resume.
        editor.navigate("Shortcuts");
        editor.shortcuts.start_recording_for_test();
        editor.sync_recording_signal(true);
        assert!(signal.is_file());
        editor.search = "gaps".into();
        editor.sync_recording_signal(true);
        assert!(!editor.shortcuts.is_recording());
        assert!(!signal.exists());
        editor.search.clear();
        editor.sync_recording_signal(true);
        assert!(!editor.shortcuts.is_recording());
        assert!(
            !signal.exists(),
            "clearing Search must not auto-resume recording"
        );

        // Starting again then dropping Settings removes the signal file.
        editor.navigate("Shortcuts");
        editor.shortcuts.start_recording_for_test();
        editor.sync_recording_signal(true);
        assert!(signal.is_file());
    }
    assert!(
        !signal.exists(),
        "Drop must remove recording signal file even if window closes while recording"
    );
    Ok(())
}

#[test]
fn app_icon_decodes_embedded_png() -> Result<()> {
    let icon = super::app_icon().ok_or("embedded AeroGrid PNG must decode")?;
    assert_eq!(icon.width, 256);
    assert_eq!(icon.height, 256);
    assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    Ok(())
}

#[test]
fn open_app_rules_flag_opens_app_rules_page_and_falls_back_on_broken_toml() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(&path, "config-version = 2\n"))?;
    let mut snap = snapshot_for(path.clone(), TargetProfile::MacOs);
    snap.open_app_rules = true;
    let editor = Settings::open(snap.clone(), None)?;
    assert_eq!(editor.page, "App rules");

    // Live `selection` handoff on an already-open Settings window navigates to "App rules".
    let session = dir.path().join("session");
    io(fs::create_dir_all(&session))?;
    let owner_lock = io(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(session.join("owner")))?;
    io(owner_lock.try_lock().map_err(std::io::Error::other))?;
    let initial = snapshot_for(path.clone(), TargetProfile::MacOs);
    let mut live = Settings::open(initial, Some(session.clone()))?;
    assert_eq!(live.page, "General");
    let ctx = super::egui::Context::default();
    io(fs::write(
        session.join("selection"),
        serde_json::to_vec(&snap).map_err(|e| e.to_string())?,
    ))?;
    live.poll = Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .ok_or("clock underflow")?;
    live.poll_session(&ctx);
    assert_eq!(live.page, "App rules");
    assert!(live.error.is_none(), "{:?}", live.error);

    // Dirty invalid TOML draft blocks switching via `selection` and reports an error.
    live.navigate("Edit TOML");
    live.raw = Some("config-version = [broken\n".into());
    io(fs::write(
        session.join("selection"),
        serde_json::to_vec(&snap).map_err(|e| e.to_string())?,
    ))?;
    live.poll = Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .ok_or("clock underflow")?;
    live.poll_session(&ctx);
    assert_eq!(live.page, "Edit TOML");
    assert!(live.error.is_some());

    // Broken TOML on cold start still lands on Edit TOML even when open_app_rules is requested.
    io(fs::write(&path, "config-version = [broken\n"))?;
    let broken = Settings::open(snap, None)?;
    assert_eq!(broken.page, "Edit TOML");
    Ok(())
}

#[test]
fn save_separates_warnings_from_errors_and_filters_other_os_profiles() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(
        &path,
        "config-version = 2\non-focused-monitor-changed = ['move-mouse monitor-lazy-center']\n",
    ))?;

    // On KDE, `move-mouse` emits an active-profile warning; it must populate `warning` (not `error`).
    let mut kde = Settings::open(snapshot_for(path.clone(), TargetProfile::LinuxKde), None)?;
    kde.doc["start-at-login"] = toml_edit::value(true);
    kde.save(false)?;
    assert!(
        kde.error.is_none(),
        "warnings must not populate error: {:?}",
        kde.error
    );
    let warn = kde
        .warning
        .as_deref()
        .ok_or("expected KDE POINTER_WARP warning")?;
    assert!(warn.contains("POINTER_WARP"), "{warn}");

    // Failed save must clear stale warnings and populate `error`.
    kde.navigate("Edit TOML");
    kde.raw = Some("config-version = 2\nunknown-key = 1\n".into());
    kde.try_save(false);
    assert!(kde.error.is_some());
    assert!(
        kde.warning.is_none(),
        "stale warning must clear on failed save"
    );

    // Clean save clears both `error` and `warning`.
    kde.raw = Some(aero_config::DEFAULT_CONFIG_TOML.into());
    kde.save(false)?;
    assert!(kde.error.is_none(), "{:?}", kde.error);
    assert!(
        kde.warning.is_none(),
        "default config on KDE must have zero warnings: {:?}",
        kde.warning
    );

    // Cross-OS warning filtering: enabling focus-follows-mouse on macOS with default-config.toml
    // (which has an `[os.linux.kde]` overlay) must not leak a `[linux/kde]` warning onto macOS.
    let mac_path = dir.path().join("mac.toml");
    io(fs::write(&mac_path, aero_config::DEFAULT_CONFIG_TOML))?;
    let mac_snap = snapshot_for(mac_path, TargetProfile::MacOs);
    let mut mac = Settings::open(mac_snap.clone(), None)?;
    mac.doc["focus-follows-mouse"]["enabled"] = toml_edit::value(true);
    let raw_parsed = parse_config_str(&mac.doc.to_string(), &parse_options(&mac_snap));
    assert!(
        raw_parsed
            .warnings
            .iter()
            .any(|w| w.profile == Some(TargetProfile::LinuxKde)),
        "precondition: parser must emit a LinuxKde warning to exercise the profile filter"
    );
    mac.save(false)?;
    assert!(mac.error.is_none(), "{:?}", mac.error);
    assert!(
        mac.warning.is_none(),
        "macOS save must not surface linux/kde warnings: {:?}",
        mac.warning
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_desktop_integration_writes_icon_and_launcher_without_clobbering_existing() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let data_home = dir.path().join("share");
    let exe = dir.path().join("my apps/aerogrid-settings");
    assert!(super::ensure_linux_desktop_integration_in(
        &data_home,
        Some(&exe)
    ));
    let icon = data_home.join("icons/hicolor/256x256/apps/aerogrid.png");
    let desktop = data_home.join("applications/org.aerogrid.Settings.desktop");
    assert_eq!(io(fs::read(&icon))?, super::APP_ICON_PNG);
    let entry = io(fs::read_to_string(&desktop))?;
    assert!(
        entry.contains(&format!("Icon={}", icon.display())),
        "{entry}"
    );
    assert!(
        entry.contains("StartupWMClass=org.aerogrid.Settings"),
        "{entry}"
    );
    assert!(
        entry.contains(&format!("Exec=\"{}\"", exe.display())),
        "{entry}"
    );
    // Second call is idempotent and does not overwrite existing files.
    assert!(!super::ensure_linux_desktop_integration_in(
        &data_home,
        Some(&exe)
    ));
    Ok(())
}

#[test]
fn save_preserves_preexisting_accepted_hash_when_watcher_wins_race() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let config_path = dir.path().join(".aerogrid.toml");
    io(fs::write(&config_path, "config-version = 2\n"))?;
    let session_dir = dir.path().join("session");
    io(fs::create_dir(&session_dir))?;
    let owner_lock = io(File::options()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(session_dir.join("owner")))?;
    io(owner_lock.try_lock().map_err(std::io::Error::other))?;

    let mut editor = Settings::open(
        snapshot_for(config_path, TargetProfile::MacOs),
        Some(session_dir.clone()),
    )?;
    editor.doc["start-at-login"] = toml_edit::value(true);

    // Pre-populate `accepted` with the hash of the about-to-be-saved config, simulating
    // `auto-reload-config` reloading and confirming the revision before `save()` finishes.
    let preview_path = dir.path().join("preview.toml");
    io(fs::write(&preview_path, editor.doc.to_string()))?;
    let expected_hash = aero_daemon::load_config_source_blocking(Some(&preview_path))?.content_hash;
    io(fs::write(session_dir.join("accepted"), expected_hash))?;

    editor.save(false)?;
    assert_eq!(
        io(fs::read(session_dir.join("accepted")))?,
        expected_hash,
        "save() must not delete `accepted` already written by a concurrent reload"
    );
    assert!(editor.pending.is_some());

    let ctx = super::egui::Context::default();
    editor.poll = Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .ok_or("clock underflow")?;
    editor.poll_session(&ctx);
    assert!(editor.pending.is_none());
    assert_eq!(editor.message, "Saved & reloaded");
    assert!(editor.error.is_none(), "{:?}", editor.error);
    Ok(())
}

#[test]
fn minimal_aerogrid_toml_preferences_project_defaults_and_commit_only_changes() -> Result<()> {
    let mut doc: DocumentMut = "[gaps]\ninner.horizontal = 8\n"
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let before = super::shared::active_with_defaults(&doc, TargetProfile::MacOs, true);
    assert_eq!(before["start-at-login"].as_bool(), Some(true));
    assert_eq!(before["auto-reload-config"].as_bool(), Some(true));
    assert_eq!(
        before["persistent-workspaces"]
            .as_array()
            .map(toml_edit::Array::len),
        Some(31)
    );
    assert_eq!(before["gaps"]["inner"]["horizontal"].as_integer(), Some(8));

    let mut edited = before.clone();
    edited["start-at-login"] = toml_edit::value(false);
    super::shared::commit(&before, &edited, &mut doc);

    assert_eq!(doc["start-at-login"].as_bool(), Some(false));
    assert!(
        doc.get("auto-reload-config").is_none(),
        "unchanged defaults must not be written into minimal .aerogrid.toml: {doc}"
    );
    assert!(
        doc.get("persistent-workspaces").is_none(),
        "unchanged persistent-workspaces must not be written: {doc}"
    );
    Ok(())
}
