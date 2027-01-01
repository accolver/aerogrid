use aero_config::{DEFAULT_CONFIG_TOML, ParseOptions, TargetProfile, parse_config_str};
use toml_edit::{DocumentMut, Value};

use super::{Model, model::change, workspace_shortcut};

const GNOME: &[&str] = &["os", "linux", "gnome"];

#[test]
fn outer_padding_defaults_are_layout_shortcuts() -> Result<(), Box<dyn std::error::Error>> {
    let doc: DocumentMut = DEFAULT_CONFIG_TOML.parse()?;
    let view = Model::load(&doc, &[], TargetProfile::MacOs);
    for (key, label) in [
        ("ctrl-alt-shift-minus", "Decrease outer padding by 5"),
        ("ctrl-alt-shift-equal", "Increase outer padding by 5"),
    ] {
        let action = doc["mode"]["main"]["binding"][key].as_str().ok_or(key)?;
        assert_eq!(super::describe(action, &view), (2, label.into()));
    }
    Ok(())
}

#[test]
fn remove_only_platform_binding_without_creating_root_tables()
-> Result<(), Box<dyn std::error::Error>> {
    let mut doc: DocumentMut = r"
[os.macos.mode.main.binding]
alt-k = 'focus up'
[os.linux.mode.main.binding]
alt-k = 'focus left'
alt-h = [] # unrelated
"
    .parse()?;
    let before = doc.clone();
    let view = Model::load(&doc, &[], TargetProfile::MacOs);
    let row = view.rows("main").first().ok_or("missing host shortcut")?;
    view.edit_bindings(&mut doc, "main", |draft| {
        change(draft, &[], "main", Some(row), None, false, None)
    })?;
    super::super::shared::reconcile(&before, &mut doc);
    assert!(!doc.contains_key("mode"));
    assert!(doc.to_string().contains("alt-h = [] # unrelated"));
    let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    for cfg in parsed.profiles.values() {
        assert!(
            cfg.modes
                .get("main")
                .is_none_or(|m| !m.bindings.contains_key("alt-k"))
        );
    }
    Ok(())
}

#[test]
fn shared_view_edits_only_the_visible_host_chords() -> Result<(), Box<dyn std::error::Error>> {
    let mut doc: DocumentMut = r"
config-version = 2
[key-mapping.modifier-aliases]
mod = 'alt'
[mode.main.binding]
mod-h = 'focus left'
alt-j = 'focus down' # keep hidden
[os.linux.mode.main]
unbind = ['alt-j']
[os.linux.wayland.mode.main.binding]
alt-h = 'focus right'
alt-g = ['workspace G', 'mode main']
[os.linux.gnome.mode.main.binding]
alt-k = 'focus up'
[os.windows.mode.main]
clear-bindings = true
binding = { mod-g = 'workspace W', alt-k = 'focus right', alt-z = [] }
[os.macos.mode.main]
unbind = '*'
"
    .parse()?;
    let profile = TargetProfile::LinuxGnome;
    let view = Model::load(&doc, &[], profile);
    let rows = view.rows("main");
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter()
            .find(|r| r.key == "alt-h")
            .map(super::Binding::action),
        Some("focus right")
    );
    let before = doc.clone();
    view.edit_bindings(&mut doc, "main", |draft| {
        let rows = draft["mode"]["main"]["binding"]
            .as_table_like_mut()
            .ok_or("missing bindings")?;
        rows.remove("alt-k");
        let renamed = rows.remove("alt-g").ok_or("missing platform shortcut")?;
        rows.insert("alt-x", renamed);
        rows.insert("alt-h", toml_edit::value("focus left"));
        Ok(())
    })?;
    super::super::shared::reconcile(&before, &mut doc);
    let text = doc.to_string();
    assert!(text.contains("alt-j = 'focus down' # keep hidden"));
    assert!(text.contains("unbind = ['alt-j']"));
    let parsed = parse_config_str(&text, &ParseOptions::default());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    for cfg in parsed.profiles.values() {
        let bindings = &cfg.modes["main"].bindings;
        assert!(!bindings.contains_key("alt-g"));
        assert!(!bindings.contains_key("alt-k"));
        assert!(
            bindings["alt-h"]
                .commands_description
                .contains("focus left")
        );
        assert!(
            bindings["alt-x"]
                .commands_description
                .contains("workspace G")
        );
    }
    assert!(
        parsed.profiles[&TargetProfile::Windows].modes["main"]
            .bindings
            .contains_key("alt-z")
    );
    Ok(())
}

