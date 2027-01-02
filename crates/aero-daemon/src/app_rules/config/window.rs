//! Read and edit exact-title launch rules without generating callback shell text.
use std::collections::BTreeMap;

use aero_config::{TargetProfile, WindowLaunchLayout, WindowLaunchRule};
use toml_edit::{DocumentMut, Item, value};

use super::{SCOPES, at, at_mut, child, layers, set};

const KEY: &str = "window-launch";

/// Mirror the runtime's narrow placement-only exception for the custom rule summary.
#[must_use]
pub fn overrides(
    doc: &DocumentMut,
    profile: TargetProfile,
    callback_scope: &[&str],
    table: &dyn toml_edit::TableLike,
) -> bool {
    let active = layers(profile)
        .find(|scope| at(doc, scope).is_some_and(|layer| layer.contains_key("on-window-detected")));
    if active != Some(callback_scope) {
        return false;
    }
    if table
        .iter()
        .any(|(key, _)| !matches!(key, "if" | "run" | "check-further-callbacks"))
    {
        return false;
    }
    let Some(condition) = table
        .get("if")
        .and_then(Item::as_table_like)
        .filter(|t| t.len() == 2)
    else {
        return false;
    };
    let (Some(id), Some(pattern)) = (
        condition.get("app-id").and_then(Item::as_str),
        condition
            .get("window-title-regex-substring")
            .and_then(Item::as_str),
    ) else {
        return false;
    };
    let Some(run) = table.get("run").and_then(super::parse_run_shell) else {
        return false;
    };
    let callback = aero_config::WindowDetectedCallback {
        matcher: aero_config::WindowDetectedMatcher::Legacy(aero_config::LegacyWindowMatcher {
            app_id: Some(id.to_owned()),
            window_title_regex_substring: Some(pattern.to_owned()),
            ..Default::default()
        }),
        run,
        os_filter: Vec::new(),
        check_further_callbacks: false,
    };
    layers(profile).any(|scope| {
        at(doc, scope)
            .and_then(|layer| layer.get(KEY)?.get(id)?.as_table_like())
            .is_some_and(|titles| {
                titles
                    .iter()
                    .any(|(title, _)| callback.simple_window_launch_matches(id, title))
            })
    })
}

fn entries<'a>(
    doc: &'a DocumentMut,
    scope: &[&str],
) -> impl Iterator<Item = (&'a str, &'a str, &'a Item)> {
    at(doc, scope)
        .and_then(|table| table.get(KEY)?.as_table_like())
        .into_iter()
        .flat_map(|apps| apps.iter())
        .filter_map(|(app, titles)| Some((app, titles.as_table_like()?)))
        .flat_map(|(app, titles)| titles.iter().map(move |(title, rule)| (app, title, rule)))
}

