pub mod window;

use std::collections::HashSet;

use aero_cli_args::{ParsedCmd, Shell, parse_shell_commands};
use aero_config::{TargetProfile, simple_app_launch_shell};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value, value};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rule {
    pub floating: bool,
    pub workspace: Option<String>,
}

const SCOPES: &[&[&str]] = &[
    &[],
    &["os", "macos"],
    &["os", "windows"],
    &["os", "linux"],
    &["os", "linux", "x11"],
    &["os", "linux", "wayland"],
    &["os", "linux", "gnome"],
    &["os", "linux", "kde"],
];

fn at<'a>(doc: &'a DocumentMut, scope: &[&str]) -> Option<&'a dyn TableLike> {
    scope
        .iter()
        .try_fold(doc.as_table() as &dyn TableLike, |table, key| {
            table.get(key)?.as_table_like()
        })
}

fn at_mut<'a>(doc: &'a mut DocumentMut, scope: &[&str]) -> Option<&'a mut dyn TableLike> {
    scope
        .iter()
        .try_fold(doc.as_table_mut() as &mut dyn TableLike, |table, key| {
            table.get_mut(key)?.as_table_like_mut()
        })
}

fn callback_entries(item: &Item) -> Vec<Option<&dyn TableLike>> {
    match item {
        Item::ArrayOfTables(arr) => arr.iter().map(|t| Some(t as &dyn TableLike)).collect(),
        Item::Value(Value::Array(arr)) => arr
            .iter()
            .map(|v| v.as_inline_table().map(|t| t as &dyn TableLike))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn parse_run_shell(item: &Item) -> Option<Shell<aero_cli_args::CmdArgs>> {
    if let Some(raw) = item.as_str() {
        return match parse_shell_commands(raw, true, false) {
            ParsedCmd::Cmd(shell) => Some(shell),
            ParsedCmd::Help(_) | ParsedCmd::Failure { .. } => None,
        };
    }
    let arr = item.as_array()?;
    let mut seq = Vec::with_capacity(arr.len());
    for elem in arr {
        let raw = elem.as_str()?;
        match parse_shell_commands(raw, true, false) {
            ParsedCmd::Cmd(shell) => seq.push(shell),
            ParsedCmd::Help(_) | ParsedCmd::Failure { .. } => return None,
        }
    }
    Some(Shell::new_compound(seq, Shell::Seq))
}

fn parse_simple_callback(table: &dyn TableLike) -> Option<(&str, Rule, bool)> {
    for (key, _) in table.iter() {
        if !matches!(key, "if" | "run" | "check-further-callbacks") {
            return None;
        }
    }
    let if_table = table.get("if")?.as_table_like()?;
    if if_table.len() != 1 {
        return None;
    }
    let id = if_table.get("app-id")?.as_str()?;
    if id.trim().is_empty() || id.chars().any(char::is_control) {
        return None;
    }
    let check_further = match table.get("check-further-callbacks") {
        Some(item) => item.as_bool()?,
        None => false,
    };
    let shell = parse_run_shell(table.get("run")?)?;
    let launch = simple_app_launch_shell(&shell)?;
    Some((
        id,
        Rule {
            floating: launch.floating,
            workspace: launch.workspace.map(|ws| ws.as_str().to_owned()),
        },
        check_further,
    ))
}

fn entry_could_match(entry: Option<&dyn TableLike>, id: &str) -> bool {
    let Some(table) = entry else {
        return true;
    };
    let Some(if_table) = table.get("if").and_then(Item::as_table_like) else {
        return true;
    };
    !matches!(if_table.get("app-id").and_then(Item::as_str), Some(other) if other != id)
}

fn non_simple_could_match_and_stop(entry: Option<&dyn TableLike>, id: &str) -> bool {
    let Some(table) = entry else {
        return true;
    };
    if table.get("check-further-callbacks").and_then(Item::as_bool) == Some(true) {
        return false;
    }
    entry_could_match(Some(table), id)
}

struct UnifiableEntry<'a> {
    index: usize,
    id: &'a str,
    rule: Rule,
    check_further: bool,
}

fn unifiable_entries(item: &Item) -> Vec<UnifiableEntry<'_>> {
    let entries = callback_entries(item);
    let parsed: Vec<Option<(&str, Rule, bool)>> = entries
        .iter()
        .map(|entry| entry.and_then(parse_simple_callback))
        .collect();
    let mut candidates = Vec::new();
    let mut pinned_ids = HashSet::new();
    for (i, maybe_simple) in parsed.iter().enumerate() {
        let Some((id, rule, check_further)) = maybe_simple else {
            continue;
        };
        let blocked_before =
            (0..i).any(|j| parsed[j].is_none() && non_simple_could_match_and_stop(entries[j], id));
        if blocked_before {
            continue;
        }
        // If this rule stops further callbacks, deleting it would unblock any
        // trailing non-simple callback that could match `id`.
        let blocks_trailing = !check_further
            && ((i + 1)..entries.len())
                .any(|j| parsed[j].is_none() && entry_could_match(entries[j], id));
        if blocks_trailing {
            pinned_ids.insert(*id);
            continue;
        }
        candidates.push(UnifiableEntry {
            index: i,
            id,
            rule: rule.clone(),
            check_further: *check_further,
        });
    }
    // Never partially unify an `id` chain when a reachable entry for that `id`
    // is pinned as a stop-barrier in the same scope.
    candidates
        .into_iter()
        .filter(|entry| !pinned_ids.contains(entry.id))
        .collect()
}

