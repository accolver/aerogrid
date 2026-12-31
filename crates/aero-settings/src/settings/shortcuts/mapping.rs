use aero_config::KeyPreset;
use eframe::egui;
use toml_edit::{DocumentMut, Item, Value};

use super::{
    Model,
    model::{at, set, table_mut},
    panel, title,
};

#[derive(Default)]
pub(super) struct Mapping {
    draft: Option<(String, String)>,
    error: String,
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
        ui.label("Key mapping controls how AeroGrid reads your keyboard.");
        let path = [scope, &["key-mapping"]].concat();
        let mut preset = match model.mapping.preset {
            KeyPreset::Qwerty => "qwerty",
            KeyPreset::Dvorak => "dvorak",
            KeyPreset::Colemak => "colemak",
        };
        ui.add_space(8.0);
        panel(ui).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label("Key mapping");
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
        ui.add_space(16.0);
        ui.strong("Advanced");
        panel(ui).inner_margin(14).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.collapsing("Bindings and platform overrides", |ui| {
                ui.weak("Edit local declarations for this scope. Enter one shortcut and action per line.");
                for name in ["main", "service"].into_iter().chain(model.modes.keys().map(String::as_str).filter(|n| !matches!(*n, "main" | "service"))) {
                    let path = [scope, &["mode", name]].concat();
                    ui.push_id(name, |ui| {
                        self.field(ui, doc, &path, "binding", &format!("{} mode", title(name)), "alt-h = 'focus left'");
                        if !scope.is_empty() && name == mode {
                            self.field(ui, doc, &path, "unbind", "Remove inherited shortcuts", "['alt-h'] or '*' to clear all");
                            let mut clear = at(doc, &path).and_then(|v| v.get("clear-bindings")).and_then(Item::as_bool).unwrap_or(false);
                            if ui.checkbox(&mut clear, format!("Clear inherited {} bindings", title(name))).changed()
                                && let Err(e) = set(doc, &path, "clear-bindings", Value::from(clear)) {
                                self.error = e;
                            }
                        }
                    });
                }
            });
        });
        if !self.error.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, &self.error);
        }
        false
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
            if ui.button("Apply").clicked() {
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
    use super::{DocumentMut, Model, replace};
    use aero_config::{ParseOptions, TargetProfile, parse_config_str};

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
