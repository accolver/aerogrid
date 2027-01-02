//! Propagate structured root edits through the existing profile layers.

use aero_config::{KeyMappingConfig, ParseOptions, TargetProfile, parse_config_str};
use toml_edit::{DocumentMut, InlineTable, Item, TableLike, Value};

const ASSIGNMENTS: &str = "workspace-to-monitor-force-assignment";
const LAYERS: &[(&[&str], TargetProfile)] = &[
    (&["linux"], TargetProfile::LinuxX11),
    (&["linux", "wayland"], TargetProfile::LinuxGnome),
    (&["linux", "x11"], TargetProfile::LinuxX11),
    (&["linux", "gnome"], TargetProfile::LinuxGnome),
    (&["linux", "kde"], TargetProfile::LinuxKde),
    (&["macos"], TargetProfile::MacOs),
    (&["windows"], TargetProfile::Windows),
];

struct Change<'a> {
    path: Vec<&'a str>,
    value: Option<&'a Item>,
}

// Keep exact TOML keys (including dots in workspace names) and treat arrays as
// single preferences. A removed table only resets leaves that existed at root.
fn changes<'a>(
    old: Option<&'a Item>,
    new: Option<&'a Item>,
    path: &mut Vec<&'a str>,
    out: &mut Vec<Change<'a>>,
) {
    let left = old.and_then(Item::as_table_like);
    let right = new.and_then(Item::as_table_like);
    if left.is_none() && right.is_none() {
        if old.map(ToString::to_string) != new.map(ToString::to_string) {
            out.push(Change {
                path: path.clone(),
                value: new,
            });
        }
        return;
    }
    let keys = left
        .into_iter()
        .flat_map(TableLike::iter)
        .chain(right.into_iter().flat_map(TableLike::iter))
        .map(|(key, _)| key)
        .collect::<std::collections::BTreeSet<_>>();
    for key in keys {
        if path.is_empty() && matches!(key, "os" | "app-launch" | "window-launch") {
            continue;
        }
        path.push(key);
        changes(
            left.and_then(|t| t.get(key)),
            right.and_then(|t| t.get(key)),
            path,
            out,
        );
        path.pop();
    }
}

fn layer_mut<'a>(doc: &'a mut DocumentMut, path: &[&str]) -> Option<&'a mut Item> {
    path.iter()
        .try_fold(doc.get_mut("os")?, |node, key| node.get_mut(*key))
}

/// A disposable view for ordinary controls. Keep the original OS tree available
/// to readers, but never copy the whole projected root back to disk.
#[cfg(test)]
pub(super) fn active(doc: &DocumentMut, profile: TargetProfile) -> DocumentMut {
    active_with_defaults(doc, profile, false)
}

/// Projects `doc` for `profile`, optionally seeding from embedded `DEFAULT_CONFIG_TOML`
/// when `merge_defaults` is enabled so Preferences, Workspaces, and Automation display true
/// effective values on minimal `.aerogrid.toml` files without clobbering defaults on commit.
pub(super) fn active_with_defaults(
    doc: &DocumentMut,
    profile: TargetProfile,
    merge_defaults: bool,
) -> DocumentMut {
    let mut view = if merge_defaults {
        let default_doc = aero_config::DEFAULT_CONFIG_TOML
            .parse::<DocumentMut>()
            .unwrap_or_default();
        let mut base = project_os_layers(&default_doc, profile);
        base.remove("os");
        base.remove("mode");
        overlay_table_into(&mut base, doc.as_table(), false);
        if let Some(mode) = doc.get("mode") {
            base.insert("mode", mode.clone());
        }
        if let Some(os) = doc.get("os") {
            base.insert("os", os.clone());
        }
        base
    } else {
        doc.clone()
    };
    apply_os_layers_into(&mut view, doc, profile);
    view
}

fn project_os_layers(doc: &DocumentMut, profile: TargetProfile) -> DocumentMut {
    let mut view = doc.clone();
    apply_os_layers_into(&mut view, doc, profile);
    view
}

