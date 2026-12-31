use std::collections::{BTreeMap, BTreeSet};

use aero_cli_args::{CmdArgs, ParsedCmd, WorkspaceTarget, parse_shell_commands};
use eframe::egui;
use toml_edit::{Array, DocumentMut, Item, Value};

use super::super::shortcuts::workspace_shortcut;
use super::{Field, Preferences, TargetProfile, effective, get, layers, path, put, remove};

const LABELS: &str = "workspace-labels";
const ASSIGNMENTS: &str = "workspace-to-monitor-force-assignment";

fn entries(doc: &DocumentMut, scope: &[&str], key: &str) -> BTreeMap<String, Value> {
    let mut result = BTreeMap::new();
    for layer in layers(scope) {
        if let Some(table) = get(doc, &path(layer, key)).and_then(Item::as_table_like) {
            if key == ASSIGNMENTS {
                result.clear();
            }
            for (name, item) in table.iter() {
                if let Some(value) = item.as_value() {
                    result.insert(name.to_owned(), value.clone());
                }
            }
        }
    }
    result
}

fn destinations(doc: &DocumentMut, scope: &[&str]) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |id: &str| {
        if !id.is_empty() && seen.insert(id.to_owned()) {
            ids.push(id.to_owned());
        }
    };
    if let Some(list) = effective(doc, scope, "persistent-workspaces").and_then(Item::as_array) {
        for id in list.iter().filter_map(Value::as_str) {
            add(id);
        }
    }
    for layer in layers(scope) {
        if let Some(modes) = get(doc, &path(layer, "mode")).and_then(Item::as_table_like) {
            for (_, mode) in modes.iter() {
                if let Some(bindings) = mode.get("binding").and_then(Item::as_table_like) {
                    for (_, item) in bindings.iter() {
                        let commands = item.as_str().into_iter().chain(
                            item.as_array()
                                .into_iter()
                                .flat_map(Array::iter)
                                .filter_map(Value::as_str),
                        );
                        for cmd in commands {
                            if let ParsedCmd::Cmd(shell) = parse_shell_commands(cmd, true, true) {
                                for command in shell.flatten() {
                                    if let CmdArgs::Workspace {
                                        target: WorkspaceTarget::Direct(id),
                                        ..
                                    }
                                    | CmdArgs::MoveNodeToWorkspace {
                                        target: WorkspaceTarget::Direct(id),
                                        ..
                                    } = command
                                    {
                                        add(id.as_str());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(apps) = get(doc, &path(layer, "app-launch")).and_then(Item::as_table_like) {
            for (_, rule) in apps.iter() {
                if let Some(id) = rule.get("workspace").and_then(Item::as_str) {
                    add(id);
                }
            }
        }
    }
    for key in [ASSIGNMENTS, LABELS] {
        for id in entries(doc, scope, key).keys() {
            add(id);
        }
    }
    ids
}

fn set_label(doc: &mut DocumentMut, scope: &[&str], id: &str, text: &str) {
    let mut keys = path(scope, LABELS);
    keys.push(id);
    // Empty strings intentionally mask an inherited label. Removing that key restores it.
    if text.is_empty()
        && layers(scope)
            .into_iter()
            .rev()
            .skip(1)
            .find_map(|layer| get(doc, &path(layer, LABELS))?.get(id)?.as_str())
            .is_none_or(str::is_empty)
    {
        remove(doc.as_item_mut(), &keys);
    } else {
        put(doc, &keys, text.into());
    }
}

#[test]
fn label_overrides_are_literal_and_do_not_rename_workspaces() -> Result<(), toml_edit::TomlError> {
    let mut doc: DocumentMut =
        "persistent-workspaces = ['M.1']\nworkspace-labels = { 'M.1' = 'Music' }\n".parse()?;
    let scope = &["os", "linux", "kde"];
    set_label(&mut doc, scope, "M.1", "Studio");
    let mut doc: DocumentMut = doc.to_string().parse()?;
    assert_eq!(entries(&doc, scope, LABELS)["M.1"].as_str(), Some("Studio"));
    set_label(&mut doc, scope, "M.1", "");
    assert_eq!(entries(&doc, scope, LABELS)["M.1"].as_str(), Some(""));
    assert_eq!(entries(&doc, &[], LABELS)["M.1"].as_str(), Some("Music"));
    assert_eq!(destinations(&doc, scope), ["M.1"]);
    Ok(())
}

fn entry_row(
    ui: &mut egui::Ui,
    draft: &mut (String, String),
    hints: (&str, &str),
    values: &BTreeMap<String, Value>,
) -> bool {
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 80.0).max(140.0);
        ui.add(
            egui::TextEdit::singleline(&mut draft.0)
                .hint_text(hints.0)
                .desired_width(w * 0.35),
        );
        ui.add(
            egui::TextEdit::singleline(&mut draft.1)
                .hint_text(hints.1)
                .desired_width(w * 0.65),
        );
        let duplicate = values.contains_key(&draft.0);
        let valid =
            !draft.0.trim().is_empty() && (!draft.1.trim().is_empty() || hints.0 == "Variable");
        ui.add_enabled(valid && !duplicate, egui::Button::new("Add"))
            .on_disabled_hover_text(if duplicate {
                "Already listed above"
            } else {
                "Fill in the new entry"
            })
            .clicked()
    })
    .inner
}

impl Preferences {
    fn label_header(&mut self, ui: &mut egui::Ui) {
        ui.weak("Add a label to show [M] Music in menus. Shortcuts and app rules still use M.");
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.strong("Workspace labels");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("ID or label")
                        .desired_width(170.0),
                );
            });
        });
    }

    pub(super) fn labels(&mut self, ui: &mut egui::Ui, doc: &mut DocumentMut, scope: &[&str]) {
        self.label_header(ui);
        let filter = self.filter.trim().to_lowercase();
        let labels = entries(doc, scope, LABELS);
        let ids = destinations(doc, scope);
        let w = (ui.available_width() - 52.0).max(260.0);
        let cell = |ui: &mut egui::Ui, text: &str, part: f32| {
            ui.add_sized([w * part, 28.0], egui::Label::new(text).truncate())
                .on_hover_text(text);
        };
        ui.horizontal(|ui| {
            cell(ui, "ID", 0.12);
            cell(ui, "Shortcut", 0.23);
            cell(ui, "Label (optional)", 0.35);
            cell(ui, "Menu preview", 0.30);
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("workspace rows")
            .max_height(224.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let mut shown = false;
                for id in &ids {
                    let mut label = labels
                        .get(id)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let edit_id = ui.make_persistent_id(("label", id));
                    if !id.to_lowercase().contains(&filter)
                        && !label.to_lowercase().contains(&filter)
                        && !ui.memory(|memory| memory.has_focus(edit_id))
                    {
                        continue;
                    }
                    shown = true;
                    ui.horizontal(|ui| {
                        cell(ui, id, 0.12);
                        let shortcut = workspace_shortcut(doc, scope, id);
                        cell(
                            ui,
                            if shortcut.is_empty() {
                                "Unbound"
                            } else {
                                &shortcut
                            },
                            0.23,
                        );
                        let mut keys = path(scope, LABELS);
                        keys.push(id);
                        let reset = !scope.is_empty() && get(doc, &keys).is_some();
                        let width = w * 0.35 - if reset { 62.0 } else { 0.0 };
                        if ui
                            .add_sized(
                                [width, 28.0],
                                egui::TextEdit::singleline(&mut label)
                                    .id(edit_id)
                                    .hint_text("Add label"),
                            )
                            .changed()
                        {
                            set_label(doc, scope, id, &label);
                        }
                        if reset && ui.small_button("Inherit").clicked() {
                            remove(doc.as_item_mut(), &keys);
                        }
                        let preview = if label.is_empty() {
                            id.clone()
                        } else {
                            format!("[{id}] {label}")
                        };
                        cell(ui, &preview, 0.30);
                    });
                    ui.separator();
                }
                if !shown {
                    ui.weak("No matching workspaces.");
                }
            });
        if entry_row(
            ui,
            &mut self.new_label,
            ("Workspace ID", "New label"),
            &labels,
        ) {
            set_label(doc, scope, &self.new_label.0, &self.new_label.1);
            self.new_label = Default::default();
            self.filter.clear();
        }
        ui.horizontal_wrapped(|ui| {
            ui.weak("Clear a label to show only the ID. To remap a key, open");
            if ui.link("Shortcuts").clicked() {
                self.requested_page = Some("Shortcuts");
            }
        });
    }

    pub(super) fn persistent(
        &mut self,
        ui: &mut egui::Ui,
        current: Option<&Item>,
    ) -> Option<Value> {
        let mut list = current
            .and_then(Item::as_array)
            .cloned()
            .unwrap_or_default();
        let mut delete = None;
        ui.horizontal_wrapped(|ui| {
            for (i, value) in list.iter().enumerate() {
                if let Some(name) = value.as_str()
                    && ui
                        .button(format!("{name}  ×"))
                        .on_hover_text("Remove from persistent workspaces")
                        .clicked()
                {
                    delete = Some(i);
                }
            }
        });
        let add = ui
            .horizontal(|ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.new_workspace).hint_text("Workspace ID"),
                );
                let valid = !self.new_workspace.trim().is_empty()
                    && !list.iter().any(|v| v.as_str() == Some(&self.new_workspace));
                ui.add_enabled(valid, egui::Button::new("Add workspace"))
                    .clicked()
                    || (valid
                        && response.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter)))
            })
            .inner;
        if add {
            list.push(std::mem::take(&mut self.new_workspace));
        } else {
            list.remove(delete?);
        }
        Some(list.into())
    }

    pub(super) fn list(
        &mut self,
        ui: &mut egui::Ui,
        field: &Field,
        current: Option<&Item>,
        profile: TargetProfile,
    ) -> Option<Value> {
        let shell = field.key == "exec.shell";
        let argv = shell || field.key == "exec-on-workspace-change";
        let scalar = current.and_then(Item::as_str);
        let mut list = current
            .and_then(Item::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(command) = scalar {
            list.push(command);
        } else if current.is_none() && shell {
            let default: &[&str] = if profile == TargetProfile::Windows {
                &["pwsh.exe", "-NoProfile", "-NonInteractive", "-Command"]
            } else {
                &["/bin/bash", "-c"]
            };
            for &arg in default {
                list.push(arg);
            }
        }
        let mut changed = false;
        let mut delete = None;
        for i in 0..list.len() {
            let Some(mut text) = list.get(i).and_then(Value::as_str).map(str::to_owned) else {
                self.raw(ui);
                return None;
            };
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 76.0).max(100.0);
                let input = if argv {
                    egui::TextEdit::singleline(&mut text)
                } else {
                    egui::TextEdit::multiline(&mut text).desired_rows(1)
                };
                if ui.add(input.code_editor().desired_width(width)).changed() {
                    list.replace(i, text);
                    changed = true;
                }
                if ui.small_button("Remove").clicked() {
                    delete = Some(i);
                }
            });
        }
        if let Some(i) = delete {
            list.remove(i);
        } else if ui
            .small_button(if argv { "Add argument" } else { "Add command" })
            .clicked()
        {
            list.push("");
        } else if changed {
            if scalar.is_some() {
                return list.get(0).cloned();
            }
        } else {
            return None;
        }
        Some(list.into())
    }

    pub(super) fn map(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        field: &Field,
    ) {
        let assignments = field.key == ASSIGNMENTS;
        let keys = path(scope, field.key);
        let values = entries(doc, scope, field.key);
        let local = get(doc, &keys).is_some();
        ui.label(field.title);
        ui.weak(field.help);
        if local && !scope.is_empty() && ui.small_button("Inherit table").clicked() {
            remove(doc.as_item_mut(), &keys);
            return;
        }
        if assignments && !local && !values.is_empty() {
            if ui.button("Copy assignments to this layer").clicked() {
                for (id, value) in &values {
                    let mut entry = keys.clone();
                    entry.push(id);
                    put(doc, &entry, value.clone());
                }
            }
            for (id, value) in &values {
                ui.weak(format!("{id}  →  {value}"));
            }
            return;
        }
        for (name, value) in &values {
            let mut entry = keys.clone();
            entry.push(name);
            let inherited = get(doc, &entry).is_none();
            ui.push_id(name, |ui| {
                ui.horizontal(|ui| {
                    let width = ui.available_width();
                    ui.add_sized([width * 0.26, 28.0], egui::Label::new(name).truncate())
                        .on_hover_text(name);
                    if let Some(text) = value.as_str() {
                        let mut text = text.to_owned();
                        if ui
                            .add(egui::TextEdit::singleline(&mut text).desired_width(width * 0.52))
                            .changed()
                        {
                            put(doc, &entry, text.into());
                        }
                    } else {
                        ui.add(egui::Label::new(value.to_string()).truncate());
                        self.raw(ui);
                    }
                    if inherited {
                        ui.weak("Inherited");
                    } else if ui.small_button("Remove").clicked() {
                        if assignments && !scope.is_empty() {
                            if let Some(table) = keys
                                .iter()
                                .try_fold(doc.as_item_mut(), |item, key| item.get_mut(*key))
                                .and_then(Item::as_table_like_mut)
                            {
                                table.remove(name);
                            }
                        } else {
                            remove(doc.as_item_mut(), &entry);
                        }
                    }
                });
            });
        }
        let (draft, hints) = if assignments {
            (&mut self.new_assignment, ("Workspace ID", "Display"))
        } else {
            (&mut self.new_variable, ("Variable", "Value"))
        };
        if entry_row(ui, draft, hints, &values) {
            let mut entry = keys;
            entry.push(&draft.0);
            put(doc, &entry, draft.1.clone().into());
            *draft = Default::default();
        }
    }
}