fn effective_from_callbacks(item: &Item, id: &str) -> Option<Rule> {
    let mut combined: Option<Rule> = None;
    for entry in unifiable_entries(item) {
        if entry.id != id {
            continue;
        }
        let rule = combined.get_or_insert_with(Rule::default);
        if entry.rule.floating {
            rule.floating = true;
        }
        if entry.rule.workspace.is_some() {
            rule.workspace = entry.rule.workspace;
        }
        if !entry.check_further {
            break;
        }
    }
    combined
}

pub fn callback_workspaces(item: &Item) -> Vec<String> {
    let mut stopped = HashSet::new();
    let mut workspaces = Vec::new();
    for entry in unifiable_entries(item) {
        if stopped.contains(entry.id) {
            continue;
        }
        if let Some(ws) = entry.rule.workspace {
            workspaces.push(ws);
        }
        if !entry.check_further {
            stopped.insert(entry.id);
        }
    }
    workspaces
}

#[derive(Default)]
pub struct Callbacks<'a> {
    pub launch_ids: HashSet<&'a str>,
    pub custom: Vec<(&'static [&'static str], Option<&'a dyn TableLike>)>,
}

impl std::fmt::Debug for Callbacks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callbacks")
            .field("launch_ids", &self.launch_ids)
            .field("custom_count", &self.custom.len())
            .finish()
    }
}

// Use the writer's exact eligibility check, including rules pinned by callback order.
pub fn callbacks(doc: &DocumentMut) -> Callbacks<'_> {
    let mut result = Callbacks::default();
    for &scope in SCOPES {
        let Some(item) = at(doc, scope).and_then(|t| t.get("on-window-detected")) else {
            continue;
        };
        let mut launch = unifiable_entries(item).into_iter().peekable();
        for (index, table) in callback_entries(item).into_iter().enumerate() {
            if let Some(entry) = launch.next_if(|entry| entry.index == index) {
                result.launch_ids.insert(entry.id);
            } else {
                result.custom.push((scope, table));
            }
        }
    }
    result
}

pub fn ids(doc: &DocumentMut) -> Vec<&str> {
    let mut seen = HashSet::new();
    let app_launch_ids = SCOPES
        .iter()
        .filter_map(|scope| at(doc, scope)?.get("app-launch")?.as_table_like())
        .flat_map(|apps| apps.iter().map(|(id, _)| id));
    let callback_ids = SCOPES
        .iter()
        .filter_map(|scope| at(doc, scope)?.get("on-window-detected"))
        .flat_map(|callbacks| unifiable_entries(callbacks).into_iter().map(|e| e.id));
    app_launch_ids
        .chain(callback_ids)
        .filter(|id| seen.insert(*id))
        .collect()
}

