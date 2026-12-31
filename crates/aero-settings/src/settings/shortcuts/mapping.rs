use aero_config::KeyPreset;
use eframe::egui;
use toml_edit::{DocumentMut, Item, Table, Value};

use super::{
    Model, design,
    model::{at, set, table_mut},
    primary, title,
};

#[derive(Default)]
pub(super) struct Mapping {
    draft: Option<(String, String)>,
    error: String,
}

fn preset_name(preset: KeyPreset) -> &'static str {
    match preset {
        KeyPreset::Qwerty => "qwerty",
        KeyPreset::Dvorak => "dvorak",
        KeyPreset::Colemak => "colemak",
    }
}

// Project only the shared mapping fields. aero-config has already merged
// aliases and key codes across the host's complete inheritance chain.
fn edit_mapping(
    doc: &mut DocumentMut,
    model: &Model,
    edit: impl FnOnce(&mut DocumentMut) -> Result<(), String>,
) -> Result<(), String> {
    let mapping = &model.mapping;
    let mut fields = Table::new();
    fields.insert("preset", toml_edit::value(preset_name(mapping.preset)));
    let mut aliases = Table::new();
    for (name, mods) in &mapping.modifier_aliases {
        aliases.insert(name, toml_edit::value(mods.to_canonical_string()));
    }
    fields.insert("modifier-aliases", Item::Table(aliases));
    let mut codes = Table::new();
    for (name, code) in &mapping.key_notation_to_key_code {
        codes.insert(name, toml_edit::value(code.as_str()));
    }
    fields.insert("key-notation-to-key-code", Item::Table(codes));
    let mut before = DocumentMut::new();
    before.insert("key-mapping", Item::Table(fields));
    let mut edited = before.clone();
    edit(&mut edited)?;
    // Raw TOML edits can change quotes or whitespace for every line. Only
    // propagate changed strings; otherwise a host-only alias leaks to root.
    for name in ["modifier-aliases", "key-notation-to-key-code"] {
        if let Some(table) = edited["key-mapping"][name].as_table_like_mut() {
            for (_, item) in table.iter_mut() {
                if let Some(text) = item.as_str() {
                    *item = toml_edit::value(text.to_owned());
                }
            }
        }
    }
    super::super::shared::commit(&before, &edited, doc);
    Ok(())
}

