use std::collections::{BTreeMap, BTreeSet};

use aero_cli_args::{CmdArgs, ParsedCmd, WorkspaceTarget, parse_shell_commands};
use eframe::egui;
use toml_edit::{Array, DocumentMut, Item, Value};

use super::super::shortcuts::workspace_shortcut;
use super::{
    Field, Preferences, TargetProfile, description, design, effective, get, help, layers, path,
    put, remove,
};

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
        let w = (ui.available_width() - 98.0).max(140.0);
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

fn cell(ui: &mut egui::Ui, rect: egui::Rect, text: egui::RichText) {
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.add(egui::Label::new(text).truncate());
}

fn table_line(ui: &mut egui::Ui, header: bool) -> [egui::Rect; 4] {
    let height = if header { 35. } else { 50. };
    let (r, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    if header {
        let fill = if ui.visuals().dark_mode {
            egui::Color32::from_gray(52)
        } else {
            egui::Color32::from_rgb(241, 242, 244)
        };
        ui.painter().rect_filled(
            r,
            egui::CornerRadius {
                nw: 9,
                ne: 9,
                sw: 0,
                se: 0,
            },
            fill,
        );
    } else {
        ui.painter()
            .hline(r.x_range(), r.top(), (1_f32, design::border(ui)));
    }
    let stops = [
        14.,
        r.width() * 0.14,
        r.width() * 0.365,
        r.width() * 0.71,
        r.width() - 2.,
    ];
    std::array::from_fn(|i| {
        egui::Rect::from_min_max(
            r.min + egui::vec2(stops[i], 0.),
            egui::pos2(r.left() + stops[i + 1] - 12., r.bottom()),
        )
    })
}

fn label_input(ui: &mut egui::Ui, rect: egui::Rect, id: egui::Id, label: &mut String) -> bool {
    let rect = rect.shrink2(egui::vec2(0., 9.));
    let focused = ui.memory(|m| m.has_focus(id));
    let clear = focused && !label.is_empty();
    let edit = egui::TextEdit::singleline(label)
        .id(id)
        .hint_text("Add label")
        .margin(egui::Margin {
            left: 9,
            right: if clear { 26 } else { 9 },
            top: 6,
            bottom: 6,
        })
        .vertical_align(egui::Align::Center);
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    let mut changed = child.add_sized(rect.size(), edit).changed();
    if clear {
        let c = rect.right_center() - egui::vec2(15., 0.);
        let button = egui::Rect::from_center_size(c, egui::vec2(22., 22.));
        let response = ui.interact(button, id.with("clear"), egui::Sense::click());
        for y in [-3., 3.] {
            let delta = egui::vec2(3., y);
            ui.painter()
                .line_segment([c - delta, c + delta], (1.6, design::muted(ui)));
        }
        if response.on_hover_text("Clear label").clicked() {
            label.clear();
            changed = true;
        }
    }
    changed
}

impl Preferences {
    fn label_header(&mut self, ui: &mut egui::Ui) {
        help(
            ui,
            "Workspaces show their ID by default. Add a label to show [M] Music, for example. Shortcuts and app rules still use M.",
        );
        ui.add_space(14.);
        ui.horizontal(|ui| {
            ui.label(design::bold("Workspace labels", 14.));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let search = ui.add_sized(
                    [172., 33.],
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("ID or label")
                        .margin(egui::Margin {
                            left: 30,
                            right: 8,
                            top: 6,
                            bottom: 6,
                        })
                        .vertical_align(egui::Align::Center),
                );
                let c = search.rect.left_center() - egui::vec2(15., 1.);
                let stroke = (1.2_f32, design::muted(ui));
                ui.painter().circle_stroke(c, 5., stroke);
                ui.painter()
                    .line_segment([c + egui::vec2(3.5, 3.5), c + egui::vec2(7., 7.)], stroke);
            });
        });
        ui.add_space(6.);
    }

    pub(super) fn labels(&mut self, ui: &mut egui::Ui, doc: &mut DocumentMut, scope: &[&str]) {
        self.label_header(ui);
        let filter = self.filter.trim().to_lowercase();
        let labels = entries(doc, scope, LABELS);
        let ids = destinations(doc, scope);
        design::card(ui).inner_margin(0).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            let columns = table_line(ui, true);
            for (rect, name) in
                columns
                    .into_iter()
                    .zip(["ID", "Shortcut", "Label (optional)", "Menu preview"])
            {
                cell(
                    ui,
                    rect,
                    egui::RichText::new(name)
                        .size(12.5)
                        .color(design::muted(ui)),
                );
            }
            egui::ScrollArea::vertical()
                .id_salt("workspace rows")
                .max_height(250.)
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
                            && !ui.memory(|m| m.has_focus(edit_id))
                        {
                            continue;
                        }
                        shown = true;
                        let [name, key, input, preview] = table_line(ui, false);
                        if !ui.is_rect_visible(input) && !ui.memory(|m| m.has_focus(edit_id)) {
                            continue;
                        }
                        cell(ui, name, design::bold(id, 13.));
                        let shortcut = workspace_shortcut(doc, scope, id);
                        let shortcut = if shortcut.is_empty() {
                            "Unbound"
                        } else {
                            &shortcut
                        };
                        cell(
                            ui,
                            key,
                            egui::RichText::new(shortcut)
                                .size(12.5)
                                .color(design::muted(ui)),
                        );
                        if label_input(ui, input, edit_id, &mut label) {
                            set_label(doc, scope, id, &label);
                        }
                        let text = if label.is_empty() {
                            egui::RichText::new(id)
                        } else {
                            egui::RichText::new(format!("[{id}] {label}")).color(design::accent(ui))
                        };
                        cell(ui, preview, text);
                    }
                    if !shown {
                        ui.add_sized(
                            [ui.available_width(), 50.],
                            egui::Label::new("No matching workspaces."),
                        );
                    }
                });
        });
        self.label_actions(ui, doc, scope, &labels);
    }

    fn label_actions(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        labels: &BTreeMap<String, Value>,
    ) {
        ui.add_space(5.);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.;
            let (icon, _) = ui.allocate_exact_size(egui::vec2(19., 16.), egui::Sense::hover());
            let c = icon.center();
            ui.painter().circle_stroke(c, 6.5, (1., design::muted(ui)));
            ui.painter().text(
                c,
                egui::Align2::CENTER_CENTER,
                "i",
                egui::FontId::proportional(11.),
                design::muted(ui),
            );
            help(
                ui,
                "Clear a label to show only the ID. To remap a key, open",
            );
            if ui.link("Shortcuts").clicked() {
                self.requested_page = Some("Shortcuts");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .link(if self.adding_label {
                        "Cancel"
                    } else {
                        "Add label"
                    })
                    .clicked()
                {
                    self.adding_label = !self.adding_label;
                }
            });
        });
        if self.adding_label
            && entry_row(
                ui,
                &mut self.new_label,
                ("Workspace ID", "New label"),
                labels,
            )
        {
            set_label(doc, scope, &self.new_label.0, &self.new_label.1);
            self.new_label = Default::default();
            self.adding_label = false;
            self.filter.clear();
        }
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
                let width = (ui.available_width() - 108.0).max(100.0);
                let input = if argv {
                    egui::TextEdit::singleline(&mut text)
                } else {
                    egui::TextEdit::multiline(&mut text).desired_rows(1)
                };
                if ui.add(input.code_editor().desired_width(width)).changed() {
                    list.replace(i, text);
                    changed = true;
                }
                if ui.button("Remove").clicked() {
                    delete = Some(i);
                }
            });
        }
        if let Some(i) = delete {
            list.remove(i);
        } else if ui
            .button(if argv { "Add argument" } else { "Add command" })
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
        description(ui, field.title, field.help);
        ui.add_space(5.);
        for (name, value) in &values {
            let mut entry = keys.clone();
            entry.push(name);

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
                    if ui.button("Remove").clicked() {
                        remove(doc.as_item_mut(), &entry);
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