pub fn active_scope(profile: TargetProfile) -> &'static [&'static str] {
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

fn parent_layers(scope: &[&str]) -> Vec<&'static [&'static str]> {
    let mut parents = Vec::new();
    if scope.is_empty() {
        return parents;
    }
    parents.push(&[][..]);
    if scope.len() > 2 && scope[0] == "os" && scope[1] == "linux" {
        parents.push(&["os", "linux"]);
        if matches!(scope[2], "gnome" | "kde") {
            parents.push(&["os", "linux", "wayland"]);
        }
    }
    parents
}

pub fn overridden(doc: &DocumentMut, scope: &[&str], table: &dyn TableLike) -> bool {
    let Some((id, _, _)) = parse_simple_callback(table) else {
        return false;
    };
    std::iter::once(scope)
        .chain(parent_layers(scope))
        .any(|layer| {
            at(doc, layer)
                .and_then(|t| t.get("app-launch"))
                .is_some_and(|apps| apps.get(id).is_some())
        })
}

fn rule_from_app_launch(item: &Item) -> Rule {
    Rule {
        floating: item.get("floating").and_then(Item::as_bool) == Some(true),
        workspace: item
            .get("workspace")
            .and_then(Item::as_str)
            .map(str::to_owned),
    }
}

// The shared writer also removes shadowed entries that are not visible in
// any synthesized profile (for example Linux overridden by X11 and Wayland).
pub(super) fn distinct_override(doc: &DocumentMut, id: &str, active: &Rule) -> bool {
    SCOPES.iter().any(|scope| {
        let Some(table) = at(doc, scope) else {
            return false;
        };
        let explicit = table.get("app-launch").and_then(|apps| apps.get(id));
        if explicit.is_some_and(|item| rule_from_app_launch(item) != *active) {
            return true;
        }
        // A shared explicit rule already supersedes a shared simple callback.
        (!scope.is_empty() || explicit.is_none())
            && table
                .get("on-window-detected")
                .and_then(|item| effective_from_callbacks(item, id))
                .is_some_and(|rule| rule != *active)
    })
}

// Start with what the user sees locally: [app-launch] first, then the single
// highest-precedence local on-window-detected layer. If an ID exists only on
// another platform, expose its first rule too, without migrating on read.
pub fn effective(doc: &DocumentMut, profile: TargetProfile, id: &str) -> Rule {
    let local: Vec<&[&str]> = layers(profile).collect();
    if let Some(item) = local
        .iter()
        .find_map(|layer| at(doc, layer)?.get("app-launch")?.get(id))
    {
        return rule_from_app_launch(item);
    }
    if let Some(callbacks) = local
        .iter()
        .find_map(|layer| at(doc, layer)?.get("on-window-detected"))
        && let Some(rule) = effective_from_callbacks(callbacks, id)
    {
        return rule;
    }
    let other = || {
        SCOPES
            .iter()
            .copied()
            .filter(|scope| !local.contains(scope))
    };
    if let Some(item) = other().find_map(|scope| at(doc, scope)?.get("app-launch")?.get(id)) {
        return rule_from_app_launch(item);
    }
    other()
        .find_map(|scope| effective_from_callbacks(at(doc, scope)?.get("on-window-detected")?, id))
        .unwrap_or_default()
}

