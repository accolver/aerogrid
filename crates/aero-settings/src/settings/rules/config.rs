use aero_config::TargetProfile;
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, value};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Rule {
    pub floating: bool,
    pub workspace: Option<String>,
}

pub(super) const SCOPES: &[&[&str]] = &[
    &[],
    &["os", "macos"],
    &["os", "windows"],
    &["os", "linux"],
    &["os", "linux", "x11"],
    &["os", "linux", "wayland"],
    &["os", "linux", "gnome"],
    &["os", "linux", "kde"],
];

pub(super) fn at<'a>(doc: &'a DocumentMut, scope: &[&str]) -> Option<&'a dyn TableLike> {
    scope
        .iter()
        .try_fold(doc.as_table() as &dyn TableLike, |table, key| {
            table.get(key)?.as_table_like()
        })
}

pub(super) fn ids(doc: &DocumentMut) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    SCOPES
        .iter()
        .filter_map(|scope| at(doc, scope)?.get("app-launch")?.as_table_like())
        .flat_map(|apps| apps.iter().map(|(id, _)| id))
        .filter(|id| seen.insert(*id))
        .collect()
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

fn layers(profile: TargetProfile) -> impl Iterator<Item = &'static [&'static str]> {
    const WAYLAND: &[&str] = &["os", "linux", "wayland"];
    let active = active_scope(profile);
    [
        Some(active),
        matches!(profile, TargetProfile::LinuxGnome | TargetProfile::LinuxKde).then_some(WAYLAND),
        (active.len() > 2).then_some(&active[..2]),
        Some(&[][..]),
    ]
    .into_iter()
    .flatten()
}

// Start with what the user sees locally. If an ID exists only on another
// platform, expose its first rule too, without migrating anything on read.
pub(super) fn effective(doc: &DocumentMut, profile: TargetProfile, id: &str) -> Rule {
    layers(profile)
        .chain(SCOPES.iter().copied())
        .find_map(|layer| at(doc, layer)?.get("app-launch")?.get(id))
        .map(|item| Rule {
            floating: item.get("floating").and_then(Item::as_bool) == Some(true),
            workspace: item
                .get("workspace")
                .and_then(Item::as_str)
                .map(str::to_owned),
        })
        .unwrap_or_default()
}

pub(super) fn label(doc: &DocumentMut, profile: TargetProfile, id: &str) -> String {
    layers(profile)
        .find_map(|scope| at(doc, scope)?.get("workspace-labels")?.get(id)?.as_str())
        .map_or_else(|| id.to_owned(), |name| format!("{id} · {name}"))
}

// Within inline or dotted tables, keep new entries inline so the surrounding
// table never needs a second TOML header.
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

pub(super) fn write(doc: &mut DocumentMut, id: &str, rule: &Rule) -> Option<()> {
    let clear = rule == &Rule::default();
    if !clear {
        let apps = child(doc.as_item_mut(), "app-launch", false)?;
        let table = child(apps, id, true)?.as_table_like_mut()?;
        set(table, "floating", rule.floating.then(|| value(true)));
        set(table, "workspace", rule.workspace.as_deref().map(value));
    }
    // Every scoped entry replaces the whole shared rule, even an empty mask.
    for scope in SCOPES.iter().filter(|scope| clear || !scope.is_empty()) {
        if let Some(apps) = scope
            .iter()
            .try_fold(doc.as_table_mut() as &mut dyn TableLike, |table, key| {
                table.get_mut(key)?.as_table_like_mut()
            })
            .and_then(|table| table.get_mut("app-launch"))
            .and_then(Item::as_table_like_mut)
        {
            apps.remove(id);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_config::{ParseOptions, parse_config_str};

    #[test]
    fn editing_one_rule_shares_it_and_preserves_other_overrides() -> Result<(), toml_edit::TomlError>
    {
        let mut doc: DocumentMut = "config-version = 2
app-launch.Player.workspace = 'A'
os.macos.app-launch.Player.floating = true
os.linux.wayland.app-launch.Player.workspace = 'M'
os.linux.wayland.workspace-labels.M = 'Music'
[os.linux.kde.app-launch.Player]
[os.windows]
app-launch = { Player = {}, Other = { floating = true } } # keep
"
        .parse()?;
        assert_eq!(ids(&doc), ["Player", "Other"]);
        let profile = TargetProfile::LinuxGnome;
        let mut rule = effective(&doc, profile, "Player");
        assert_eq!(rule.workspace.as_deref(), Some("M"));
        assert_eq!(label(&doc, profile, "M"), "M · Music");
        assert_eq!(
            effective(&doc, TargetProfile::LinuxKde, "Player"),
            Rule::default()
        );
        assert!(effective(&doc, profile, "Other").floating);
        rule.floating = true;
        assert_eq!(write(&mut doc, "Player", &rule), Some(()));
        let source = doc.to_string();
        assert!(source.contains("Other = { floating = true }"));
        assert!(source.contains("# keep"));
        let parsed = parse_config_str(&source, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for config in parsed.profiles.values() {
            let player = &config.app_launch["Player"];
            assert!(player.floating && player.workspace.is_some());
            assert_eq!(
                player.workspace,
                parsed.profiles[&profile].app_launch["Player"].workspace
            );
        }
        assert!(parsed.profiles[&TargetProfile::Windows].app_launch["Other"].floating);
        assert!(!parsed.profiles[&profile].app_launch.contains_key("Other"));
        Ok(())
    }

    #[test]
    fn clearing_removes_shared_and_scoped_entries_including_masks()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = "app-launch.Player.workspace = 'M'\nos.linux.x11.app-launch.Player.floating = true\n[os.linux.gnome.app-launch.Player]\n".parse()?;
        assert_eq!(write(&mut doc, "Player", &Rule::default()), Some(()));
        assert_eq!(ids(&doc.to_string().parse()?), Vec::<&str>::new());
        Ok(())
    }

    #[test]
    fn shared_edit_round_trips_literal_ids_and_preserves_callbacks()
    -> Result<(), toml_edit::TomlError> {
        let source = "[[on-window-detected]]\nrun = 'layout float'\n";
        let mut doc: DocumentMut = source.parse()?;
        let id = "org.example.\"App\"";
        let rule = Rule {
            floating: true,
            workspace: Some("M".into()),
        };
        assert_eq!(write(&mut doc, id, &rule), Some(()));
        let mut parsed: DocumentMut = doc.to_string().parse()?;
        assert_eq!(effective(&parsed, TargetProfile::MacOs, id), rule);
        assert_eq!(write(&mut parsed, id, &Rule::default()), Some(()));
        assert_eq!(parsed.to_string(), source);
        Ok(())
    }
}