fn overlay_table_into(view: &mut DocumentMut, table: &dyn TableLike, is_os_layer: bool) {
    for (key, item) in table.iter() {
        if is_os_layer {
            match key {
                "x11" | "wayland" | "gnome" | "kde" | "mode" | "key-mapping" | "app-launch"
                | "window-launch" | "on-window-detected" | "config-version" | "hide-strategy"
                | "hotkey-backend" | "mask-key-vk" | "modal-overlay" | "os" => continue,
                _ => {}
            }
        } else if matches!(key, "os" | "app-launch" | "window-launch" | "mode") {
            continue;
        }
        match key {
            "gaps" | "exec" | "workspace-labels" | "workspace-default-monitor" => {
                let mut leaves = Vec::new();
                changes(None, Some(item), &mut vec![key], &mut leaves);
                for edit in leaves {
                    apply(view.as_item_mut(), &edit.path, edit.value, true);
                }
            }
            // Assignments, arrays and scalar options replace their parent.
            _ => {
                view.insert(key, item.clone());
            }
        }
    }
}

fn apply_os_layers_into(view: &mut DocumentMut, doc: &DocumentMut, profile: TargetProfile) {
    let Some(os) = doc.get("os") else { return };
    for &(path, leaf) in LAYERS {
        let applies = match path {
            ["linux"] => profile.is_linux(),
            ["linux", "wayland"] => {
                matches!(profile, TargetProfile::LinuxGnome | TargetProfile::LinuxKde)
            }
            _ => profile == leaf,
        };
        if !applies {
            continue;
        }
        let Some(layer) = path
            .iter()
            .try_fold(os, |node, key| node.get(*key))
            .and_then(Item::as_table_like)
        else {
            continue;
        };
        overlay_table_into(view, layer, true);
    }
}

/// Diff the editing view, not the stored root: a scoped reset may have no
/// corresponding root key, and a toggle can return to the stored root value.
pub(super) fn commit(before: &DocumentMut, edited: &DocumentMut, target: &mut DocumentMut) {
    let mut edits = Vec::new();
    changes(
        Some(before.as_item()),
        Some(edited.as_item()),
        &mut Vec::new(),
        &mut edits,
    );
    for edit in &edits {
        apply(target.as_item_mut(), &edit.path, edit.value, true);
    }
    propagate(edits, target);
}

pub(super) fn reconcile(before: &DocumentMut, after: &mut DocumentMut) {
    if !after.contains_key("os") {
        return;
    }
    let root = after.clone();
    let mut edits = Vec::new();
    changes(
        Some(before.as_item()),
        Some(root.as_item()),
        &mut Vec::new(),
        &mut edits,
    );
    propagate(edits, after);
}

fn propagate(edits: Vec<Change<'_>>, after: &mut DocumentMut) {
    let (bindings, fields): (Vec<_>, Vec<_>) = edits
        .into_iter()
        .partition(|edit| matches!(edit.path.as_slice(), ["mode", _, "binding", _]));
    for &(path, _) in LAYERS {
        if let Some(layer) = layer_mut(after, path) {
            for edit in &fields {
                if edit.path != ["config-version"] {
                    apply(layer, &edit.path, edit.value, false);
                }
            }
        }
    }
    if bindings.is_empty() {
        return;
    }
    // Resolve after key-mapping edits, and remove the old chord before adding
    // its replacement (renaming between two spellings of the same chord).
    for &(path, profile) in LAYERS {
        if layer_mut(after, path).and_then(|l| l.get("mode")).is_none() {
            continue;
        }
        let mapping = layer_mapping(after, path, profile);
        let Some(modes) = layer_mut(after, path)
            .and_then(|l| l.get_mut("mode"))
            .and_then(Item::as_table_like_mut)
        else {
            continue;
        };
        for edit in bindings
            .iter()
            .filter(|e| e.value.is_none())
            .chain(bindings.iter().filter(|e| e.value.is_some()))
        {
            let [_, name, _, key] = edit.path[..] else {
                continue;
            };
            if let Some(mode) = modes.get_mut(name).and_then(Item::as_table_like_mut) {
                binding(mode, key, edit.value, &mapping, profile);
                if mode.is_empty() {
                    modes.remove(name);
                }
            }
        }
    }
}

