//! Append or remove individual shared literal-title callbacks without rewriting other rules.
use super::{Rule, active_scope};
use crate::settings::preferences::escape_regex_literal;
use aero_cli_args::{ParsedCmd, Shell, parse_shell_commands};
use aero_config::{TargetProfile, compile_case_insensitive_regex, simple_app_launch_shell};
use toml_edit::{
    Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike, Value, value,
};

const CALLBACKS: &str = "on-window-detected";
const TITLE: &str = "window-title-regex-substring";
const INVALID: &str = "Invalid on-window-detected list. Fix it in TOML first.";
const BAD_PATTERN: &str = "Choose a shorter title to match.";
const BAD_WORKSPACE: &str =
    "This workspace can't be used in a window rule. Choose another workspace.";

#[derive(Debug, Copy, Clone, Default, Eq, PartialEq)]
pub(super) enum Match {
    #[default]
    Contains,
    Equals,
    StartsWith,
}

impl Match {
    fn source(self, text: &str) -> Result<String, &'static str> {
        if text.trim().is_empty() || text.chars().any(char::is_control) {
            return Err("Enter title text without control characters.");
        }
        let literal = escape_regex_literal(text);
        Ok(match self {
            Self::Contains => literal,
            Self::Equals => format!("^{literal}$"),
            Self::StartsWith => format!("^{literal}"),
        })
    }

    pub(super) fn pattern(self, text: &str) -> Result<impl Fn(&str) -> bool + use<>, &'static str> {
        let re = compile_case_insensitive_regex(&self.source(text)?).map_err(|_| BAD_PATTERN)?;
        Ok(move |title: &str| re.is_match(title))
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct SavedTitle {
    pub app_id: String,
    pub kind: Match,
    pub text: String,
    pub rule: Rule,
    index: usize,
    original: String,
}

fn literal_title(source: &str) -> Option<(Match, String)> {
    let mut chars = source.chars().peekable();
    let mut kind = if chars.next_if_eq(&'^').is_some() {
        Match::StartsWith
    } else {
        Match::Contains
    };
    let mut text = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => text.push(chars.next()?),
            '$' if chars.peek().is_none() && kind == Match::StartsWith => kind = Match::Equals,
            ch => text.push(ch),
        }
    }
    // Only accept the writer's exact escaping, not arbitrary regular expressions.
    (kind.source(&text).ok()? == source).then_some((kind, text))
}

fn title_actions(run: &Item) -> Option<Rule> {
    let mut rule = Rule::default();
    let mut apply = |raw: &str| {
        let ParsedCmd::Cmd(shell @ Shell::Cmd(_)) = parse_shell_commands(raw, false, false) else {
            return None;
        };
        let action = simple_app_launch_shell(&shell)?;
        if let Some(workspace) = action.workspace {
            if rule.workspace.is_some() || workspace.as_str().chars().any(char::is_control) {
                return None;
            }
            rule.workspace = Some(workspace.as_str().to_owned());
        } else if action.floating && !rule.floating {
            rule.floating = true;
        } else {
            return None;
        }
        Some(())
    };
    if let Some(raw) = run.as_str() {
        apply(raw)?;
    } else {
        let actions = run.as_array()?;
        if !(1..=2).contains(&actions.len()) {
            return None;
        }
        for action in actions {
            apply(action.as_str()?)?;
        }
    }
    Some(rule)
}

fn saved_title(index: usize, item: &Item) -> Option<SavedTitle> {
    let table = item.as_table_like()?;
    let matcher = table.get("if")?.as_table_like()?;
    if table.len() != 2 || matcher.len() != 2 {
        return None;
    }
    let app_id = matcher.get("app-id")?.as_str()?;
    if app_id.trim().is_empty() || app_id.chars().any(char::is_control) {
        return None;
    }
    let (kind, text) = literal_title(matcher.get(TITLE)?.as_str()?)?;
    Some(SavedTitle {
        app_id: app_id.to_owned(),
        kind,
        text,
        rule: title_actions(table.get("run")?)?,
        index,
        original: item.to_string(),
    })
}

