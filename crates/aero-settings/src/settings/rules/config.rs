use aero_config::TargetProfile;
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, value};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Rule {
    pub floating: bool,
    pub workspace: Option<String>,
}

fn at<'a>(doc: &'a DocumentMut, scope: &[&str]) -> Option<&'a dyn TableLike> {
    scope
        .iter()
        .try_fold(doc.as_table() as &dyn TableLike, |table, key| {
            table.get(key)?.as_table_like()
        })
}

pub(super) fn entries<'a>(doc: &'a DocumentMut, scope: &[&str]) -> Option<&'a dyn TableLike> {
    at(doc, scope)?.get("app-launch")?.as_table_like()
}

pub(super) fn active_scope(profile: TargetProfile) -> &'static [&'static str] {
    match profile {
        TargetProfile::MacOs => &["os", "macos"],
        TargetProfile::Windows => &["os", "windows"],
        TargetProfile::LinuxX11 => &["os", "linux", "x11"],
        TargetProfile::LinuxGnome => &["os", "linux", "gnome"],
        TargetProfile::LinuxKde => &["os", "linux", "kde"],
    }
}

// Most specific first. GNOME and KDE inherit Wayland before general Linux.
fn layers<'a>(scope: &'a [&'a str]) -> impl Iterator<Item = &'a [&'a str]> {
    const WAYLAND: &[&str] = &["os", "linux", "wayland"];
    [
        (scope.len() > 2).then_some(scope),
        matches!(scope, ["os", "linux", "gnome" | "kde"]).then_some(WAYLAND),
        scope.get(..2),
        Some(&[][..]),
    ]
    .into_iter()
    .flatten()
}

pub(super) fn overriding_scope(
    doc: &DocumentMut,
    profile: TargetProfile,
    scope: &[&str],
    id: &str,
) -> Option<&'static str> {
    let active = active_scope(profile);
    if !layers(active).any(|s| s == scope) {
        return None;
    }
    layers(active)
        .take_while(|s| *s != scope)
        .find(|s| entries(doc, s).is_some_and(|apps| apps.contains_key(id)))?
        .last()
        .copied()
}

// A scoped entry replaces the whole app rule, including when it is empty.
// Never edit the shared rule from the tray. Existing desktop and Wayland
// entries must be edited in place or they would hide the tray's changes.
pub(super) fn quick_scope(
    doc: &DocumentMut,
    profile: TargetProfile,
    id: &str,
) -> &'static [&'static str] {
    let active = active_scope(profile);
    layers(active)
        .take_while(|layer| layer.len() > 2)
        .find(|layer| entries(doc, layer).is_some_and(|apps| apps.contains_key(id)))
        .unwrap_or(&active[..2])
}

pub(super) fn effective(doc: &DocumentMut, scope: &[&str], id: &str) -> Rule {
    layers(scope)
        .find_map(|layer| entries(doc, layer)?.get(id))
        .map(read)
        .unwrap_or_default()
}

pub(super) fn label(doc: &DocumentMut, scope: &[&str], id: &str) -> String {
    for layer in layers(scope) {
        if let Some(name) = at(doc, layer)
            .and_then(|t| t.get("workspace-labels"))
            .and_then(|labels| labels.get(id))
            .and_then(Item::as_str)
        {
            return format!("[{id}] {name}");
        }
    }
    format!("[{id}]")
}

pub(super) fn read(item: &Item) -> Rule {
    Rule {
        floating: item.get("floating").and_then(Item::as_bool) == Some(true),
        workspace: item
            .get("workspace")
            .and_then(Item::as_str)
            .map(str::to_owned),
    }
}