pub fn label(doc: &DocumentMut, profile: TargetProfile, id: &str) -> String {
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

pub fn write(doc: &mut DocumentMut, id: &str, rule: &Rule) -> Option<()> {
    let clear = rule == &Rule::default();
    if !clear {
        let apps = child(doc.as_item_mut(), "app-launch", false)?;
        let table = child(apps, id, true)?.as_table_like_mut()?;
        set(table, "floating", rule.floating.then(|| value(true)));
        set(table, "workspace", rule.workspace.as_deref().map(value));
    }
    // Every scoped entry replaces the whole shared rule, even an empty mask.
    for scope in SCOPES.iter().filter(|scope| clear || !scope.is_empty()) {
        if let Some(apps) = at_mut(doc, scope)
            .and_then(|table| table.get_mut("app-launch"))
            .and_then(Item::as_table_like_mut)
        {
            apps.remove(id);
        }
    }
    // Remove unified simple on-window-detected callbacks across all scopes
    // (parent layers first so child scopes know whether a replacement mask
    // must be preserved).
    for &scope in SCOPES {
        let remove_indices: Vec<usize> = at(doc, scope)
            .and_then(|table| table.get("on-window-detected"))
            .map(|callbacks| {
                unifiable_entries(callbacks)
                    .into_iter()
                    .filter(|entry| entry.id == id)
                    .map(|entry| entry.index)
                    .collect()
            })
            .unwrap_or_default();
        if remove_indices.is_empty() {
            continue;
        }
        let preserve_mask = !scope.is_empty()
            && parent_layers(scope).into_iter().any(|parent| {
                at(doc, parent)
                    .and_then(|t| t.get("on-window-detected"))
                    .is_some()
            });
        if let Some(table) = at_mut(doc, scope) {
            let now_empty = match table.get_mut("on-window-detected") {
                Some(Item::ArrayOfTables(arr)) => {
                    for &idx in remove_indices.iter().rev() {
                        arr.remove(idx);
                    }
                    arr.is_empty()
                }
                Some(Item::Value(Value::Array(arr))) => {
                    for &idx in remove_indices.iter().rev() {
                        arr.remove(idx);
                    }
                    arr.is_empty()
                }
                _ => false,
            };
            if now_empty {
                if preserve_mask {
                    table.insert("on-window-detected", value(Array::new()));
                } else {
                    table.remove("on-window-detected");
                }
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

    #[test]
    fn simple_callbacks_unify_and_edit_or_clear_replaces_them_while_keeping_custom_rules()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = r"config-version = 2

[[on-window-detected]]
if.app-id = 'com.spotify.client'
run = 'move-node-to-workspace M'

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
run = 'move-node-to-workspace T'

[[on-window-detected]]
if.app-id = 'com.apple.finder'
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.bitwarden.desktop'
check-further-callbacks = true
run = ['layout floating', 'move-node-to-workspace B']

[[on-window-detected]]
if.app-id = 'com.bitwarden.desktop'
if.window-title-regex-substring = 'Popup'
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.google.Chrome'
if.window-title-regex-substring = 'Meet'
run = 'layout floating'
"
        .parse()?;

        assert_eq!(
            ids(&doc),
            [
                "com.spotify.client",
                "com.todoist.mac.Todoist",
                "com.apple.finder",
                "com.bitwarden.desktop",
            ]
        );
        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "com.spotify.client"),
            Rule {
                floating: false,
                workspace: Some("M".into()),
            }
        );
        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "com.bitwarden.desktop"),
            Rule {
                floating: true,
                workspace: Some("B".into()),
            }
        );

        // Custom rules only show the two title-regex callbacks (zero duplication).
        let groups = callbacks(&doc);
        assert_eq!(groups.custom.len(), 2);
        let titles: Vec<_> = groups
            .custom
            .iter()
            .filter_map(|(_, table)| {
                table
                    .as_ref()?
                    .get("if")?
                    .get("window-title-regex-substring")?
                    .as_str()
            })
            .collect();
        assert_eq!(titles, ["Popup", "Meet"]);
        assert_eq!(groups.launch_ids.len(), 4);

        // Editing Spotify migrates it to [app-launch] and removes its callback.
        assert_eq!(
            write(
                &mut doc,
                "com.spotify.client",
                &Rule {
                    floating: true,
                    workspace: Some("M".into()),
                },
            ),
            Some(())
        );
        // Clearing Finder removes its callback without adding [app-launch].
        assert_eq!(
            write(&mut doc, "com.apple.finder", &Rule::default()),
            Some(())
        );

        let source = doc.to_string();
        assert!(!source.contains("com.apple.finder"));
        assert!(source.contains("Popup"));
        assert!(source.contains("Meet"));

        let parsed = parse_config_str(&source, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let mac = &parsed.profiles[&TargetProfile::MacOs];
        assert!(mac.app_launch["com.spotify.client"].floating);
        assert_eq!(
            mac.app_launch["com.spotify.client"]
                .workspace
                .as_ref()
                .map(aero_cli_args::LogicalWorkspaceName::as_str),
            Some("M")
        );
        assert!(!mac.app_launch.contains_key("com.apple.finder"));
        assert_eq!(mac.on_window_detected.len(), 4);
        Ok(())
    }

    #[test]
    fn inline_array_callbacks_unify_and_clear_cleanly() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = r#"config-version = 2
on-window-detected = [
    { if = { app-id = "org.example.One" }, run = "layout floating" },
    { if = { app-id = "org.example.Two" }, os = "macos", run = "layout floating" },
]
"#
        .parse()?;
        assert_eq!(ids(&doc), ["org.example.One"]);
        assert!(effective(&doc, TargetProfile::MacOs, "org.example.One").floating);
        let groups = callbacks(&doc);
        assert_eq!(groups.custom.len(), 1);
        assert_eq!(
            groups.custom[0]
                .1
                .and_then(|t| t.get("if"))
                .and_then(|m| m.get("app-id"))
                .and_then(Item::as_str),
            Some("org.example.Two")
        );

        assert_eq!(
            write(&mut doc, "org.example.One", &Rule::default()),
            Some(())
        );
        assert_eq!(ids(&doc), Vec::<&str>::new());
        assert!(doc.to_string().contains("org.example.Two"));
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        Ok(())
    }

    #[test]
    fn os_overlay_replacement_mask_preserved_and_no_fallthrough() -> Result<(), toml_edit::TomlError>
    {
        let mut doc: DocumentMut = r"config-version = 2

[[on-window-detected]]
if.app-id = 'Player'
run = 'move-node-to-workspace M'

[[on-window-detected]]
if.app-id = 'Other'
run = 'layout floating'

[[os.macos.on-window-detected]]
if.app-id = 'Player'
run = 'layout floating'
"
        .parse()?;

        // macOS overrides on-window-detected; Other must NOT fall through to root!
        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "Player"),
            Rule {
                floating: true,
                workspace: None,
            }
        );
        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "Other"),
            Rule::default()
        );
        assert!(effective(&doc, TargetProfile::Windows, "Other").floating);

        // Clearing Player empties [os.macos.on-window-detected], while root still has Other.
        // The macOS replacement mask `on-window-detected = []` MUST be preserved!
        assert_eq!(write(&mut doc, "Player", &Rule::default()), Some(()));
        let source = doc.to_string();
        let parsed = parse_config_str(&source, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert!(
            parsed.profiles[&TargetProfile::MacOs]
                .on_window_detected
                .is_empty(),
            "macOS replacement mask lost:\n{source}"
        );
        assert_eq!(
            parsed.profiles[&TargetProfile::Windows]
                .on_window_detected
                .len(),
            1
        );
        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "Other"),
            Rule::default()
        );
        Ok(())
    }

    #[test]
    fn catch_all_barrier_after_simple_rule_prevents_unsafe_unification()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = r#"config-version = 2