#[test]
fn host_only_alias_and_unchanged_root_value_are_shared() -> Result<(), Box<dyn std::error::Error>> {
    let mut doc: DocumentMut = r"
[mode.main.binding]
alt-h = 'focus left'
alt-j = 'focus down'
[os.windows.key-mapping.modifier-aliases]
leader = 'ctrl'
[os.windows.mode.main]
clear-bindings = true
[os.windows.mode.main.binding]
alt-h = 'focus right'
leader-k = 'focus up'
"
    .parse()?;
    let view = Model::load(&doc, &[], TargetProfile::Windows);
    assert_eq!(view.rows("main").len(), 2);
    let before = doc.clone();
    view.edit_bindings(&mut doc, "main", |_| Ok(()))?;
    assert_eq!(doc.to_string(), before.to_string());
    view.edit_bindings(&mut doc, "main", |draft| {
        draft["mode"]["main"]["binding"]["alt-h"] =
            before["mode"]["main"]["binding"]["alt-h"].clone();
        draft["mode"]["main"]["binding"]["leader-k"] = toml_edit::value("focus down");
        Ok(())
    })?;
    super::super::shared::reconcile(&before, &mut doc);
    let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    for cfg in parsed.profiles.values() {
        let keys = &cfg.modes["main"].bindings;
        assert!(keys["alt-h"].commands_description.contains("focus left"));
        assert!(keys["ctrl-k"].commands_description.contains("focus down"));
    }
    assert!(
        !parsed.profiles[&TargetProfile::Windows].modes["main"]
            .bindings
            .contains_key("alt-j")
    );
    Ok(())
}

#[test]
fn inherited_rebind_respects_wayland_and_preserves_other_profiles()
-> Result<(), Box<dyn std::error::Error>> {
    let mut doc: DocumentMut = r"
config-version = 2
[mode.main.binding]
alt-h = 'workspace H'
alt-j = 'workspace J'
[os.linux.mode.main]
unbind = ['alt-j']
[os.linux.wayland.mode.main.binding]
alt-h = 'workspace W'
[os.linux.gnome.mode.main]
unbind = ['alt-z']
"
    .parse()?;
    assert_eq!(workspace_shortcut(&doc, &[], "H"), "Alt+H");
    assert_eq!(workspace_shortcut(&doc, &["os", "linux"], "H"), "Alt+H");
    assert_eq!(workspace_shortcut(&doc, GNOME, "W"), "Alt+H");
    assert_eq!(workspace_shortcut(&doc, GNOME, "J"), "");
    let view = Model::load(&doc, GNOME, TargetProfile::LinuxGnome);
    let row = &view.rows("main")[0];
    change(
        &mut doc,
        GNOME,
        "main",
        Some(row),
        Some(("alt-g", row.value.clone())),
        false,
        None,
    )?;
    assert_eq!(workspace_shortcut(&doc, GNOME, "W"), "Alt+G");
    assert_eq!(
        workspace_shortcut(&doc, &["os", "linux", "kde"], "W"),
        "Alt+H"
    );
    let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let keys = &parsed.profiles[&TargetProfile::LinuxGnome].modes["main"].bindings;
    assert!(keys.contains_key("alt-g"));
    assert!(!keys.contains_key("alt-h"));
    assert_eq!(
        doc["os"]["linux"]["gnome"]["mode"]["main"]["unbind"][0].as_str(),
        Some("alt-z")
    );
    Ok(())
}

#[test]
fn removing_an_override_does_not_reactivate_a_shadowed_alias()
-> Result<(), Box<dyn std::error::Error>> {
    let mut doc: DocumentMut = r"
[key-mapping.modifier-aliases]
mod = 'alt'
[mode.main.binding]
mod-h = 'focus left'
[os.windows.mode.main.binding]
alt-h = 'focus right'
"
    .parse()?;
    let scope = &["os", "windows"];
    let view = Model::load(&doc, scope, TargetProfile::Windows);
    assert_eq!(view.rows("main").len(), 1);
    change(
        &mut doc,
        scope,
        "main",
        Some(&view.rows("main")[0]),
        None,
        false,
        None,
    )?;
    let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(
        parsed.profiles[&TargetProfile::Windows].modes["main"]
            .bindings
            .is_empty()
    );
    assert!(
        parsed.profiles[&TargetProfile::MacOs].modes["main"]
            .bindings
            .contains_key("alt-h")
    );
    Ok(())
}

#[test]
fn service_rename_retains_array_and_comments_and_add_is_scoped()
-> Result<(), Box<dyn std::error::Error>> {
    let source = DEFAULT_CONFIG_TOML.replace(
        "esc = ['reload-config', 'mode main']",
        "# reload and exit\n    esc = ['reload-config', 'mode main'] # keep",
    );
    let mut doc: DocumentMut = source.parse()?;
    let view = Model::load(&doc, &[], TargetProfile::MacOs);
    let row = view
        .rows("service")
        .iter()
        .find(|r| r.key == "esc")
        .ok_or("missing esc")?;
    change(
        &mut doc,
        &[],
        "service",
        Some(row),
        Some(("ctrl-r", row.value.clone())),
        false,
        None,
    )?;
    assert!(
        doc.to_string()
            .contains("# reload and exit\n    ctrl-r = ['reload-config', 'mode main'] # keep")
    );
    change(
        &mut doc,
        GNOME,
        "resize",
        None,
        Some(("h", Value::from("resize smart -20"))),
        false,
        None,
    )?;
    let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert!(
        parsed.profiles[&TargetProfile::LinuxGnome].modes["resize"]
            .bindings
            .contains_key("h")
    );
    assert!(
        !parsed.profiles[&TargetProfile::LinuxKde]
            .modes
            .contains_key("resize")
    );
    Ok(())
}