fn apply(node: &mut Item, path: &[&str], value: Option<&Item>, create: bool) {
    let inline = node.is_inline_table();
    let dotted = node.as_table().is_some_and(toml_edit::Table::is_dotted);
    let Some(table) = node.as_table_like_mut() else {
        return;
    };
    let Some((&key, rest)) = path.split_first() else {
        return;
    };
    if rest.is_empty() {
        if create || table.contains_key(key) {
            replace(table, key, value);
        }
        return;
    }
    if create && value.is_some() && !table.contains_key(key) {
        let child = if inline {
            toml_edit::value(InlineTable::new())
        } else {
            let mut child = toml_edit::Table::new();
            child.set_implicit(key != ASSIGNMENTS);
            child.set_dotted(dotted);
            Item::Table(child)
        };
        table.insert(key, child);
    }
    let Some(child) = table.get_mut(key) else {
        return;
    };
    if !create && let (ASSIGNMENTS, [workspace]) = (key, rest) {
        // This table *replaces* its parent. Even a previously absent workspace
        // needs an entry here. Keep empty replacements to avoid reviving pins.
        if let Some(pins) = child.as_table_like_mut() {
            replace(pins, workspace, value);
        }
        if let Some(pins) = child.as_table_mut()
            && pins.is_empty()
            && pins.is_dotted()
        {
            *child = toml_edit::value(InlineTable::new());
        }
        return;
    }
    if value.is_none() && child.as_table_like().is_some_and(TableLike::is_empty) {
        return;
    }
    apply(child, rest, value, create);
    if value.is_none() && child.as_table_like().is_some_and(TableLike::is_empty) {
        table.remove(key);
    }
}

fn replace(table: &mut dyn TableLike, key: &str, item: Option<&Item>) {
    // Keep the override's key, placement and trailing comment. For a reset or
    // an array of tables, let the layer inherit the root directly.
    let Some(mut value) = item.and_then(Item::as_value).cloned() else {
        table.remove(key);
        return;
    };
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *value.decor_mut() = old.decor().clone();
        *old = value;
    } else {
        value.decor_mut().clear();
        table.insert(key, Item::Value(value));
    }
}

fn layer_mapping(doc: &DocumentMut, path: &[&str], profile: TargetProfile) -> KeyMappingConfig {
    // A descendant's aliases must not affect which bindings we edit in a
    // shared ancestor. Use the parser's actual sequential key mapping.
    let mut projected = doc.clone();
    if let Some(linux) = layer_mut(&mut projected, &["linux"]).and_then(Item::as_table_like_mut) {
        match path {
            ["linux"] => {
                linux.remove("x11");
            }
            ["linux", "wayland"] => {
                linux.remove("gnome");
            }
            _ => {}
        }
    }
    parse_config_str(
        &projected.to_string(),
        &ParseOptions {
            active_profile: profile,
            ..ParseOptions::default()
        },
    )
    .active_config()
    .key_mapping
    .clone()
}

