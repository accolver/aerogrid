use super::{Result, Settings, Snapshot, TargetProfile, io, parse_options, preferences};
use aero_cli_args::LogicalWorkspaceName;
use aero_config::{ConfigVersion, parse_config_str};
use std::collections::BTreeSet;
use std::fs;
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
        apps: Vec::new(),
        quick: None,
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
        assert!(editor.confirm_copy);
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
    assert_eq!(names, vec!["1", "2", "10", "M"]);
    Ok(())
}

#[test]
fn v1_migration_omits_empty_persistent_workspaces_and_handles_table_first_configs() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = dir.path().join(".aerogrid.toml");
    io(fs::write(&path, "[gaps]\ninner.horizontal = 4\n"))?;
    let snapshot = snapshot_for(path.clone(), TargetProfile::MacOs);
    let mut editor = Settings::open(snapshot.clone(), None)?;
    editor.save(false)?;

    assert!(editor.error.is_none(), "{:?}", editor.error);
    assert!(!editor.dirty(), "GUI save must stay clean after migration");
    let saved = io(fs::read_to_string(&path))?;
    assert!(!saved.contains("persistent-workspaces"), "{saved}");
    let parsed = parse_config_str(&saved, &parse_options(&snapshot));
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
        std::path::PathBuf::from(".aerogrid.toml"),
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
        let snapshot = snapshot_for(std::path::PathBuf::from(".aerogrid.toml"), active);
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
            std::path::PathBuf::from(".aerogrid.toml"),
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
        "[mode.main.binding]\nalt-1 = 'workspace 1'\n",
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
            apps: Vec::new(),
            quick: None,
        };
        let mut editor = Settings::open(snapshot.clone(), None)?;
        editor.save(false)?;
        assert!(editor.confirm_copy);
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
