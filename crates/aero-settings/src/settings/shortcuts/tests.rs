use aero_config::{DEFAULT_CONFIG_TOML, ParseOptions, TargetProfile, parse_config_str};
use toml_edit::{DocumentMut, Value};

use super::{Model, model::change, workspace_shortcut};

const GNOME: &[&str] = &["os", "linux", "gnome"];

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
