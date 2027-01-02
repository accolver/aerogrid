use std::collections::{BTreeMap, BTreeSet};

use aero_cli_args::{
    CmdArgs, LogicalWorkspaceName, ParsedCmd, WorkspaceTarget, parse_shell_commands,
};
use aero_daemon::desktop::MonitorSnap;
use eframe::egui;
use toml_edit::{Array, DocumentMut, Item, Value};

use super::super::{rules::callback_workspaces, shortcuts::workspace_shortcut_with_defaults};
use super::{
    Field, Preferences, TargetProfile, description, design, effective, get, help, layers, path,
    put, remove,
};

const LABELS: &str = "workspace-labels";
const DEFAULTS: &str = "workspace-default-monitor";
const ASSIGNMENTS: &str = "workspace-to-monitor-force-assignment";
const KV_ROW_HEIGHT: f32 = 28.0;
const KV_ACTION_WIDTH: f32 = 82.0;

fn kv_columns(ui: &egui::Ui) -> (f32, f32, f32) {
    let spacing = ui.spacing().item_spacing.x;
    let content = (ui.available_width() - KV_ACTION_WIDTH - spacing * 2.0).max(140.0);
    let key_w = (content * 0.30).floor();
    let val_w = (content - key_w).max(80.0);
    (key_w, val_w, KV_ACTION_WIDTH)
}

fn kv_key_label(ui: &mut egui::Ui, width: f32, text: &str) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, KV_ROW_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_width(width);
            ui.add(egui::Label::new(text).truncate())
                .on_hover_text(text);
        },
    );
}

fn kv_text_input(ui: &mut egui::Ui, width: f32, text: &mut String, hint: &str) -> egui::Response {
    ui.add_sized(
        [width, KV_ROW_HEIGHT],
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .vertical_align(egui::Align::Center),
    )
}

pub(in crate::settings) fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(super) fn monitor_pattern(name: &str) -> String {
    format!("^{}$", escape_regex_literal(name))
}

pub(super) fn monitor_option_label(mon: &MonitorSnap) -> String {
    if mon.is_primary {
        format!("{} · {} (main)", mon.index, mon.name)
    } else {
        format!("{} · {}", mon.index, mon.name)
    }
}

pub(super) fn display_label_for_value(value: &str, monitors: &[MonitorSnap]) -> String {
    if value == "main" {
        return "Main display".into();
    }
    if value == "secondary" {
        return "Secondary display".into();
    }
    if let Some(mon) = monitors.iter().find(|m| {
        m.name == value || monitor_pattern(&m.name) == value || m.index.to_string() == value
    }) {
        return monitor_option_label(mon);
    }
    if monitors.is_empty() {
        value.to_owned()
    } else if value.starts_with('^') && value.ends_with('$') {
        format!("{value} (not connected)")
    } else {
        format!("{value} (custom)")
    }
}