[[on-window-detected]]
if.app-id = 'com.example.Blocked'
run = 'move-node-to-workspace M'

[[on-window-detected]]
if.app-id = 'com.example.Safe'
check-further-callbacks = true
run = 'move-node-to-workspace S'

[[on-window-detected]]
if = "true"
run = 'layout floating'
"#
        .parse()?;

        // Blocked has check-further-callbacks = false before a catch-all -> not unifiable.
        // Safe has check-further-callbacks = true -> unifiable!
        assert_eq!(ids(&doc), ["com.example.Safe"]);
        let groups = callbacks(&doc);
        assert_eq!(groups.custom.len(), 2);
        assert_eq!(
            groups.custom[0]
                .1
                .and_then(|t| t.get("if"))
                .and_then(|m| m.get("app-id"))
                .and_then(Item::as_str),
            Some("com.example.Blocked")
        );
        assert_eq!(
            groups.custom[1]
                .1
                .and_then(|t| t.get("if"))
                .and_then(Item::as_str),
            Some("true")
        );

        // Clearing Blocked must NOT remove the non-unifiable callback.
        assert_eq!(
            write(&mut doc, "com.example.Blocked", &Rule::default()),
            Some(())
        );
        assert!(doc.to_string().contains("com.example.Blocked"));
        Ok(())
    }

    #[test]
    fn cross_os_app_launch_does_not_shadow_active_callbacks() -> Result<(), toml_edit::TomlError> {
        let doc: DocumentMut = r"config-version = 2

[[on-window-detected]]
if.app-id = 'Player'
run = 'move-node-to-workspace M'

[os.windows.app-launch.Player]
floating = true
"
        .parse()?;

        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "Player"),
            Rule {
                floating: false,
                workspace: Some("M".into()),
            }
        );
        assert_eq!(
            effective(&doc, TargetProfile::Windows, "Player"),
            Rule {
                floating: true,
                workspace: None,
            }
        );
        Ok(())
    }

    #[test]
    fn trailing_matching_callback_pins_stop_barrier_and_prevents_partial_unification()
    -> Result<(), toml_edit::TomlError> {
        // Trailing title-only or same-app-id callback must pin preceding stop-barriers
        // and exclude the whole chain for that app-id from partial unification.
        let mut doc: DocumentMut = r"config-version = 2

[[on-window-detected]]
if.app-id = 'com.example.App'
check-further-callbacks = true
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.example.App'
run = 'move-node-to-workspace 2'

[[on-window-detected]]
if.app-id = 'com.example.App'
if.window-title-regex-substring = 'Popup'
run = 'move-node-to-workspace Q'

[[on-window-detected]]
if.app-id = 'com.other.Safe'
run = 'move-node-to-workspace 3'
"
        .parse()?;

        assert_eq!(ids(&doc), ["com.other.Safe"]);
        assert_eq!(
            effective(&doc, TargetProfile::MacOs, "com.example.App"),
            Rule::default()
        );
        // Clearing `com.example.App` must NOT delete its stop-barrier callbacks.
        assert_eq!(
            write(&mut doc, "com.example.App", &Rule::default()),
            Some(())
        );
        let text = doc.to_string();
        assert!(text.contains("move-node-to-workspace 2"), "{text}");
        assert!(text.contains("Popup"), "{text}");
        Ok(())
    }

    #[test]
    fn preceding_matching_non_simple_callback_blocks_later_simple_unification()
    -> Result<(), toml_edit::TomlError> {
        let doc: DocumentMut = r"config-version = 2

[[on-window-detected]]
if.app-id = 'com.example.App'
if.window-title-regex-substring = 'Popup'
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.example.App'
run = 'move-node-to-workspace 2'
"
        .parse()?;

        assert_eq!(ids(&doc), Vec::<&str>::new());
        Ok(())
    }

    #[test]
    fn nested_linux_overlay_preserves_empty_callback_replacement_mask()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = r"config-version = 2

