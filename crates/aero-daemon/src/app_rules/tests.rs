use super::*;
use crate::config_file::io;
use std::fs;

const ID: &str = "org.example.Player";
const BASE: &str = "config-version = 2\n";

fn edit(source: &str, floating: bool, workspace: Option<&str>) -> TrayRuleEdit {
    TrayRuleEdit {
        request_id: 1,
        token: 2,
        origin: "1".into(),
        rule_generation: 1,
        revision: *blake3::hash(source.as_bytes()).as_bytes(),
        floating,
        workspace: workspace.map(str::to_owned),
    }
}

#[test]
fn edits_and_clears_shared_callback_without_changing_custom_rules() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    let custom = r"# keep this rule
[[on-window-detected]]
if.window-title-regex-substring = 'Preferences'
run = 'layout floating'

[os.windows.app-launch.Other]
workspace = 'W' # Windows only
";
    let source = format!(
        "{BASE}[[on-window-detected]]\nif.app-id = '{ID}'\ncheck-further-callbacks = true\nrun = 'layout floating'\n\n{custom}"
    );
    io(fs::write(&path, &source))?;
    let mut raw = source;
    for (floating, workspace) in [(true, Some("M")), (false, Some("M")), (false, None)] {
        let action = edit(&raw, floating, workspace);
        let hash = save_inline(Some(&path), true, false, ID, &action, || true)?;
        raw = io(fs::read_to_string(&path))?;
        assert_eq!(blake3::hash(raw.as_bytes()).as_bytes(), &hash);
        assert!(raw.contains(custom), "{raw}");
        let parsed = parse_config_str(&raw, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for cfg in parsed.profiles.values() {
            assert_eq!(cfg.on_window_detected.len(), 1);
            let rule = cfg.effective_app_launch_rule(ID);
            assert_eq!(rule.is_some(), floating || workspace.is_some());
            let rule = rule.unwrap_or_default();
            assert_eq!(rule.floating, floating);
            assert_eq!(
                rule.workspace
                    .as_ref()
                    .map(aero_cli_args::LogicalWorkspaceName::as_str),
                workspace
            );
        }
    }
    Ok(())
}

#[test]
fn rejects_platform_choices_including_masks_and_shadowed_overrides() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    for rules in [
        "os.windows.app-launch.App.workspace = 'W'",
        "os.windows.app-launch.App = {}",
        "app-launch.App.workspace = 'M'\nos.macos.app-launch.App = {}\nos.windows.app-launch.App = {}\nos.linux.app-launch.App = {}",
        "app-launch.App.floating = true\nos.linux.wayland.app-launch.App = {}",
        "app-launch.App.workspace = 'A'\nos.linux.x11.app-launch.App.workspace = 'X'",
        "app-launch.App.workspace = 'A'\nos.linux.app-launch.App.workspace = 'L'\nos.linux.wayland.app-launch.App.workspace = 'A'\nos.linux.x11.app-launch.App.workspace = 'A'",
        "on-window-detected = [{ if.app-id = 'App', run = 'layout floating' }]\nos.linux.gnome.on-window-detected = []",
        "app-launch.App.workspace = 'A'\nos.linux.kde.on-window-detected = [{ if.app-id = 'App', run = 'layout floating' }]",
    ] {
        let source = format!("{BASE}{rules}\n");
        io(fs::write(&path, &source))?;
        let result = save_inline(
            Some(&path),
            true,
            false,
            "App",
            &edit(&source, true, Some("B")),
            || panic!("unexpected write"),
        );
        assert_eq!(
            result.err().as_deref(),
            Some("Platform-specific rule. Edit in Settings."),
            "{source}"
        );
        assert_eq!(io(fs::read_to_string(&path))?, source);
    }
    Ok(())
}