impl Mapping {
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        model: &Model,
        mode: &str,
    ) -> bool {
        if ui.button("←  Shortcuts").clicked() {
            return true;
        }
        ui.add_space(8.0);
        ui.colored_label(
            design::muted(ui),
            "Key mapping controls how AeroGrid reads your keyboard.",
        );
        if scope.is_empty() {
            if let Err(error) = edit_mapping(doc, model, |view| {
                self.controls(ui, view, scope, model);
                Ok(())
            }) {
                self.error = error;
            }
        } else {
            self.controls(ui, doc, scope, model);
        }
        ui.add_space(16.0);
        self.advanced(ui, doc, scope, model, mode);
        if !self.error.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, &self.error);
        }
        false
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        model: &Model,
    ) {
        let path = [scope, &["key-mapping"]].concat();
        let mut preset = preset_name(model.mapping.preset);
        ui.add_space(8.0);
        design::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(design::bold("Key mapping", 13.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("keyboard-preset")
                        .width(150.0)
                        .selected_text(preset)
                        .show_ui(ui, |ui| {
                            for p in ["qwerty", "dvorak", "colemak"] {
                                if ui.selectable_value(&mut preset, p, p).changed()
                                    && let Err(e) = set(doc, &path, "preset", Value::from(p))
                                {
                                    self.error = e;
                                }
                            }
                        });
                });
            });
            if scope.starts_with(&["os", "linux"]) {
                let mut physical = model.mapping.use_physical_preset;
                if ui
                    .checkbox(&mut physical, "Use physical preset instead of logical keys")
                    .changed()
                    && let Err(e) = set(doc, &path, "use-physical-preset", Value::from(physical))
                {
                    self.error = e;
                }
            }
            ui.separator();
            self.field(
                ui,
                doc,
                &path,
                "modifier-aliases",
                "Modifier aliases",
                "mod = 'alt'",
            );
            ui.separator();
            self.field(
                ui,
                doc,
                &path,
                "key-notation-to-key-code",
                "Custom key codes",
                "leader = 'space'",
            );
        });
    }

    fn advanced(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        model: &Model,
        mode: &str,
    ) {
        ui.label(design::bold("Advanced", 13.0));
        design::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.collapsing("Shortcut bindings", |ui| {
                ui.colored_label(design::muted(ui), "Enter one shortcut and action per line.");
                for name in ["main", "service"].into_iter().chain(
                    model
                        .modes
                        .keys()
                        .map(String::as_str)
                        .filter(|n| !matches!(*n, "main" | "service")),
                ) {
                    let path = [scope, &["mode", name]].concat();
                    ui.push_id(name, |ui| {
                        let mut bindings = |draft: &mut DocumentMut| {
                            self.field(
                                ui,
                                draft,
                                &path,
                                "binding",
                                &format!("{} mode", title(name)),
                                "alt-h = 'focus left'",
                            );
                            Ok(())
                        };
                        let result = if scope.is_empty() {
                            model.edit_bindings(doc, name, bindings)
                        } else {
                            bindings(doc)
                        };
                        if let Err(error) = result {
                            self.error = error;
                        }
                        if !scope.is_empty() && name == mode {
                            self.field(
                                ui,
                                doc,
                                &path,
                                "unbind",
                                "Remove inherited shortcuts",
                                "['alt-h'] or '*' to clear all",
                            );
                            let mut clear = at(doc, &path)
                                .and_then(|v| v.get("clear-bindings"))
                                .and_then(Item::as_bool)
                                .unwrap_or(false);
                            if ui
                                .checkbox(
                                    &mut clear,
                                    format!("Clear inherited {} bindings", title(name)),
                                )
                                .changed()
                                && let Err(e) =
                                    set(doc, &path, "clear-bindings", Value::from(clear))
                            {
                                self.error = e;
                            }
                        }
                    });
                }
            });
        });
    }

    fn field(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        path: &[&str],
        key: &str,
        label: &str,
        hint: &str,
    ) {
        let id = format!("{}.{key}", path.join("."));
        let item = at(doc, path).and_then(|table| table.get(key));
        ui.horizontal(|ui| {
            ui.label(label);
            if item.is_none() && path.starts_with(&["os"]) {
                ui.weak("Inherited");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Edit").clicked() {
                    let text = match item {
                        Some(Item::Value(Value::InlineTable(table))) => {
                            table.clone().into_table().to_string()
                        }
                        Some(Item::Value(value)) => {
                            let mut value = value.clone();
                            value.decor_mut().clear();
                            value.to_string()
                        }
                        Some(table) => table.to_string(),
                        None => String::new(),
                    };
                    self.draft = Some((id.clone(), text));
                    self.error.clear();
                }
            });
        });
        let Some((active, text)) = &mut self.draft else {
            return;
        };
        if active != &id {
            return;
        }
        ui.add(
            egui::TextEdit::multiline(text)
                .code_editor()
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text(hint),
        );
        let mut close = false;
        ui.horizontal(|ui| {
            if ui.add(primary(ui, "Apply")).clicked() {
                match replace(doc, path, key, text) {
                    Ok(()) => close = true,
                    Err(e) => self.error = e,
                }
            }
            close |= ui.button("Cancel").clicked();
        });
        if close {
            self.draft = None;
            self.error.clear();
        }
    }
}

