//! Shared Settings rule transformations and guarded local menu edits.
pub mod config;
#[cfg(test)]
mod tests;

use crate::config_file::{Document, Result};
use aero_config::{
    AppLaunchRule, ConfigVersion, ParseConfigResult, ParseOptions, SynthesizedConfig,
    TargetProfile, parse_config_str,
};
use aero_platform::backend::TrayRuleEdit;
use config::Rule;
use std::path::Path;
use toml_edit::DocumentMut;

const PLATFORM: &str = "Platform-specific rule. Edit in Settings.";
const CALLBACK: &str = "Protected callback. Edit in Settings.";
const INVALID: &str = "Invalid configuration. Check Settings.";

fn validate(raw: &str, options: &ParseOptions) -> Result<ParseConfigResult> {
    let parsed = parse_config_str(raw, options);
    if !parsed.errors.is_empty() {
        return Err(INVALID.into());
    }
    if parsed.active_config().version != ConfigVersion::V2 {
        return Err("Upgrade the configuration in Settings.".into());
    }
    Ok(parsed)
}

impl From<AppLaunchRule> for Rule {
    fn from(rule: AppLaunchRule) -> Self {
        Self {
            floating: rule.floating,
            workspace: rule.workspace.map(|name| name.as_str().to_owned()),
        }
    }
}

fn check_shared(doc: &DocumentMut, parsed: &ParseConfigResult, id: &str) -> Result<()> {
    let active = parsed.active_config().effective_app_launch_rule(id);
    // An explicit empty mask and no entry are distinct choices, even if the
    // menu shows both as Off + Current.
    if parsed
        .profiles
        .values()
        .any(|cfg| cfg.effective_app_launch_rule(id) != active)
    {
        return Err(PLATFORM.into());
    }
    let active = Rule::from(active.unwrap_or_default());
    if config::distinct_override(doc, id, &active) {
        return Err(PLATFORM.into());
    }
    if config::effective(doc, TargetProfile::MacOs, id) != active {
        return Err(CALLBACK.into());
    }
    Ok(())
}

fn remove_edited_rule(cfg: &mut SynthesizedConfig, id: &str) {
    cfg.app_launch.remove(id);
    cfg.on_window_detected
        .retain(|cb| cb.simple_app_launch_rule().is_none_or(|(app, _)| app != id));
}

fn check_candidate(
    mut before: ParseConfigResult,
    mut after: ParseConfigResult,
    id: &str,
    rule: &Rule,
) -> Result<()> {
    let expected = (rule != &Rule::default()).then_some(rule);
    for (profile, cfg) in &mut after.profiles {
        if cfg.effective_app_launch_rule(id).map(Rule::from).as_ref() != expected {
            return Err(CALLBACK.into());
        }
        let original = before.profiles.get_mut(profile).ok_or(INVALID)?;
        // The writer removes editable callbacks. A remaining simple callback can
        // still run when a conditional stop doesn't match, even if the effective
        // rule omits it. Changing explicit entry presence toggles its suppression.
        if original.app_launch.contains_key(id) != cfg.app_launch.contains_key(id)
            && cfg.on_window_detected.iter().any(|cb| {
                cb.simple_app_launch_rule()
                    .is_some_and(|(app, _)| app == id)
            })
        {
            return Err(CALLBACK.into());
        }
        remove_edited_rule(original, id);
        remove_edited_rule(cfg, id);
        if original != cfg {
            return Err("Other settings would change. Edit in Settings.".into());
        }
    }
    Ok(())
}

/// Save one daemon-authorized local gesture off the Brain. The returned hash
/// identifies the replacement, not an acknowledgement from the reload path.
pub fn save_inline(
    path: Option<&Path>,
    explicit: bool,
    native_tabs: bool,
    id: &str,
    edit: &TrayRuleEdit,
    permit: impl FnOnce() -> bool,
) -> Result<[u8; 32]> {
    let path = path.ok_or("Create a configuration in Settings first.")?;
    if id.trim().is_empty() || id.chars().any(char::is_control) {
        return Err("App ID unavailable.".into());
    }
    let source = Document::open(Some(path), explicit, native_tabs)
        .map_err(|_| "Configuration unavailable. Reload and try again.")?;
    // The gesture authorizes a path and content hash, not a symlink target.
    // Compare the writer's captured destination, not a second filesystem lookup.
    if !source.has_canonical_path() {
        return Err("Symlink or noncanonical path. Edit in Settings.".into());
    }
    if source.original.content_hash != edit.revision {
        return Err("Configuration changed. Reload and try again.".into());
    }
    if source.is_legacy() {
        return Err("Make an AeroGrid copy in Settings.".into());
    }
    let options = ParseOptions {
        active_profile: TargetProfile::MacOs,
        inherited_env: std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect(),
        running_experimental_native_tabs: Some(native_tabs),
        merge_defaults: source.original.merge_defaults,
    };
    let raw = &source.original.raw_toml;
    let before = validate(raw, &options)?;
    let mut doc = raw.parse::<DocumentMut>().map_err(|_| INVALID)?;
    check_shared(&doc, &before, id)?;
    let rule = Rule {
        floating: edit.floating,
        workspace: edit.workspace.clone(),
    };
    config::write(&mut doc, id, &rule).ok_or(INVALID)?;
    let candidate = doc.to_string();
    check_candidate(before, validate(&candidate, &options)?, id, &rule)?;
    source.persist_guarded(&candidate, permit)?;
    Ok(*blake3::hash(candidate.as_bytes()).as_bytes())
}