#[test]
fn refuses_to_clear_or_import_a_protected_stop_barrier() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    for prefix in ["", "app-launch.App.workspace = 'M'\n"] {
        let source = format!(
            "{BASE}{prefix}[[on-window-detected]]\nif.app-id = 'App'\nrun = 'layout floating'\n[[on-window-detected]]\nif = 'true'\nrun = 'move-node-to-workspace B'\n"
        );
        io(fs::write(&path, &source))?;
        let result = save_inline(
            Some(&path),
            true,
            false,
            "App",
            &edit(&source, false, None),
            || panic!("unexpected write"),
        );
        assert!(result.is_err_and(|e| e.contains("callback")), "{source}");
        assert_eq!(io(fs::read_to_string(&path))?, source);
    }
    Ok(())
}

#[test]
fn adding_or_clearing_a_rule_cannot_toggle_a_callback_behind_a_title_stop() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    for scope in ["", "os.linux.gnome."] {
        for (prefix, workspace) in [
            ("app-launch.'com.example.App'.workspace = 'M'\n", None),
            ("", Some("M")),
        ] {
            let source = format!(
                "{BASE}{prefix}[[{scope}on-window-detected]]
if.app-id = 'com.example.App'
if.window-title-regex-substring = 'Popup'
run = 'layout floating'

[[{scope}on-window-detected]]
if.app-id = 'com.example.App'
run = 'move-node-to-workspace 2'
"
            );
            io(fs::write(&path, &source))?;
            let result = save_inline(
                Some(&path),
                true,
                false,
                "com.example.App",
                &edit(&source, false, workspace),
                || panic!("unexpected write: {source}"),
            );
            assert_eq!(result.err().as_deref(), Some(CALLBACK), "{source}");
            assert_eq!(io(fs::read_to_string(&path))?, source);
        }
    }
    Ok(())
}

#[test]
fn editing_an_explicit_rule_keeps_overridden_stop_and_trailing_callback() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    let callbacks = "[[on-window-detected]]\nif.app-id = 'App'\nrun = 'layout floating'\n[[on-window-detected]]\nif = 'true'\nrun = 'move-node-to-workspace B'\n";
    let source = format!("{BASE}app-launch.App.workspace = 'M'\n{callbacks}");
    io(fs::write(&path, &source))?;
    let action = edit(&source, true, Some("M"));
    save_inline(Some(&path), true, false, "App", &action, || true)?;
    let saved = io(fs::read_to_string(&path))?;
    assert!(saved.contains(callbacks), "{saved}");
    let parsed = parse_config_str(&saved, &ParseOptions::default());
    for cfg in parsed.profiles.values() {
        assert!(cfg.app_launch["App"].floating);
        assert_eq!(cfg.on_window_detected.len(), 2);
        assert!(!cfg.on_window_detected[0].check_further_callbacks);
    }
    Ok(())
}

#[test]
fn rejects_missing_explicit_source_invalid_id_and_invalid_workspace() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    let save = |id, workspace| {
        save_inline(
            Some(&path),
            true,
            false,
            id,
            &edit(BASE, true, workspace),
            || panic!("unexpected write"),
        )
    };
    assert!(save(ID, None).is_err());
    assert!(!path.exists());
    io(fs::write(&path, BASE))?;
    assert!(save("", None).is_err());
    assert!(save(ID, Some("invalid workspace")).is_err());
    assert_eq!(io(fs::read_to_string(&path))?, BASE);
    Ok(())
}

#[test]
fn rejects_invalid_migration_required_changed_or_revoked_sources() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    for (name, raw, revision) in [
        (".aerospace.toml", BASE, BASE),
        ("rules.toml", "config-version = 1", "config-version = 1"),
        ("rules.toml", "unparseable", "unparseable"),
        ("rules.toml", "config-version = 2\n# changed", BASE),
    ] {
        let path = io(dir.path().canonicalize())?.join(name);
        io(fs::write(&path, raw))?;
        assert!(
            save_inline(
                Some(&path),
                true,
                false,
                ID,
                &edit(revision, true, None),
                || panic!("unexpected write")
            )
            .is_err()
        );
        assert_eq!(io(fs::read_to_string(path))?, raw);
    }
    let path = io(dir.path().canonicalize())?.join("rules.toml");
    io(fs::write(&path, BASE))?;
    let action = edit(BASE, true, None);
    assert!(save_inline(Some(&path), true, false, ID, &action, || false).is_err());
    assert_eq!(io(fs::read_to_string(path))?, BASE);
    Ok(())
}