// Only create implicit ancestors. Within inline or dotted tables, keep new
// entries inline so the surrounding table never needs a second TOML header.
fn child<'a>(parent: &'a mut Item, key: &str, leaf: bool) -> Option<&'a mut Item> {
    let inline = parent.is_inline_table();
    let table = parent.as_table_like_mut()?;
    let inline = inline || table.is_dotted();
    Some(table.entry(key).or_insert_with(|| {
        if inline {
            value(InlineTable::new())
        } else {
            let mut new = Table::new();
            new.set_implicit(!leaf);
            Item::Table(new)
        }
    }))
}

fn set(table: &mut dyn TableLike, key: &str, new: Option<Item>) {
    if let Some(mut new) = new {
        if let Some(old) = table.get_mut(key) {
            if let (Some(before), Some(after)) = (old.as_value(), new.as_value_mut()) {
                *after.decor_mut() = before.decor().clone();
            }
            *old = new;
        } else {
            table.insert(key, new);
        }
    } else {
        table.remove(key);
    }
}

pub(super) fn write(doc: &mut DocumentMut, scope: &[&str], id: &str, rule: &Rule) -> Option<()> {
    store(doc, scope, id, rule, false)
}

pub(super) fn write_quick(
    doc: &mut DocumentMut,
    scope: &[&str],
    id: &str,
    rule: &Rule,
) -> Option<()> {
    // The full editor's Remove means "inherit". The tray's Current + Float off
    // means "use defaults", even if the next layer has a non-default rule.
    let mask_parent = rule == &Rule::default()
        && layers(scope)
            .nth(1)
            .is_some_and(|parent| effective(doc, parent, id) != Rule::default());
    store(doc, scope, id, rule, mask_parent)
}