#[test]
fn minimal_aerogrid_toml_shortcuts_show_defaults_and_delete_writes_empty_clear()
-> Result<(), Box<dyn std::error::Error>> {
    let mut doc: DocumentMut =
        "[app-launch.\"com.mitchellh.ghostty\"]\nworkspace = \"C\"\n".parse()?;
    let model = Model::load_with_defaults(&doc, &[], TargetProfile::MacOs, true);
    assert!(
        model
            .rows("main")
            .iter()
            .any(|r| r.key == "alt-shift-slash" && r.action() == "layout floating tiling")
    );
    assert!(
        model
            .rows("main")
            .iter()
            .any(|r| r.key == "ctrl-alt-shift-h" && r.action() == "join-with left")
    );

    // Deleting a default shortcut writes `alt-shift-slash = ""` so it stays unbound on reload.
    model.edit_bindings(&mut doc, "main", |edited| {
        edited["mode"]["main"]["binding"]
            .as_table_like_mut()
            .ok_or("missing binding table")?
            .remove("alt-shift-slash");
        Ok(())
    })?;
    assert_eq!(
        doc["mode"]["main"]["binding"]["alt-shift-slash"].as_str(),
        Some("")
    );

    let reparsed = parse_config_str(
        &doc.to_string(),
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            merge_defaults: true,
            ..ParseOptions::default()
        },
    );
    assert!(reparsed.errors.is_empty(), "{:?}", reparsed.errors);
    assert!(
        !reparsed.active_config().modes["main"]
            .bindings
            .contains_key("alt-shift-slash"),
        "deleted default shortcut must stay cleared after reload"
    );
    assert!(
        reparsed.active_config().modes["main"]
            .bindings
            .contains_key("alt-ctrl-shift-h"),
        "other default shortcuts must remain active"
    );
    Ok(())
}

#[test]
fn dvorak_delete_default_writes_empty_clear_and_workspace_shortcuts_reflect_user_overrides()
-> Result<(), Box<dyn std::error::Error>> {
    // Deleting `alt-equal` under Dvorak must still recognize it as a default and write `""`.
    let mut dvorak_doc: DocumentMut = "[key-mapping]\npreset = 'dvorak'\n".parse()?;
    let model = Model::load_with_defaults(&dvorak_doc, &[], TargetProfile::MacOs, true);
    model.edit_bindings(&mut dvorak_doc, "main", |edited| {
        edited["mode"]["main"]["binding"]
            .as_table_like_mut()
            .ok_or("missing binding table")?
            .remove("alt-equal");
        Ok(())
    })?;
    assert_eq!(
        dvorak_doc["mode"]["main"]["binding"]["alt-equal"].as_str(),
        Some("")
    );
    let reparsed = parse_config_str(
        &dvorak_doc.to_string(),
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            merge_defaults: true,
            ..ParseOptions::default()
        },
    );
    assert!(reparsed.errors.is_empty(), "{:?}", reparsed.errors);
    assert!(
        !reparsed.active_config().modes["main"]
            .bindings
            .values()
            .any(|b| b.description_with_key_notation == "alt-equal"),
        "deleted Dvorak default binding must stay cleared on reload"
    );

    // Workspaces & App Rules shortcut lookups must respect custom bindings, root clears, and
    // scoped `[os.macos]` clears when `merge_defaults = true`.
    let doc: DocumentMut = "\
[mode.main.binding]
alt-9 = 'workspace 10'
alt-1 = ''

[os.macos.mode.main.binding]
alt-2 = ''
"
    .parse()?;
    let active_view = super::super::shared::active_with_defaults(&doc, TargetProfile::MacOs, true);
    assert_eq!(
        super::workspace_shortcut_with_defaults(&active_view, &[], "10", true),
        "Alt+9"
    );
    assert_eq!(
        super::workspace_shortcut_with_defaults(&active_view, &[], "1", true),
        ""
    );
    assert_eq!(
        super::workspace_shortcut_with_defaults(&doc, &["os", "macos"], "2", true),
        ""
    );
    assert_eq!(
        super::workspace_shortcut_with_defaults(&doc, &["os", "macos"], "3", true),
        "Alt+3"
    );
    Ok(())
}