#[test]
fn absent_source_requires_settings_even_for_a_matching_default_hash() {
    let action = edit(aero_config::DEFAULT_CONFIG_TOML, true, None);
    for explicit in [false, true] {
        let result = save_inline(None, explicit, false, ID, &action, || {
            panic!("unexpected write")
        });
        assert!(result.is_err_and(|e| e.contains("Settings")));
    }
}

#[cfg(unix)]
#[test]
fn settings_preserves_symlinks_and_rejects_retargeted_sources() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = io(tempfile::tempdir())?;
    let root = io(dir.path().canonicalize())?;
    let path = root.join("rules.toml");
    let target = root.join("native.toml");
    let legacy = root.join(".aerospace.toml");
    io(fs::write(&target, BASE))?;
    io(fs::write(&legacy, BASE))?;
    io(symlink(&target, &path))?;
    let doc = Document::open(Some(&path), true, false)?;
    io(fs::remove_file(&path))?;
    io(symlink(&legacy, &path))?;
    assert!(
        doc.persist_guarded("# changed", || panic!("unexpected write"))
            .is_err()
    );
    let action = edit(BASE, true, None);
    assert!(save_inline(Some(&path), true, false, ID, &action, || true).is_err());
    assert_eq!(io(fs::read_to_string(&legacy))?, BASE);
    assert_eq!(io(fs::read_to_string(&target))?, BASE);
    io(fs::remove_file(&path))?;
    io(symlink(&target, &path))?;
    let settings = Document::open(Some(&path), true, false)?;
    settings.persist_validated(&format!("{BASE}# {ID}\n"))?;
    assert_eq!(io(fs::read_link(&path))?, target);
    assert!(io(fs::read_to_string(&target))?.contains(ID));
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_identical_native_retarget_before_inline_writer_opens() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = io(tempfile::tempdir())?;
    let root = io(dir.path().canonicalize())?;
    let path = root.join("rules.toml");
    let first = root.join("first.toml");
    let second = root.join("second.toml");
    io(fs::write(&first, BASE))?;
    io(fs::write(&second, BASE))?;
    io(symlink(&first, &path))?;
    let accepted = crate::load_config_source_blocking(Some(&path))?;
    let action = edit(&accepted.raw_toml, true, None);
    io(fs::remove_file(&path))?;
    io(symlink(&second, &path))?;

    let mut claimed = false;
    let result = save_inline(
        accepted.active_path.as_deref(),
        true,
        false,
        ID,
        &action,
        || {
            claimed = true;
            true
        },
    );
    assert_eq!(io(fs::read_link(&path))?, second);
    assert_eq!(io(fs::read_to_string(&first))?, BASE);
    assert_eq!(io(fs::read_to_string(&second))?, BASE);
    assert!(!claimed);
    assert!(result.is_err_and(|e| e.contains("Settings")));
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_inline_edit_through_symlinked_parent() -> Result<()> {
    let dir = io(tempfile::tempdir())?;
    let root = io(dir.path().canonicalize())?;
    let alias = root.join("alias");
    io(std::os::unix::fs::symlink(&root, &alias))?;
    let path = alias.join("rules.toml");
    io(fs::write(&path, BASE))?;
    let result = save_inline(
        Some(&path),
        true,
        false,
        ID,
        &edit(BASE, true, None),
        || panic!("unexpected write"),
    );
    assert!(result.is_err_and(|e| e.contains("Settings")));
    assert_eq!(io(fs::read_to_string(&path))?, BASE);
    Ok(())
}