fn store(
    doc: &mut DocumentMut,
    scope: &[&str],
    id: &str,
    rule: &Rule,
    mask_parent: bool,
) -> Option<()> {
    let mut parent = doc.as_item_mut();
    for key in scope {
        parent = child(parent, key, false)?;
    }
    let apps = child(parent, "app-launch", false)?;
    let table = child(apps, id, true)?.as_table_like_mut()?;
    // An explicit false survives serialization even for dotted TOML keys.
    set(
        table,
        "floating",
        (rule.floating || mask_parent).then(|| value(rule.floating)),
    );
    set(table, "workspace", rule.workspace.as_deref().map(value));
    if table.is_empty() {
        apps.as_table_like_mut()?.remove(id);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_config::{ParseOptions, parse_config_str};

    #[test]
    fn quick_float_copies_shared_destination_into_os_rule() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut =
            "config-version = 2\n[app-launch.Player]\nworkspace = 'M'\n".parse()?;
        let profile = TargetProfile::LinuxGnome;
        let scope = quick_scope(&doc, profile, "Player");
        assert_eq!(scope, &["os", "linux"]);
        let mut rule = effective(&doc, scope, "Player");
        assert_eq!(rule.workspace.as_deref(), Some("M"));
        rule.floating = true;
        assert_eq!(write_quick(&mut doc, scope, "Player", &rule), Some(()));
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let linux = &parsed.profiles[&profile].app_launch["Player"];
        let shared = &parsed.profiles[&TargetProfile::MacOs].app_launch["Player"];
        assert!(linux.floating && !shared.floating);
        assert!(shared.workspace.is_some());
        assert_eq!(linux.workspace, shared.workspace);
        Ok(())
    }

    #[test]
    fn quick_defaults_mask_parent_but_full_remove_restores_it() -> Result<(), toml_edit::TomlError>
    {
        let mut doc: DocumentMut = "config-version = 2\napp-launch.Player.workspace = 'M'\nos.linux.wayland.app-launch.Player.floating = true\n[os.linux.kde.app-launch.Player]\n".parse()?;
        let scope = quick_scope(&doc, TargetProfile::LinuxGnome, "Player");
        assert_eq!(scope, &["os", "linux", "wayland"]);
        let kde = quick_scope(&doc, TargetProfile::LinuxKde, "Player");
        assert_eq!(kde, &["os", "linux", "kde"]);
        assert_eq!(effective(&doc, kde, "Player"), Rule::default());
        let rule = effective(&doc, scope, "Player");
        assert!(rule.floating);
        assert_eq!(rule.workspace, None);
        assert_eq!(
            write_quick(&mut doc, scope, "Player", &Rule::default()),
            Some(())
        );
        let source = doc.to_string();
        let parsed = parse_config_str(&source, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let masked = &parsed.profiles[&TargetProfile::LinuxGnome].app_launch["Player"];
        assert!(!masked.floating && masked.workspace.is_none());
        let mut reopened: DocumentMut = source.parse()?;
        assert_eq!(
            write(&mut reopened, scope, "Player", &Rule::default()),
            Some(())
        );
        assert_eq!(
            effective(&reopened, scope, "Player").workspace.as_deref(),
            Some("M")
        );
        Ok(())
    }

    #[test]
    fn quick_defaults_remove_unneeded_override() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = "[os.windows.app-launch.Player]\nfloating = true\n".parse()?;
        let scope = quick_scope(&doc, TargetProfile::Windows, "Player");
        assert_eq!(
            write_quick(&mut doc, scope, "Player", &Rule::default()),
            Some(())
        );
        assert!(!entries(&doc, scope).is_some_and(|apps| apps.contains_key("Player")));
        Ok(())
    }

    #[test]
    fn wayland_is_between_linux_and_the_active_desktop() -> Result<(), toml_edit::TomlError> {
        let doc: DocumentMut = "[os.linux.wayland]\nworkspace-labels.M = 'Music'\napp-launch.Player.workspace = 'M'\n[os.linux.kde.app-launch.Player]\nfloating = true\n".parse()?;
        let linux = &["os", "linux"];
        let check = |profile| overriding_scope(&doc, profile, linux, "Player");
        assert_eq!(check(TargetProfile::LinuxX11), None);
        assert_eq!(check(TargetProfile::LinuxGnome), Some("wayland"));
        assert_eq!(check(TargetProfile::LinuxKde), Some("kde"));
        assert_eq!(
            label(&doc, active_scope(TargetProfile::LinuxGnome), "M"),
            "[M] Music"
        );
        Ok(())
    }

    #[test]
    fn scoped_edit_round_trips_literal_ids_and_preserves_callbacks()
    -> Result<(), toml_edit::TomlError> {
        let source = "[[on-window-detected]]\nrun = 'layout float'\n";
        let mut doc: DocumentMut = source.parse()?;
        let scope = &["os", "linux", "gnome"];
        let id = "org.example.\"App\"";
        let rule = Rule {
            floating: true,
            workspace: Some("M".into()),
        };
        assert_eq!(write(&mut doc, scope, id, &rule), Some(()));
        let mut parsed: DocumentMut = doc.to_string().parse()?;
        assert_eq!(
            entries(&parsed, scope).and_then(|t| t.get(id)).map(read),
            Some(rule)
        );
        assert_eq!(write(&mut parsed, scope, id, &Rule::default()), Some(()));
        assert_eq!(parsed.to_string(), source);
        Ok(())
    }

    #[test]
    fn inline_rule_keeps_other_scopes_and_uses_label_only_for_display()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = "workspace-labels.M = 'Music'\napp-launch.x = { floating = true }\n[os.linux]\napp-launch = { x = { workspace = 'A' } }\n".parse()?;
        let scope = &["os", "linux"];
        let rule = Rule {
            floating: false,
            workspace: Some("M".into()),
        };
        assert_eq!(write(&mut doc, scope, "x", &rule), Some(()));
        let parsed: DocumentMut = doc.to_string().parse()?;
        assert_eq!(read(&parsed["os"]["linux"]["app-launch"]["x"]), rule);
        assert!(read(&parsed["app-launch"]["x"]).floating);
        assert_eq!(label(&parsed, scope, "M"), "[M] Music");
        Ok(())
    }
}