pub(super) fn saved_titles(doc: &DocumentMut) -> Vec<SavedTitle> {
    let Some(callbacks) = doc.get(CALLBACKS) else {
        return Vec::new();
    };
    // Item indexing covers both inline arrays and arrays of tables, including hidden rows.
    (0..)
        .map_while(|i| callbacks.get(i))
        .enumerate()
        .filter_map(|(index, item)| saved_title(index, item))
        .collect()
}

pub(super) fn remove_title(doc: &mut DocumentMut, saved: &SavedTitle) -> bool {
    let Some(callbacks) = doc.get_mut(CALLBACKS) else {
        return false;
    };
    let current = callbacks
        .get(saved.index)
        .and_then(|item| saved_title(saved.index, item));
    if current.as_ref() != Some(saved) {
        return false;
    }
    match callbacks {
        Item::ArrayOfTables(tables) => {
            tables.remove(saved.index);
            if tables.is_empty() {
                doc.remove(CALLBACKS);
            }
        }
        Item::Value(Value::Array(array)) => {
            array.remove(saved.index);
        }
        _ => return false,
    }
    true
}

fn workspace_command(workspace: &str) -> Result<String, &'static str> {
    // Embedded shell quotes are literal and cannot be escaped. `--` selects a direct target.
    let quote = ['\'', '"']
        .into_iter()
        .find(|q| !workspace.contains(*q))
        .ok_or(BAD_WORKSPACE)?;
    let command = format!("move-node-to-workspace -- {quote}{workspace}{quote}");
    let ParsedCmd::Cmd(shell @ Shell::Cmd(_)) = parse_shell_commands(&command, false, false) else {
        return Err(BAD_WORKSPACE);
    };
    let target = simple_app_launch_shell(&shell)
        .and_then(|rule| rule.workspace)
        .ok_or(BAD_WORKSPACE)?;
    if workspace.chars().any(char::is_control) || target.as_str() != workspace {
        return Err(BAD_WORKSPACE);
    }
    Ok(command)
}

fn has_override(doc: &DocumentMut, profile: TargetProfile) -> bool {
    let mut table = doc.as_item();
    for key in active_scope(profile) {
        let Some(next) = table.get(key) else {
            return false;
        };
        table = next;
        if table.get(CALLBACKS).is_some()
            || (*key == "linux"
                && matches!(profile, TargetProfile::LinuxGnome | TargetProfile::LinuxKde)
                && table
                    .get("wayland")
                    .and_then(|w| w.get(CALLBACKS))
                    .is_some())
        {
            return true;
        }
    }
    false
}

