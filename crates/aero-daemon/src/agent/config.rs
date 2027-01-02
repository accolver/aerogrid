use aero_config::{DEFAULT_CONFIG_TOML, ParseOptions, TargetProfile, parse_config_str};
use serde::Deserialize;
use serde_json::{Value, json};
use toml_edit::visit::Visit;

use super::{Access, Result};
use crate::config_file::Document;
use crate::{ConfigDiscovery, discover_config_file_from_env};

const LIMIT: u64 = 128 * 1024;

// A table name can be repeated in every descendant's diagnostic, on every
// platform. Charge the full path per entry before constructing those strings.
#[derive(Default)]
struct PathBudget {
    path: usize,
    total: usize,
}

impl<'doc> Visit<'doc> for PathBudget {
    fn visit_table_like_kv(&mut self, key: &'doc str, item: &'doc toml_edit::Item) {
        self.path += key.len() + 1;
        self.total += self.path + 64;
        self.visit_item(item);
        self.path -= key.len() + 1;
    }

    fn visit_value(&mut self, value: &'doc toml_edit::Value) {
        self.total += self.path + 64;
        toml_edit::visit::visit_value(self, value);
    }
}

pub(super) fn defaults() -> Value {
    json!({"toml":DEFAULT_CONFIG_TOML})
}

pub(super) fn validate(access: &Access, toml: &str) -> Result<Value> {
    if toml.len() as u64 > LIMIT {
        return Err("Configuration exceeds 128 KiB".into());
    }
    // Syntax errors go to the standard parser for its normal source spans.
    if let Ok(doc) = toml_edit::ImDocument::parse(toml) {
        let mut budget = PathBudget::default();
        budget.visit_table(doc.as_table());
        if budget.total > 512 * 1024 {
            return Err("Configuration exceeds the expanded key path budget".into());
        }
    }
    let profile = access.profile.unwrap_or(if cfg!(windows) {
        TargetProfile::Windows
    } else if cfg!(target_os = "macos") {
        TargetProfile::MacOs
    } else {
        TargetProfile::LinuxX11
    });
    let parsed = parse_config_str(
        toml,
        &ParseOptions {
            active_profile: profile,
            // Proposals target a native file by default, even on first save.
            // Offline validation must not discover or read the user's files.
            merge_defaults: !access
                .path
                .as_deref()
                .is_some_and(aero_config::is_legacy_aerospace_config_path),
            ..ParseOptions::default()
        },
    );
    let diagnostic_bytes = parsed
        .errors
        .iter()
        .chain(&parsed.warnings)
        .map(|d| d.backtrace.len() + d.message.len() + 256)
        .sum::<usize>();
    if diagnostic_bytes > 512 * 1024 {
        return Err("Diagnostic budget exceeded; validate a smaller section".into());
    }
    let valid = parsed.errors.is_empty();
    Ok(json!({
        "valid":valid, "exitCode":if valid {0} else {2},
        "profiles":TargetProfile::ALL.map(TargetProfile::as_str),
        "activeProfile":profile.as_str(),
        "errors":parsed.errors, "warnings":parsed.warnings,
    }))
}

fn open(access: &Access) -> Result<Document> {
    let path = match discover_config_file_from_env(access.path.as_deref()) {
        ConfigDiscovery::Ambiguous(paths) => {
            return Err(ConfigDiscovery::format_ambiguous_error(&paths));
        }
        ConfigDiscovery::File(path) => Some(std::path::absolute(path).map_err(|e| e.to_string())?),
        ConfigDiscovery::DefaultEmbedded => None,
    };
    Document::load(path.as_deref(), access.path.is_some(), false, Some(LIMIT))
}

pub(super) fn read(access: &Access) -> Result<Value> {
    let doc = open(access)?;
    Ok(json!({
        "path":doc.file, "revision":doc.revision()?,
        "embedded":doc.original.active_path.is_none(), "legacy":doc.is_legacy(),
        "toml":doc.original.raw_toml,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    revision: String,
    toml: Option<String>,
    find: Option<String>,
    replace: Option<String>,
    #[serde(default)]
    apply: bool,
}

pub(super) fn edit(access: &Access, args: Value) -> Result<Value> {
    let edit: Edit = serde_json::from_value(args).map_err(|e| e.to_string())?;
    let doc = open(access)?;
    if doc.is_legacy() {
        return Err(
            "Legacy AeroSpace files are read-only. Make a native copy in Settings first.".into(),
        );
    }
    if doc.revision()? != edit.revision {
        return Err("Configuration changed. Read it again and review the changes.".into());
    }
    let original = &doc.original.raw_toml;
    let candidate = match (edit.toml, edit.find, edit.replace) {
        (Some(raw), None, None) => raw,
        (None, Some(find), Some(replace)) if !find.is_empty() => {
            let (before, after) = original.split_once(&find).ok_or("Text not found")?;
            if after.contains(&find) {
                return Err("Text matches multiple locations. Include more context.".into());
            }
            format!("{before}{replace}{after}")
        }
        _ => {
            return Err(
                "Provide either toml or a unique nonempty find and its replace string".into(),
            );
        }
    };
    let mut result = validate(access, &candidate)?;
    result["path"] = json!(doc.file);
    result["applied"] = json!(false);
    if edit.apply && result["valid"] == true {
        doc.persist_validated(&candidate)?;
        result["applied"] = json!(true);
    } else {
        result["toml"] = json!(candidate);
    }
    Ok(result)
}