[[os.linux.wayland.on-window-detected]]
if.app-id = 'com.other.Wayland'
run = 'exec-and-forget true'

[[os.linux.gnome.on-window-detected]]
if.app-id = 'com.example.Gnome'
run = 'layout floating'
"
        .parse()?;

        assert_eq!(
            write(&mut doc, "com.example.Gnome", &Rule::default()),
            Some(())
        );
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        // GNOME must NOT resurrect Wayland's callback after clearing its only simple rule.
        assert_eq!(
            parsed.profiles[&TargetProfile::LinuxGnome]
                .on_window_detected
                .len(),
            0
        );
        assert_eq!(
            parsed.profiles[&TargetProfile::LinuxKde]
                .on_window_detected
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn callback_workspaces_skips_shadowed_simple_entries() -> Result<(), toml_edit::TomlError> {
        let doc: DocumentMut = r"config-version = 2

[[on-window-detected]]
if.app-id = 'com.example.App'
run = 'move-node-to-workspace 2'

[[on-window-detected]]
if.app-id = 'com.example.App'
run = 'move-node-to-workspace DEAD'
"
        .parse()?;
        let Some(item) = doc.get("on-window-detected") else {
            panic!("on-window-detected present");
        };
        assert_eq!(callback_workspaces(item), ["2"]);
        Ok(())
    }
}