fn replace(doc: &mut DocumentMut, path: &[&str], key: &str, text: &str) -> Result<(), String> {
    if key == "unbind" {
        let value = if text.trim().is_empty() {
            Value::from(toml_edit::Array::new())
        } else {
            text.parse::<Value>().map_err(|e| e.to_string())?
        };
        if value.as_str() != Some("*") && !value.is_array() {
            return Err("Enter an array of keys, or '*' to clear all bindings.".into());
        }
        return set(doc, path, key, value);
    }
    let parsed = text.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    if parsed
        .iter()
        .any(|(_, v)| !(v.is_str() || key == "binding" && v.is_array()))
    {
        return Err("Enter one assignment per line without a table heading.".into());
    }
    let mut replacement = parsed.into_table();
    let parent = table_mut(doc, path)?;
    match parent.get_mut(key) {
        Some(Item::Table(table)) => {
            *replacement.decor_mut() = table.decor().clone();
            replacement.set_dotted(table.is_dotted());
            *table = replacement;
        }
        Some(Item::Value(value)) => {
            let mut new = Value::InlineTable(replacement.into_inline_table());
            *new.decor_mut() = value.decor().clone();
            *value = new;
        }
        _ => {
            parent.insert(key, Item::Table(replacement));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DocumentMut, Model, edit_mapping, replace, set};
    use aero_config::{KeyPreset, ParseOptions, TargetProfile, parse_config_str};
    use toml_edit::Value;

    #[test]
    fn host_mapping_reset_propagates_even_when_root_already_matches()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc: DocumentMut = r"
[key-mapping]
preset = 'qwerty'
modifier-aliases = { main = 'alt' }
key-notation-to-key-code = { leader = 'space' }
[os.macos.key-mapping]
preset = 'dvorak'
modifier-aliases = { main = 'ctrl', local = 'shift', keep = 'alt' }
key-notation-to-key-code = { leader = 'j', extra = 'h' }
[os.windows.key-mapping]
preset = 'colemak'
modifier-aliases = { main = 'shift', local = 'alt', keep = 'ctrl' }
key-notation-to-key-code = { extra = 'g' }
"
        .parse()?;
        let before = doc.clone();
        let model = Model::load(&doc, &[], TargetProfile::MacOs);
        edit_mapping(&mut doc, &model, |draft| {
            let path = &["key-mapping"];
            assert_eq!(draft["key-mapping"]["preset"].as_str(), Some("dvorak"));
            assert_eq!(
                draft["key-mapping"]["modifier-aliases"]["main"].as_str(),
                Some("ctrl")
            );
            assert_eq!(
                draft["key-mapping"]["key-notation-to-key-code"]["extra"].as_str(),
                Some("h")
            );
            set(draft, path, "preset", Value::from("qwerty"))?;
            replace(
                draft,
                path,
                "modifier-aliases",
                "main = 'alt'\nkeep = 'alt'",
            )?;
            replace(draft, path, "key-notation-to-key-code", "leader = 'space'")?;
            Ok(())
        })?;
        super::super::super::shared::reconcile(&before, &mut doc);
        assert!(doc["key-mapping"]["modifier-aliases"].get("keep").is_none());
        assert_eq!(
            doc["os"]["windows"]["key-mapping"]["modifier-aliases"]["keep"].as_str(),
            Some("ctrl")
        );
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        for cfg in parsed.profiles.values() {
            let keys = &cfg.key_mapping;
            assert_eq!(keys.preset, KeyPreset::Qwerty);
            assert!(!keys.modifier_aliases.contains_key("local"));
            assert!(!keys.key_notation_to_key_code.contains_key("extra"));
            // Custom notations have a physical code but no logical key.
            let (mods, _, code) = keys.resolve_binding_key("main-leader")?;
            assert_eq!(
                aero_config::format_canonical_key_id(mods, code),
                "alt-space"
            );
        }
        Ok(())
    }

    #[test]
    fn custom_key_mapping_and_clear_only_change_the_selected_layer()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc: DocumentMut =
            "key-mapping.preset = 'qwerty'\n[mode.main.binding]\nalt-h = 'focus left'\n".parse()?;
        let mode = &["os", "windows", "mode", "main"];
        let mapping = &["os", "windows", "key-mapping"];
        replace(&mut doc, mapping, "modifier-aliases", "mod = 'ctrl'")?;
        replace(
            &mut doc,
            mapping,
            "key-notation-to-key-code",
            "leader = 'space'",
        )?;
        replace(&mut doc, mode, "unbind", "'*'")?;
        replace(&mut doc, mode, "binding", "mod-leader = 'focus right'")?;
        let parsed = parse_config_str(&doc.to_string(), &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let profile = TargetProfile::Windows;
        let view = Model::load(&doc, &["os", "windows"], profile);
        assert_eq!(view.rows("main").len(), 1);
        let key = view.id(profile, &view.rows("main")[0].key)?;
        assert_eq!(key, "ctrl-space");
        assert!(
            parsed.profiles[&profile].modes["main"]
                .bindings
                .contains_key(&key)
        );
        assert!(
            parsed.profiles[&TargetProfile::MacOs].modes["main"]
                .bindings
                .contains_key("alt-h")
        );
        Ok(())
    }
}