fn binding(
    mode: &mut dyn TableLike,
    key: &str,
    value: Option<&Item>,
    mapping: &KeyMappingConfig,
    profile: TargetProfile,
) {
    let id = |s: &str| {
        let (modifiers, logical, physical) = mapping.resolve_binding_key(s).ok()?;
        let code = if profile.is_linux() && !mapping.use_physical_preset {
            logical.unwrap_or(physical)
        } else {
            physical
        };
        Some((modifiers, code))
    };
    let target = id(key);
    let matches = |s: &str| s == key || (target.is_some() && id(s) == target);
    let mut clear = mode.get("clear-bindings").and_then(Item::as_bool) == Some(true)
        || mode.get("unbind").and_then(Item::as_str) == Some("*");
    if let Some(list) = mode.get_mut("unbind").and_then(Item::as_array_mut) {
        clear |= list.iter().any(|v| v.as_str() == Some("*"));
        let count = list.len();
        list.retain(|v| !v.as_str().is_some_and(matches));
        if count != 0 && list.is_empty() {
            mode.remove("unbind");
        }
    }
    // Treat exact `""` (merged-defaults clear) as removing any stale overlay override.
    let effective_value = value.filter(|item| item.as_str() != Some(""));
    // A wildcard must keep suppressing unrelated inherited shortcuts. Rebind
    // only the edited chord after the clear, including grab-and-swallow `[]`.
    if clear && effective_value.is_some() && !mode.contains_key("binding") {
        mode.insert(
            "binding",
            Item::Value(Value::InlineTable(InlineTable::new())),
        );
    }
    let Some(local) = mode.get_mut("binding").and_then(Item::as_table_like_mut) else {
        return;
    };
    let count = local.len();
    let aliases: Vec<_> = local
        .iter()
        .filter(|(s, _)| *s != key && matches(s))
        .map(|(s, _)| s.to_owned())
        .collect();
    for alias in aliases {
        local.remove(&alias);
    }
    if clear || local.contains_key(key) {
        replace(local, key, effective_value);
    }
    if count != 0 && local.is_empty() {
        mode.remove("binding");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_toggle_can_be_switched_off_or_reset() -> Result<(), toml_edit::TomlError> {
        for root in ["", "auto-reload-config = false # root\n"] {
            let source = format!(
                "{root}[os.macos]\nauto-reload-config = true # local\naccordion-padding = 7\n\
                 [os.linux.kde]\nauto-reload-config = true\n"
            );
            let mut target: DocumentMut = source.parse()?;
            let before = active(&target, TargetProfile::MacOs);
            assert_eq!(before["auto-reload-config"].as_bool(), Some(true));
            assert_eq!(before["os"].to_string(), target["os"].to_string());
            let mut edited = before.clone();
            edited["auto-reload-config"] = toml_edit::value(false);
            commit(&before, &edited, &mut target);
            assert!(target.to_string().contains("false # local"));
            assert!(target.to_string().starts_with(root));
            assert!(!target.contains_key("accordion-padding"));
            let parsed = parse_config_str(&target.to_string(), &ParseOptions::default());
            assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
            assert!(parsed.profiles.values().all(|cfg| !cfg.auto_reload_config));

            let mut reset: DocumentMut = source.parse()?;
            edited.remove("auto-reload-config");
            commit(&before, &edited, &mut reset);
            assert!(!reset.to_string().contains("auto-reload-config"));
            assert_eq!(
                reset["os"]["macos"]["accordion-padding"].as_integer(),
                Some(7)
            );
        }
        Ok(())
    }

    #[test]
    fn active_collections_follow_layer_semantics_and_commit_only_edits()
    -> Result<(), toml_edit::TomlError> {
        let mut target: DocumentMut = r"
workspace-labels.'1' = 'One'
workspace-to-monitor-force-assignment.'1' = 'main'
[os.linux]
gaps.outer.top = 5
exec.env-vars.EDITOR = 'vim'
workspace-labels.'M.1' = 'Old'
[os.linux.wayland]
gaps.outer.top = 7
workspace-to-monitor-force-assignment.'2' = 'secondary'
[os.linux.gnome]
gaps.outer.top = 8
exec.env-vars.OTHER = 'unrelated' # keep
[os.linux.kde]
gaps.outer.top = 9
workspace-labels.'M.1' = 'Other'
"
        .parse()?;
        let before = active(&target, TargetProfile::LinuxGnome);
        assert_eq!(before["gaps"]["outer"]["top"].as_integer(), Some(8));
        assert_eq!(before["workspace-labels"]["1"].as_str(), Some("One"));
        assert_eq!(before["workspace-labels"]["M.1"].as_str(), Some("Old"));
        assert!(before[ASSIGNMENTS].get("1").is_none());
        assert_eq!(before[ASSIGNMENTS]["2"].as_str(), Some("secondary"));
        let mut edited = before.clone();
        edited["gaps"]["outer"]["top"] = toml_edit::value(12);
        edited["exec"]["env-vars"]["EDITOR"] = toml_edit::value("nano");
        if let Some(labels) = edited["workspace-labels"].as_table_like_mut() {
            labels.remove("M.1");
        }
        commit(&before, &edited, &mut target);
        let text = target.to_string();
        assert!(text.contains("OTHER = 'unrelated' # keep"));
        assert!(!text.contains("M.1"));
        let saved: DocumentMut = text.parse()?;
        assert_eq!(saved["exec"]["env-vars"]["EDITOR"].as_str(), Some("nano"));
        assert!(saved["exec"]["env-vars"].get("OTHER").is_none());
        assert_eq!(saved[ASSIGNMENTS]["1"].as_str(), Some("main"));
        assert!(saved[ASSIGNMENTS].get("2").is_none());
        for &(_, profile) in LAYERS {
            assert_eq!(
                active(&saved, profile)["gaps"]["outer"]["top"].as_integer(),
                Some(12)
            );
        }
        Ok(())
    }

    #[test]
    fn shared_fields_and_reset_preserve_other_overrides() -> Result<(), toml_edit::TomlError> {
        let before: DocumentMut = r"
config-version = 2
accordion-padding = 9
persistent-workspaces = ['1']
gaps.inner.horizontal = 3
workspace-labels.'1' = 'One'
exec.env-vars.EDITOR = 'nano'
workspace-to-monitor-force-assignment.'1' = 'main'
[mode.main.binding]
alt-a = 'workspace 1'
[os.macos]
accordion-padding = 20
workspace-labels = { '1' = 'Old', '2' = 'Two' }
[os.windows]
exec.env-vars.EDITOR = 'win'
exec.env-vars.OTHER = 'untouched' # keep
[os.linux]
accordion-padding = 4
gaps.inner.horizontal = 8
gaps.inner.vertical = 11
[os.linux.x11]
persistent-workspaces = ['3']
[os.linux.wayland]
gaps.inner.horizontal = 7
[os.linux.gnome]
workspace-to-monitor-force-assignment.'2' = 'main'
[os.linux.kde]
accordion-padding = 5
"
        .parse()?;
        let mut after = before.clone();
        after.remove("accordion-padding");
        after["persistent-workspaces"] = toml_edit::value(toml_edit::Array::from_iter(["1", "2"]));
        after["workspace-labels"]["1"] = toml_edit::value("Inbox");
        after["gaps"]["inner"]["horizontal"] = toml_edit::value(6);
        after["exec"]["env-vars"]["EDITOR"] = toml_edit::value("vim");
        after["workspace-to-monitor-force-assignment"]["1"] = toml_edit::value("secondary");
        reconcile(&before, &mut after);
        let text = after.to_string();
        assert!(text.contains("OTHER = 'untouched' # keep"));
        let parsed = parse_config_str(&text, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.profiles.len(), 5);
        for cfg in parsed.profiles.values() {
            assert_eq!(
                cfg.accordion_padding,
                aero_config::SynthesizedConfig::default().accordion_padding
            );
            assert_eq!(cfg.workspace_labels["1"], "Inbox");
            assert_eq!(cfg.exec.env_vars["EDITOR"], "vim");
            assert_eq!(cfg.persistent_workspaces.len(), 2);
            assert!(
                cfg.workspace_to_monitor_force_assignment
                    .keys()
                    .any(|k| k.as_str() == "1")
            );
            assert_eq!(
                cfg.gaps.inner_horizontal,
                parsed.active_config().gaps.inner_horizontal
            );
        }
        let linux = &after["os"]["linux"];
        assert_eq!(linux["gaps"]["inner"]["vertical"].as_integer(), Some(11));
        assert_eq!(
            linux["gnome"]["workspace-to-monitor-force-assignment"]["2"].as_str(),
            Some("main")
        );
        assert_eq!(
            after["os"]["macos"]["workspace-labels"]["2"].as_str(),
            Some("Two")
        );
        Ok(())
    }

    #[test]
    fn chord_edits_survive_aliases_and_clears_without_reviving_other_keys()
    -> Result<(), toml_edit::TomlError> {
        let before: DocumentMut = r"
config-version = 2
[key-mapping.modifier-aliases]
mod = 'alt'
[mode.main.binding]
mod-h = 'focus left'
alt-j = 'focus down'
[os.macos.mode.main]
unbind = ['alt-h', 'alt-j']
[os.windows.mode.main]
clear-bindings = true
[os.linux.mode.main.binding]
alt-h = 'focus up'
alt-k = [] # keep swallowed
[os.linux.wayland.mode.main]
unbind = '*'
[os.linux.kde.mode.main.binding]
mod-h = 'focus down'
"
        .parse()?;
        let mut after = before.clone();
        after["mode"]["main"]["binding"]["mod-h"] = toml_edit::value("focus right");
        reconcile(&before, &mut after);
        let parsed = parse_config_str(&after.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for (profile, cfg) in &parsed.profiles {
            let bindings = &cfg.modes["main"].bindings;
            assert_eq!(
                bindings.len(),
                if *profile == TargetProfile::LinuxX11 {
                    3
                } else {
                    1
                }
            );
            assert!(
                bindings
                    .values()
                    .any(|b| b.commands_description.contains("focus right"))
            );
        }
        let mut deleted = after.clone();
        if let Some(table) = deleted["mode"]["main"]["binding"].as_table_like_mut() {
            table.remove("mod-h");
        }
        reconcile(&after, &mut deleted);
        assert!(deleted.to_string().contains("alt-k = [] # keep swallowed"));
        let parsed = parse_config_str(&deleted.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for cfg in parsed.profiles.values() {
            assert!(
                cfg.modes["main"]
                    .bindings
                    .values()
                    .all(|b| !b.commands_description.contains("focus right"))
            );
        }
        Ok(())
    }
}