fn display_picker(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    width: f32,
    selected: &mut String,
    monitors: &[MonitorSnap],
) -> bool {
    let before = selected.clone();
    let label = if selected.is_empty() {
        "Choose display…".into()
    } else {
        display_label_for_value(selected, monitors)
    };
    egui::ComboBox::from_id_salt(id_salt)
        .width(width)
        .selected_text(&label)
        .truncate()
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, "main".into(), "Main display");
            ui.selectable_value(selected, "secondary".into(), "Secondary display");
            if !monitors.is_empty() {
                ui.separator();
                for mon in monitors {
                    let pattern = monitor_pattern(&mon.name);
                    let is_current = *selected == pattern
                        || *selected == mon.name
                        || *selected == mon.index.to_string();
                    if ui
                        .selectable_label(is_current, monitor_option_label(mon))
                        .clicked()
                    {
                        *selected = pattern;
                    }
                }
            }
        });
    *selected != before
}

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
        if let Some(apps) = get(doc, &path(layer, "window-launch")).and_then(Item::as_table_like) {
            for (_, titles) in apps.iter() {
                if let Some(rules) = titles.as_table_like() {
                    for (_, rule) in rules.iter() {
                        if let Some(id) = rule.get("workspace").and_then(Item::as_str) {
                            add(id);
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
    if let Some(callbacks) = effective(doc, scope, "on-window-detected") {
        for id in callback_workspaces(callbacks) {
            add(&id);
        }
    }
    for key in [ASSIGNMENTS, LABELS, DEFAULTS] {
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

#[test]
fn exact_window_workspaces_are_picker_destinations() -> Result<(), toml_edit::TomlError> {
    let doc: DocumentMut = r"[window-launch.steam.'Friends List']
layout = 'floating'
workspace = 'Social'
"
    .parse()?;
    assert_eq!(destinations(&doc, &["os", "windows"]), ["Social"]);
    Ok(())
}

#[test]
fn destinations_include_simple_on_window_detected_workspaces_and_respect_masks()
-> Result<(), toml_edit::TomlError> {
    let doc: DocumentMut = r"config-version = 2
[[on-window-detected]]
if.app-id = 'com.spotify.client'
run = 'move-node-to-workspace M'

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
run = ['layout floating', 'move-node-to-workspace T']

[os.windows]
on-window-detected = []
"
    .parse()?;
    assert_eq!(destinations(&doc, &["os", "macos"]), ["M", "T"]);
    assert_eq!(destinations(&doc, &["os", "windows"]), Vec::<String>::new());
    Ok(())
}

fn entry_row(
    ui: &mut egui::Ui,
    draft: &mut (String, String),
    hints: (&str, &str),
    values: &BTreeMap<String, Value>,
) -> bool {
    ui.horizontal(|ui| {
        let (key_w, val_w, action_w) = kv_columns(ui);
        kv_text_input(ui, key_w, &mut draft.0, hints.0);
        kv_text_input(ui, val_w, &mut draft.1, hints.1);
        let duplicate = values.contains_key(&draft.0);
        let valid =
            !draft.0.trim().is_empty() && (!draft.1.trim().is_empty() || hints.0 == "Variable");
        ui.add_enabled(
            valid && !duplicate,
            egui::Button::new("Add").min_size(egui::vec2(action_w, KV_ROW_HEIGHT)),
        )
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
        r.width() * 0.235,
        r.width() * 0.39,
        r.width() * 0.68,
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

fn default_screen(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: &str,
    current: &str,
    pinned: bool,
    monitors: &[MonitorSnap],
) -> Option<String> {
    let unique = |output: &str| {
        let mut matches = monitors
            .iter()
            .filter(|m| m.output_id.as_deref() == Some(output));
        matches.next().filter(|_| matches.next().is_none())
    };
    let label = if pinned {
        "Pinned".to_owned()
    } else if current.is_empty() {
        "Automatic".to_owned()
    } else {
        unique(current).map_or_else(|| format!("Disconnected · {current}"), monitor_option_label)
    };
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let mut selected = current.to_owned();
    child
        .add_enabled_ui(!pinned, |ui| {
            egui::ComboBox::from_id_salt(("default screen", id))
                .width(rect.width())
                .truncate()
                .selected_text(&label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut selected, String::new(), "Automatic");
                    for mon in monitors {
                        let Some(output) = mon.output_id.as_ref().filter(|s| unique(s).is_some())
                        else {
                            ui.add_enabled(
                                false,
                                egui::Label::new(format!(
                                    "{} · unavailable",
                                    monitor_option_label(mon)
                                )),
                            );
                            continue;
                        };
                        ui.selectable_value(
                            &mut selected,
                            output.clone(),
                            monitor_option_label(mon),
                        )
                        .on_hover_text(output);
                    }
                })
                .response
                .on_hover_text(format!("Default screen for {id}: {label}"));
        })
        .response
        .on_disabled_hover_text("Remove the pin under Display assignments to choose a default.");
    (selected != current).then_some(selected)
}

impl Preferences {
    fn label_header(&mut self, ui: &mut egui::Ui) {
        help(
            ui,
            "Labels appear beside the ID. Choose a default screen or leave it on Automatic. You can still move a workspace manually.",
        );
        ui.add_space(14.);
        ui.horizontal(|ui| {
            ui.label(design::bold("Labels and screens", 14.));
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

    pub(super) fn labels(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        live: &[String],
        monitors: &[MonitorSnap],
        merge_defaults: bool,
    ) {
        self.label_header(ui);
        let filter = self.filter.trim().to_lowercase();
        let labels = entries(doc, scope, LABELS);
        let defaults = entries(doc, scope, DEFAULTS);
        let pins = entries(doc, scope, ASSIGNMENTS);
        let mut ids = destinations(doc, scope);
        for id in live {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        design::card(ui).inner_margin(0).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            let columns = table_line(ui, true);
            for (rect, name) in
                columns
                    .into_iter()
                    .zip(["ID", "Shortcut", "Label (optional)", "Default screen"])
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
                        let [name, key, input, screen] = table_line(ui, false);
                        if !ui.is_rect_visible(input) && !ui.memory(|m| m.has_focus(edit_id)) {
                            continue;
                        }
                        let shortcut =
                            workspace_shortcut_with_defaults(doc, scope, id, merge_defaults);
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
                            design::bold(id, 13.)
                        } else {
                            egui::RichText::new(format!("[{id}] {label}")).color(design::accent(ui))
                        };
                        cell(ui, name, text);
                        let current = defaults.get(id).and_then(Value::as_str).unwrap_or_default();
                        if let Some(selected) =
                            default_screen(ui, screen, id, current, pins.contains_key(id), monitors)
                        {
                            let mut keys = path(scope, DEFAULTS);
                            keys.push(id);
                            if selected.is_empty() {
                                remove(doc.as_item_mut(), &keys);
                            } else {
                                put(doc, &keys, selected.into());
                            }
                        }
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

    pub(super) fn assignments(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        field: &Field,
        monitors: &[MonitorSnap],
    ) {
        let keys = path(scope, field.key);
        let values = entries(doc, scope, field.key);
        description(ui, field.title, field.help);
        ui.add_space(5.);
        for (name, value) in &values {
            let mut entry = keys.clone();
            entry.push(name);
            ui.push_id(name, |ui| {
                ui.horizontal(|ui| {
                    let (key_w, val_w, action_w) = kv_columns(ui);
                    kv_key_label(ui, key_w, name);
                    let scalar_text = value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_integer().map(|n| n.to_string()));
                    if let Some(mut selected) = scalar_text {
                        if display_picker(ui, ("assign", name), val_w, &mut selected, monitors) {
                            put(doc, &entry, selected.into());
                        }
                    } else {
                        ui.allocate_ui_with_layout(
                            egui::vec2(val_w, KV_ROW_HEIGHT),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_width(val_w);
                                ui.add(egui::Label::new(value.to_string()).truncate());
                                self.raw(ui);
                            },
                        );
                    }
                    if ui
                        .add_sized([action_w, KV_ROW_HEIGHT], egui::Button::new("Remove"))
                        .clicked()
                    {
                        remove(doc.as_item_mut(), &entry);
                    }
                });
            });
        }
        let mut ws_error: Option<String> = None;
        let add_clicked = ui
            .horizontal(|ui| {
                let (key_w, val_w, action_w) = kv_columns(ui);
                kv_text_input(ui, key_w, &mut self.new_assignment.0, "Workspace ID");
                display_picker(
                    ui,
                    "new-assignment-display",
                    val_w,
                    &mut self.new_assignment.1,
                    monitors,
                );
                let ws_trimmed = self.new_assignment.0.trim();
                let duplicate = values.contains_key(ws_trimmed);
                let ws_ok = if ws_trimmed.is_empty() {
                    false
                } else {
                    match LogicalWorkspaceName::parse(ws_trimmed) {
                        Ok(_) => true,
                        Err(err) => {
                            ws_error = Some(err.to_string());
                            false
                        }
                    }
                };
                let valid = ws_ok && !duplicate && !self.new_assignment.1.is_empty();
                let hint = if duplicate {
                    "Already listed above"
                } else if ws_error.is_some() {
                    "Enter a valid workspace ID"
                } else {
                    "Enter a workspace ID and choose a display"
                };
                ui.add_enabled(
                    valid,
                    egui::Button::new("Add").min_size(egui::vec2(action_w, KV_ROW_HEIGHT)),
                )
                .on_disabled_hover_text(hint)
                .clicked()
            })
            .inner;
        if let Some(err) = ws_error {
            ui.colored_label(ui.visuals().error_fg_color, err);
        }
        if add_clicked {
            let mut entry = keys;
            let ws = self.new_assignment.0.trim().to_owned();
            entry.push(&ws);
            put(doc, &entry, self.new_assignment.1.clone().into());
            self.new_assignment = Default::default();
        }
    }

    pub(super) fn map(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        field: &Field,
    ) {
        let keys = path(scope, field.key);
        let values = entries(doc, scope, field.key);
        description(ui, field.title, field.help);
        ui.add_space(5.);
        for (name, value) in &values {
            let mut entry = keys.clone();
            entry.push(name);

            ui.push_id(name, |ui| {
                ui.horizontal(|ui| {
                    let (key_w, val_w, action_w) = kv_columns(ui);
                    kv_key_label(ui, key_w, name);
                    if let Some(text) = value.as_str() {
                        let mut text = text.to_owned();
                        if kv_text_input(ui, val_w, &mut text, "").changed() {
                            put(doc, &entry, text.into());
                        }
                    } else {
                        ui.allocate_ui_with_layout(
                            egui::vec2(val_w, KV_ROW_HEIGHT),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_width(val_w);
                                ui.add(egui::Label::new(value.to_string()).truncate());
                                self.raw(ui);
                            },
                        );
                    }
                    if ui
                        .add_sized([action_w, KV_ROW_HEIGHT], egui::Button::new("Remove"))
                        .clicked()
                    {
                        remove(doc.as_item_mut(), &entry);
                    }
                });
            });
        }
        let draft = &mut self.new_variable;
        let hints = ("Variable", "Value");
        if entry_row(ui, draft, hints, &values) {
            let mut entry = keys;
            entry.push(&draft.0);
            put(doc, &entry, draft.1.clone().into());
            *draft = Default::default();
        }
    }
}

#[cfg(test)]
mod assignment_tests {
    use super::*;
    use aero_config::{ParseOptions, parse_config_str};

    #[test]
    fn escape_regex_literal_escapes_special_monitor_names_and_validates_in_config() {
        let name = "LG UltraFine (5K) [DP-1] + 27.0*?$^|";
        let pattern = monitor_pattern(name);
        assert_eq!(
            pattern,
            r"^LG UltraFine \(5K\) \[DP-1\] \+ 27\.0\*\?\$\^\|$"
        );
        let toml = format!(
            "config-version = 2\n[workspace-to-monitor-force-assignment]\n1 = '{pattern}'\n"
        );
        let parsed = parse_config_str(&toml, &ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    }

    #[test]
    fn display_label_matches_raw_name_escaped_pattern_index_and_specials() {
        let monitors = vec![
            MonitorSnap {
                output_id: Some("cg-display-1".into()),
                index: 1,
                name: "Built-in Retina Display".into(),
                is_primary: true,
            },
            MonitorSnap {
                output_id: Some("cg-display-2".into()),
                index: 2,
                name: "Dell U2723QE (DP-1)".into(),
                is_primary: false,
            },
        ];
        assert_eq!(display_label_for_value("main", &monitors), "Main display");
        assert_eq!(
            display_label_for_value("secondary", &monitors),
            "Secondary display"
        );
        assert_eq!(
            display_label_for_value("Built-in Retina Display", &monitors),
            "1 · Built-in Retina Display (main)"
        );
        assert_eq!(
            display_label_for_value(&monitor_pattern("Dell U2723QE (DP-1)"), &monitors),
            "2 · Dell U2723QE (DP-1)"
        );
        assert_eq!(
            display_label_for_value("2", &monitors),
            "2 · Dell U2723QE (DP-1)"
        );
        assert_eq!(
            display_label_for_value("^Old Monitor$", &monitors),
            "^Old Monitor$ (not connected)"
        );
        assert_eq!(
            display_label_for_value("dell|lg", &monitors),
            "dell|lg (custom)"
        );
    }

    #[test]
    fn workspace_id_validation_rejects_reserved_and_blank_names() {
        assert!(LogicalWorkspaceName::parse("1").is_ok());
        assert!(LogicalWorkspaceName::parse("M").is_ok());
        assert!(LogicalWorkspaceName::parse("").is_err());
        assert!(LogicalWorkspaceName::parse("focused").is_err());
    }

    #[test]
    fn assignment_add_row_aligns_horizontally_with_existing_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc: DocumentMut =
            "config-version = 2\n[workspace-to-monitor-force-assignment]\n1 = 'main'\n".parse()?;
        let monitors = vec![MonitorSnap {
            output_id: Some("cg-display-1".into()),
            index: 1,
            name: "Built-in Retina Display".into(),
            is_primary: true,
        }];
        let field = super::super::catalog::FIELDS
            .iter()
            .find(|f| f.key == ASSIGNMENTS)
            .ok_or("missing assignments field")?;
        let mut prefs = Preferences::default();
        let ctx = egui::Context::default();
        design::install(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 400.0),
            )),
            ..Default::default()
        };
        // Two frames so egui settles widget sizing.
        let _ = ctx.run(input.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                prefs.assignments(ui, &mut doc, &[], field, &monitors);
            });
        });
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                prefs.assignments(ui, &mut doc, &[], field, &monitors);
            });
        });

        let text_x = |needle: &str| -> Option<(f32, f32)> {
            output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) if t.galley.text() == needle => {
                        let center_x = t.pos.x + t.galley.rect.center().x;
                        Some((t.pos.x, center_x))
                    }
                    _ => None,
                })
        };

        let (existing_combo_left, _) =
            text_x("Main display").ok_or("missing existing display picker")?;
        let (add_combo_left, _) = text_x("Choose display…").ok_or("missing add display picker")?;
        assert!(
            (existing_combo_left - add_combo_left).abs() < 0.5,
            "display pickers misaligned: existing={existing_combo_left}, add={add_combo_left}"
        );

        let (_, remove_center_x) = text_x("Remove").ok_or("missing Remove button")?;
        let (_, add_center_x) = text_x("Add").ok_or("missing Add button")?;
        assert!(
            (remove_center_x - add_center_x).abs() < 0.5,
            "action buttons misaligned: remove={remove_center_x}, add={add_center_x}"
        );
        Ok(())
    }
}