pub(super) fn write_title(
    doc: &mut DocumentMut,
    profile: TargetProfile,
    app_id: &str,
    kind: Match,
    text: &str,
    rule: &Rule,
) -> Result<(), &'static str> {
    if app_id.trim().is_empty() || app_id.chars().any(char::is_control) {
        return Err("Choose a window with a valid app ID.");
    }
    if has_override(doc, profile) {
        return Err("Platform-specific window rules replace shared rules here. Edit TOML instead.");
    }
    let source = kind.source(text)?;
    compile_case_insensitive_regex(&source).map_err(|_| BAD_PATTERN)?;
    let mut run = Array::new();
    if rule.floating {
        run.push("layout floating");
    }
    if let Some(ws) = &rule.workspace {
        run.push(workspace_command(ws)?);
    }
    if run.is_empty() {
        return Err("Choose a workspace or turn on Start floating.");
    }
    let mut condition = InlineTable::new();
    condition.insert("app-id", app_id.into());
    condition.insert(TITLE, source.as_str().into());
    let mut entry = Table::new();
    entry.insert("if", value(condition));
    entry.insert("run", value(run));

    // Compare literal pattern sources with the same Unicode folding used at runtime.
    let same_source = Match::Equals.pattern(&source)?;
    let check = |table: &dyn TableLike| {
        if table.get("os").is_none()
            && let Some(matcher) = table.get("if").and_then(Item::as_table_like)
            && matcher.len() == 1
            && matcher.get("app-id").and_then(Item::as_str) == Some(app_id)
            && table.get("check-further-callbacks").and_then(Item::as_bool) != Some(true)
        {
            return Err(
                "An earlier app rule stops title matching. In Edit TOML, place the title rule first or enable check-further-callbacks on the app rule.",
            );
        }
        if table.get("os").is_none()
            && let Some(matcher) = table.get("if").and_then(Item::as_table_like)
            && matcher.len() == 2
            && matcher.get("app-id").and_then(Item::as_str) == Some(app_id)
            && matcher
                .get(TITLE)
                .and_then(Item::as_str)
                .is_some_and(&same_source)
        {
            return Err(
                "An earlier rule has the same app and title match. Edit it in TOML instead.",
            );
        }
        Ok(())
    };
    match doc
        .entry(CALLBACKS)
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
    {
        Item::ArrayOfTables(tables) => {
            for table in tables.iter() {
                check(table)?;
            }
            tables.push(entry);
        }
        Item::Value(Value::Array(array)) => {
            for item in array.iter() {
                check(item.as_inline_table().ok_or(INVALID)?)?;
            }
            array.push(entry.into_inline_table());
        }
        _ => return Err(INVALID),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_config::{
        ParseOptions, WindowDetectedMatcher, parse_config_str, simple_app_launch_shell,
    };

    const PROFILE: TargetProfile = TargetProfile::LinuxKde;
    const FLOAT: Rule = Rule {
        floating: true,
        workspace: None,
    };

    #[test]
    fn saved_title_and_preview_match_the_same_literal_on_every_profile()
    -> Result<(), Box<dyn std::error::Error>> {
        let text = r#"Ω (a+b) \d.*[$^]?|{1}"'"#;
        let app = r#"app."'"#;
        for (kind, prefix, suffix) in [
            (Match::Contains, true, true),
            (Match::Equals, false, false),
            (Match::StartsWith, false, true),
        ] {
            let mut doc = DocumentMut::new();
            let rule = Rule {
                floating: true,
                workspace: Some("Dev's;#2".into()),
            };
            write_title(&mut doc, PROFILE, app, kind, text, &rule)?;
            let parsed = parse_config_str(
                &doc.to_string(),
                &ParseOptions {
                    merge_defaults: true,
                    ..ParseOptions::default()
                },
            );
            assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
            assert_eq!(parsed.profiles.len(), 5);
            let preview = kind.pattern(text)?;
            assert!(
                write_title(&mut doc, PROFILE, app, kind, &text.to_lowercase(), &FLOAT).is_err()
            );
            for cfg in parsed.profiles.values() {
                let [cb] = cfg.on_window_detected.as_slice() else {
                    panic!("expected one callback")
                };
                let WindowDetectedMatcher::Legacy(matcher) = &cb.matcher else {
                    panic!("expected legacy matcher")
                };
                assert_eq!(matcher.app_id.as_deref(), Some(app));
                let re = compile_case_insensitive_regex(
                    matcher
                        .window_title_regex_substring
                        .as_deref()
                        .ok_or("missing title")?,
                )?;
                for (title, expected) in [
                    (text.to_lowercase(), true),
                    (format!("x{text}"), prefix),
                    (format!("{text}x"), suffix),
                    ("anything".into(), false),
                ] {
                    assert_eq!(preview(&title), expected);
                    assert_eq!(re.is_match(&title), expected);
                }
                let placement = simple_app_launch_shell(&cb.run).ok_or("invalid actions")?;
                assert!(placement.floating);
                assert_eq!(
                    placement.workspace.ok_or("missing workspace")?.as_str(),
                    "Dev's;#2"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn appends_in_place_without_rewriting_existing_callbacks_or_preferences()
    -> Result<(), Box<dyn std::error::Error>> {
        for original in [
            "on-window-detected = [{ if = { app-id = 'other' }, run = 'layout floating' }] # keep\n",
            "[[on-window-detected]]\nif.app-id = 'other' # keep\nrun = 'layout floating'\n",
        ] {
            let mut doc = format!("{original}\n[app-launch.Player]\nworkspace = 'Old' # retain\n")
                .parse::<DocumentMut>()?;
            let rule = Rule {
                workspace: Some("New".into()),
                floating: false,
            };
            write_title(&mut doc, PROFILE, "Player", Match::Contains, "Movie", &rule)?;
            let saved = doc.to_string();
            assert!(saved.contains("# keep") && saved.contains("workspace = 'Old' # retain"));
            let parsed = parse_config_str(
                &saved,
                &ParseOptions {
                    merge_defaults: true,
                    ..ParseOptions::default()
                },
            );
            assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
            let [old, new] = parsed.active_config().on_window_detected.as_slice() else {
                panic!("expected two callbacks")
            };
            assert!(old.simple_app_launch_rule().is_some());
            assert!(new.simple_app_launch_rule().is_none());
            let placement = simple_app_launch_shell(&new.run).ok_or("invalid actions")?;
            assert!(!placement.floating);
            assert_eq!(
                placement.workspace.ok_or("missing workspace")?.as_str(),
                "New"
            );
            assert!(
                write_title(
                    &mut doc,
                    PROFILE,
                    "Player",
                    Match::Contains,
                    "Movie",
                    &FLOAT
                )
                .is_err()
            );
            assert_eq!(doc.to_string(), saved);
        }
        Ok(())
    }

    #[test]
    fn stopping_app_rule_cannot_be_hidden_by_adding_a_title()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc: DocumentMut =
            "[[on-window-detected]]\nif.app-id='steam'\nrun='layout floating'\n".parse()?;
        let original = doc.to_string();
        assert!(
            write_title(
                &mut doc,
                TargetProfile::LinuxKde,
                "steam",
                Match::Contains,
                "Friends",
                &Rule {
                    workspace: Some("C".into()),
                    floating: false
                }
            )
            .is_err()
        );
        assert_eq!(doc.to_string(), original);
        Ok(())
    }

    #[test]
    fn saved_titles_round_trip_escaped_literals_and_remove_only_the_selected_callback()
    -> Result<(), Box<dyn std::error::Error>> {
        for original in [
            "on-window-detected = [{ run = 'focus left' }] # keep\n",
            "[[on-window-detected]]\nrun = 'focus left' # keep\n",
        ] {
            for (kind, text) in [
                (Match::Contains, r"^Ω.*\d+$"),
                (Match::Equals, r"a(b)[c]?|$\"),
                (Match::StartsWith, r"^a\$"),
            ] {
                let mut doc: DocumentMut = original.parse()?;
                let rule = Rule {
                    floating: true,
                    workspace: Some("Dev's;#2".into()),
                };
                write_title(&mut doc, PROFILE, "Player", kind, text, &rule)?;
                write_title(&mut doc, PROFILE, "Other", Match::Contains, "Later", &FLOAT)?;
                let mut doc: DocumentMut = doc.to_string().parse()?;
                let saved = saved_titles(&doc);
                let [first, second] = saved.as_slice() else {
                    panic!("expected two visible rules")
                };
                assert_eq!(first.app_id, "Player");
                assert_eq!(first.kind, kind);
                assert_eq!(first.text, text);
                assert_eq!(first.rule, rule);
                assert!(remove_title(&mut doc, first));
                let after = doc.to_string();
                assert!(after.contains("focus left") && after.contains("# keep"));
                assert!(!remove_title(&mut doc, second));
                assert!(!remove_title(&mut doc, first));
                assert_eq!(doc.to_string(), after);
                let remaining = saved_titles(&doc);
                assert_eq!(remaining.len(), 1);
                assert_eq!(remaining[0].app_id, "Other");
                assert!(remove_title(&mut doc, &remaining[0]));
                assert_eq!(doc.to_string(), original);
            }
        }
        Ok(())
    }

    #[test]
    fn saved_titles_hide_complex_and_malformed_callbacks_and_reject_stale_identity()
    -> Result<(), toml_edit::TomlError> {
        let original = r"[[on-window-detected]]
if.app-id = 'app'
if.window-title-regex-substring = '^Inbox$'
run = 'layout floating'
";
        let doc: DocumentMut = original.parse()?;
        let saved = saved_titles(&doc);
        assert_eq!(saved.len(), 1);
        for invalid in [
            original.replace("^Inbox$", "Inbox$"),
            original.replace("^Inbox$", r"^In\d+$"),
            original.replace("^Inbox$", r"^Inbox\"),
            original.replace("^Inbox$", "^$"),
            original.replace("'app'", "' '"),
            original.replace("'app'", "7"),
            original.replace("'layout floating'", "['layout floating', 7]"),
            original.replace("layout floating", "layout floating && focus left"),
            original.replace("layout floating", "layout floating; layout floating"),
            original.replace(
                "'layout floating'",
                "['layout floating', 'layout floating']",
            ),
            original.replace("'layout floating'", "[]"),
            original.replace(
                "layout floating",
                "move-node-to-workspace --focus-follows-window 1",
            ),
            format!("{original}if.workspace = '1'"),
            format!("{original}os = 'linux'"),
            format!("{original}check-further-callbacks = true"),
            "on-window-detected = 1".into(),
        ] {
            let mut changed: DocumentMut = invalid.parse()?;
            assert!(saved_titles(&changed).is_empty());
            let before = changed.to_string();
            assert!(!remove_title(&mut changed, &saved[0]));
            assert_eq!(changed.to_string(), before);
        }
        for changed in [
            original.replace("Inbox", "Archive"),
            original.replace("'layout floating'", "['layout floating']"),
        ] {
            let mut doc: DocumentMut = changed.parse()?;
            assert_eq!(saved_titles(&doc).len(), 1);
            assert!(!remove_title(&mut doc, &saved[0]));
            assert_eq!(doc.to_string(), changed);
        }
        Ok(())
    }

    #[test]
    fn narrower_existing_rules_do_not_block_shared_match() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut doc = r"[[on-window-detected]]
os = ['windows']
if.app-id = 'test'
if.window-title-regex-substring = 'Inbox'
run = 'layout floating'
[[on-window-detected]]
if.app-id = 'test'
if.workspace = '1'
if.window-title-regex-substring = 'Inbox'
run = 'layout floating'
"
        .parse::<DocumentMut>()?;
        let before = doc.to_string();
        write_title(&mut doc, PROFILE, "test", Match::Contains, "Inbox", &FLOAT)?;
        assert_eq!(
            doc[CALLBACKS].as_array_of_tables().map(ArrayOfTables::len),
            Some(3)
        );
        let saved = saved_titles(&doc);
        assert_eq!(saved.len(), 1);
        assert!(remove_title(&mut doc, &saved[0]));
        assert_eq!(doc.to_string(), before);
        Ok(())
    }

    #[test]
    fn rejects_invalid_actions_and_shadowed_scopes_without_mutation()
    -> Result<(), toml_edit::TomlError> {
        for source in [
            "[os.linux]\non-window-detected = []",
            "[os.linux.wayland]\non-window-detected = []",
            "[os.linux.kde]\non-window-detected = []",
            "on-window-detected = 1",
        ] {
            let mut doc: DocumentMut = source.parse()?;
            let before = doc.to_string();
            assert!(write_title(&mut doc, PROFILE, "app", Match::Equals, "title", &FLOAT).is_err());
            assert_eq!(doc.to_string(), before);
        }
        let mut doc = DocumentMut::new();
        for rule in [
            Rule::default(),
            Rule {
                floating: true,
                workspace: Some("A'; exec-and-forget evil".into()),
            },
            Rule {
                floating: true,
                workspace: Some("a'\"b".into()),
            },
        ] {
            assert!(write_title(&mut doc, PROFILE, "app", Match::Equals, "title", &rule).is_err());
        }
        assert!(write_title(&mut doc, PROFILE, "app", Match::Equals, " ", &FLOAT).is_err());
        assert!(doc.is_empty());
        Ok(())
    }
}