/// Count each pair once even when multiple profiles override it.
#[must_use]
pub fn count(doc: &DocumentMut) -> usize {
    SCOPES
        .iter()
        .flat_map(|scope| entries(doc, scope))
        .map(|(app, title, _)| (app, title))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// A shared edit replaces any platform-specific copies, including inactive ones.
#[must_use]
pub fn has_overlay(doc: &DocumentMut, id: &str, title: &str) -> bool {
    SCOPES
        .iter()
        .filter(|scope| !scope.is_empty())
        .any(|scope| {
            at(doc, scope)
                .and_then(|t| t.get(KEY)?.get(id)?.get(title))
                .is_some()
        })
}

/// Show the most specific active layer first, falling back to inactive profiles
/// so editing a shared rule never silently overwrites a hidden pair.
#[must_use]
pub fn all(
    doc: &DocumentMut,
    profile: TargetProfile,
) -> BTreeMap<(String, String), WindowLaunchRule> {
    let mut rules = BTreeMap::new();
    for (id, title, item) in layers(profile)
        .chain(SCOPES.iter().copied())
        .flat_map(|scope| entries(doc, scope))
    {
        let layout = match item.get("layout").and_then(Item::as_str) {
            Some("default") => WindowLaunchLayout::Default,
            Some("tiling") => WindowLaunchLayout::Tiling,
            Some("floating") => WindowLaunchLayout::Floating,
            _ => continue,
        };
        let workspace = item
            .get("workspace")
            .and_then(Item::as_str)
            .map(str::to_owned);
        rules
            .entry((id.to_owned(), title.to_owned()))
            .or_insert(WindowLaunchRule { layout, workspace });
    }
    rules
}

/// A saved default/current pair masks an app rule. Only `None` removes the pair.
pub fn write(
    doc: &mut DocumentMut,
    id: &str,
    title: &str,
    rule: Option<&WindowLaunchRule>,
) -> Option<()> {
    if [id, title]
        .iter()
        .any(|key| key.trim().is_empty() || key.chars().any(char::is_control))
    {
        return None;
    }
    if let Some(rule) = rule {
        let apps = child(doc.as_item_mut(), KEY, false)?;
        let titles = child(apps, id, false)?;
        let fields = child(titles, title, true)?.as_table_like_mut()?;
        let layout = match rule.layout {
            WindowLaunchLayout::Default => "default",
            WindowLaunchLayout::Tiling => "tiling",
            WindowLaunchLayout::Floating => "floating",
        };
        set(fields, "layout", Some(value(layout)));
        set(fields, "workspace", rule.workspace.as_deref().map(value));
    }
    for scope in SCOPES
        .iter()
        .filter(|scope| rule.is_none() || !scope.is_empty())
    {
        let Some(layer) = at_mut(doc, scope) else {
            continue;
        };
        let Some(apps) = layer.get_mut(KEY).and_then(Item::as_table_like_mut) else {
            continue;
        };
        let Some(titles) = apps.get_mut(id).and_then(Item::as_table_like_mut) else {
            continue;
        };
        if titles.remove(title).is_some() && titles.is_empty() {
            apps.remove(id);
            if apps.is_empty() {
                layer.remove(KEY);
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_config::{ParseOptions, parse_config_str};

    #[test]
    fn shared_pair_replaces_only_its_overlays_and_keeps_callbacks()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = r"config-version = 2
window-launch = { steam = { Steam = { layout = 'tiling' } } }
[[on-window-detected]]
if.app-id = 'steam'
if.window-title-regex-substring = '^Friends List$'
run = 'layout floating'
[os.linux.window-launch.steam.'Friends List']
layout = 'floating'
workspace = 'S'
[os.linux.kde.window-launch.steam.'Friends List']
layout = 'tiling'
[os.windows.window-launch.steam.Settings]
layout = 'floating' # keep
"
        .parse()?;
        let Some(callback) = doc["on-window-detected"][0].as_table_like() else {
            panic!("expected callback")
        };
        assert!(overrides(&doc, TargetProfile::LinuxKde, &[], callback));
        assert!(!overrides(&doc, TargetProfile::Windows, &[], callback));
        let key = ("steam".to_owned(), "Friends List".to_owned());
        assert_eq!(count(&doc), 3);
        let kde = all(&doc, TargetProfile::LinuxKde);
        let inactive = ("steam".to_owned(), "Settings".to_owned());
        assert_eq!(kde[&inactive].layout, WindowLaunchLayout::Floating);
        assert!(has_overlay(&doc, &inactive.0, &inactive.1));
        assert_eq!(kde[&key].layout, WindowLaunchLayout::Tiling);
        assert!(kde[&key].workspace.is_none());
        assert_eq!(
            all(&doc, TargetProfile::LinuxX11)[&key]
                .workspace
                .as_deref(),
            Some("S")
        );
        let rule = WindowLaunchRule::default();
        assert_eq!(write(&mut doc, &key.0, &key.1, Some(&rule)), Some(()));
        let source = doc.to_string();
        let parsed = parse_config_str(&source, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for cfg in parsed.profiles.values() {
            assert_eq!(cfg.window_launch[&key.0][&key.1], rule);
            assert_eq!(cfg.on_window_detected.len(), 1);
        }
        assert_eq!(write(&mut doc, &key.0, &key.1, None), Some(()));
        assert_eq!(count(&doc), 2);
        assert!(doc.to_string().contains("# keep"));
        assert!(doc.to_string().contains("^Friends List$"));
        assert_eq!(
            write(&mut doc, &inactive.0, &inactive.1, Some(&rule)),
            Some(())
        );
        assert!(!has_overlay(&doc, &inactive.0, &inactive.1));
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for cfg in parsed.profiles.values() {
            assert_eq!(cfg.window_launch[&inactive.0][&inactive.1], rule);
        }
        Ok(())
    }

    #[test]
    fn kde_title_rule_does_not_shadow_a_windows_callback() -> Result<(), toml_edit::TomlError> {
        let doc: DocumentMut = r"config-version = 2
[os.linux.kde.window-launch.steam.'Friends List']
layout = 'tiling'
[[os.windows.on-window-detected]]
if.app-id = 'steam'
if.window-title-regex-substring = '^Friends List$'
run = 'layout floating'
"
        .parse()?;
        let Some(callback) = doc["os"]["windows"]["on-window-detected"][0].as_table_like() else {
            panic!("expected callback")
        };
        assert!(!overrides(
            &doc,
            TargetProfile::LinuxKde,
            &["os", "windows"],
            callback
        ));
        Ok(())
    }

    #[test]
    fn literal_names_are_data_not_commands_or_paths() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = "config-version = 2\n".parse()?;
        let id = "test.app";
        let title = "  [a].* ' \" ; $HOME | %{app-id} 🪟  ";
        let rule = WindowLaunchRule {
            layout: WindowLaunchLayout::Floating,
            workspace: Some("A".into()),
        };
        for bad in ["", " ", "a\nb", "\0"] {
            assert!(write(&mut doc, id, bad, Some(&rule)).is_none());
            assert!(write(&mut doc, bad, title, Some(&rule)).is_none());
        }
        assert_eq!(doc.to_string(), "config-version = 2\n");
        assert_eq!(write(&mut doc, id, title, Some(&rule)), Some(()));
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for cfg in parsed.profiles.values() {
            assert_eq!(cfg.window_launch[id][title], rule);
        }
        assert_eq!(write(&mut doc, id, title, None), Some(()));
        assert_eq!(doc.to_string(), "config-version = 2\n");
        Ok(())
    }
}
