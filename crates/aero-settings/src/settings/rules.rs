//! Launch preferences for the settings page and the focused tray editor.
mod config;

use eframe::egui;
use toml_edit::DocumentMut;

use super::{Snapshot, shortcuts::workspace_shortcut};
use config::{
    Rule, active_scope, effective, entries, label, overriding_scope, quick_scope, read, write,
    write_quick,
};

#[derive(Debug, Default)]
pub(super) struct Rules {
    pub(super) quick_changed: bool,
    pub(super) manage: bool,
    adding: Option<Draft>,
    choosing: Option<(String, Picker)>,
    invalid_table: bool,
}

#[derive(Debug)]
struct Draft {
    scope: Vec<String>,
    id: String,
    rule: Rule,
}

struct View<'a> {
    doc: &'a DocumentMut,
    snapshot: &'a Snapshot,
    scope: &'a [&'a str],
}

#[derive(Clone, Debug, Default)]
struct Picker {
    query: String,
    focus: bool,
    rows: Vec<(String, String)>,
}

impl Picker {
    // The shortcut model is shared, but each lookup still serializes the document.
    // Snapshot the display strings once per opening, never per keystroke or frame.
    fn new(view: &View<'_>, scope: &[&str]) -> Self {
        let rows = view
            .snapshot
            .workspaces
            .iter()
            .map(|id| {
                let mut text = label(view.doc, scope, id);
                let shortcut = workspace_shortcut(view.doc, scope, id);
                if !shortcut.is_empty() {
                    text.push_str("    ");
                    text.push_str(&shortcut);
                }
                (id.clone(), text)
            })
            .collect();
        Self {
            query: String::new(),
            focus: true,
            rows,
        }
    }

    fn search(&mut self, ui: &mut egui::Ui, workspace: &mut Option<String>) -> bool {
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .hint_text("Find a workspace")
                .desired_width(f32::INFINITY),
        );
        if std::mem::take(&mut self.focus) {
            response.request_focus();
        }
        if ui
            .selectable_label(workspace.is_none(), "Current workspace")
            .clicked()
        {
            *workspace = None;
            return true;
        }
        false
    }

    fn choices(&self, ui: &mut egui::Ui, workspace: &mut Option<String>) -> bool {
        let query = self.query.trim().to_lowercase();
        let mut found = false;
        for (id, text) in &self.rows {
            if !text.to_lowercase().contains(&query) {
                continue;
            }
            found = true;
            if ui
                .push_id(id, |ui| {
                    ui.selectable_label(workspace.as_ref() == Some(id), text)
                })
                .inner
                .clicked()
            {
                *workspace = Some(id.clone());
                return true;
            }
        }
        if !found {
            ui.weak("No matching workspaces.");
        }
        false
    }
}

impl View<'_> {
    fn app(&self, ui: &mut egui::Ui, id: &str) {
        let name = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate())
            .on_hover_text(name);
        if name != id {
            ui.add(egui::Label::new(egui::RichText::new(id).small().weak()).truncate())
                .on_hover_text(id);
        }
    }

    fn picker(&self, ui: &mut egui::Ui, workspace: &mut Option<String>) {
        let selected = workspace.as_deref().map_or_else(
            || "Current".to_owned(),
            |id| label(self.doc, self.scope, id),
        );
        let key = ui.make_persistent_id("workspace-search");
        let cached = ui.data_mut(|data| data.remove_temp::<Picker>(key));
        egui::ComboBox::from_id_salt("destination")
            .width(ui.available_width().min(168.0))
            .height(260.0)
            .close_behavior(egui::popup::PopupCloseBehavior::CloseOnClickOutside)
            .selected_text(&selected)
            .truncate()
            .show_ui(ui, |ui| {
                ui.set_width(250.0);
                let mut picker = cached.unwrap_or_else(|| Picker::new(self, self.scope));
                if picker.search(ui, workspace) || picker.choices(ui, workspace) {
                    ui.memory_mut(egui::Memory::close_popup);
                } else {
                    ui.data_mut(|data| data.insert_temp(key, picker));
                }
            })
            .response
            .on_hover_text(selected);
    }

    fn controls(&self, ui: &mut egui::Ui, rule: &mut Rule) {
        ui.checkbox(&mut rule.floating, "Always float");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Open on");
            self.picker(ui, &mut rule.workspace);
        });
    }

    fn quick(&self, ui: &mut egui::Ui, id: &str, state: &mut Rules) -> Option<Rule> {
        let original = effective(self.doc, self.scope, id);
        let mut rule = original.clone();
        ui.set_max_width(ui.available_width().min(340.0));
        ui.spacing_mut().interact_size.y = 26.0;
        let active = active_scope(self.snapshot.profile);
        if let Some((app, mut picker)) = state.choosing.take()
            && app == id
        {
            if ui
                .horizontal(|ui| {
                    let back = ui.button("← Back").clicked();
                    ui.strong("Open on");
                    back
                })
                .inner
            {
                return None;
            }
            let chosen = picker.search(ui, &mut rule.workspace)
                || egui::ScrollArea::vertical()
                    .id_salt("quick-destinations")
                    .max_height(ui.available_height().max(60.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                            picker.choices(ui, &mut rule.workspace)
                        })
                        .inner
                    })
                    .inner;
            if !chosen {
                state.choosing = Some((app, picker));
                return None;
            }
            return (rule != original).then_some(rule);
        }
        self.app(ui, id);
        ui.separator();
        ui.checkbox(&mut rule.floating, "Always float");
        ui.add_space(4.0);
        let selected = rule
            .workspace
            .as_deref()
            .map_or_else(|| "Current".to_owned(), |id| label(self.doc, active, id));
        if ui
            .add_sized(
                [ui.available_width(), 30.0],
                egui::Button::new(format!("Open on    {selected}    ›")).truncate(),
            )
            .clicked()
        {
            state.choosing = Some((id.to_owned(), Picker::new(self, active)));
        }
        ui.add_space(5.0);
        if let ["os", "linux", layer] = self.scope {
            ui.small(format!("Editing the os.linux.{layer} override."));
        } else if entries(self.doc, &[]).is_some_and(|apps| apps.contains_key(id)) {
            ui.small("Changes apply to this OS only. The shared rule stays intact.");
        }
        ui.small(
            "New windows only. Custom callbacks run afterward and can override these choices.",
        );
        ui.separator();
        if ui.link("Manage app rules…").clicked() {
            state.manage = true;
        }
        (rule != original).then_some(rule)
    }

    fn add(&self, ui: &mut egui::Ui, draft: &mut Draft) -> Option<bool> {
        let apps = entries(self.doc, self.scope);
        ui.horizontal(|ui| {
            ui.label("Application");
            egui::ComboBox::from_id_salt("running-apps")
                .selected_text("Choose a running app…")
                .width(240.0)
                .truncate()
                .show_ui(ui, |ui| {
                    if self.snapshot.apps.is_empty() {
                        ui.weak("No running apps");
                    }
                    for app in &self.snapshot.apps {
                        if ui
                            .selectable_label(
                                draft.id == app.id,
                                format!("{}  ·  {}", app.name, app.id),
                            )
                            .clicked()
                        {
                            draft.id.clone_from(&app.id);
                        }
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.label("App ID");
            ui.add(
                egui::TextEdit::singleline(&mut draft.id)
                    .hint_text("Or enter the exact ID of a closed app")
                    .desired_width(320.0),
            );
        });
        self.controls(ui, &mut draft.rule);
        let duplicate = apps.is_some_and(|t| t.contains_key(&draft.id));
        let empty = draft.rule == Rule::default();
        if duplicate {
            ui.label("This app already has a rule. Edit it below.");
        } else if empty {
            ui.label("Turn on Always float or choose a workspace.");
        }
        let valid = !duplicate
            && !empty
            && !draft.id.trim().is_empty()
            && !draft.id.chars().any(char::is_control);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(valid, egui::Button::new("Add rule"))
                .clicked()
            {
                Some(true)
            } else if ui.button("Cancel").clicked() {
                Some(false)
            } else {
                None
            }
        })
        .inner
    }

    fn row(&self, ui: &mut egui::Ui, id: &str, original: &Rule) -> Option<Rule> {
        let mut rule = original.clone();
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 375.0).max(100.0);
            ui.allocate_ui_with_layout(
                egui::vec2(width, 36.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
                    self.app(ui, id);
                },
            );
            ui.checkbox(&mut rule.floating, "Float")
                .on_hover_text(format!("Always float {id}"));
            ui.label("Open on");
            self.picker(ui, &mut rule.workspace);
            if ui
                .button("Remove")
                .on_hover_text(format!("Remove rule for {id}"))
                .clicked()
            {
                return Some(Rule::default());
            }
            (&rule != original).then_some(rule)
        })
        .inner
    }

    fn page(&self, ui: &mut egui::Ui, adding: &mut Option<Draft>) -> Option<(String, Rule)> {
        ui.set_max_width(ui.available_width().min(650.0));
        ui.spacing_mut().interact_size.y = 26.0;
        ui.label("Choose how new windows open. Existing windows stay where they are.");
        ui.add_space(12.0);
        if adding.as_ref().is_some_and(|d| d.scope != self.scope) {
            *adding = None;
        }
        ui.horizontal(|ui| {
            ui.strong("Launch rules");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if adding.is_none() && ui.button("+ Add app").clicked() {
                    *adding = Some(Draft {
                        scope: self.scope.iter().map(|s| (*s).to_owned()).collect(),
                        id: String::new(),
                        rule: Rule {
                            floating: true,
                            workspace: None,
                        },
                    });
                }
            });
        });
        if let Some(draft) = adding {
            ui.separator();
            if let Some(commit) = ui.push_id("new", |ui| self.add(ui, draft)).inner {
                let edit = commit.then(|| (draft.id.clone(), draft.rule.clone()));
                *adding = None;
                if edit.is_some() {
                    return edit;
                }
            }
        }
        let apps = entries(self.doc, self.scope);
        if let Some(apps) = apps.filter(|t| !t.is_empty()) {
            for (id, item) in apps.iter() {
                ui.separator();
                if let Some(rule) = ui
                    .push_id(("launch", id), |ui| self.row(ui, id, &read(item)))
                    .inner
                {
                    return Some((id.to_owned(), rule));
                }
                if let Some(layer) =
                    overriding_scope(self.doc, self.snapshot.profile, self.scope, id)
                {
                    ui.small(format!(
                        "On this system, the {layer} rule takes precedence."
                    ));
                }
            }
        } else if adding.is_none() {
            ui.separator();
            ui.label("No launch rules. Add a running app or enter an app ID.");
        }
        ui.separator();
        ui.small("Current opens on the workspace you’re using. Choose Current and turn off Float to remove a rule.");
        ui.add_space(10.0);
        ui.strong("Custom callbacks");
        ui.label("Matching on-window-detected callbacks run after launch rules, in file order. They can change the workspace or layout.");
        None
    }
}

impl Rules {
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        snapshot: &Snapshot,
        scope: &[&str],
        quick: Option<&str>,
    ) {
        self.quick_changed = false;
        self.manage = false;
        let scope = quick.map_or(scope, |id| quick_scope(doc, snapshot.profile, id));
        let view = View {
            doc,
            snapshot,
            scope,
        };
        let edit = ui
            .push_id(("rules", scope, quick), |ui| {
                if let Some(id) = quick {
                    view.quick(ui, id, self).map(|rule| (id.to_owned(), rule))
                } else {
                    self.choosing = None;
                    view.page(ui, &mut self.adding)
                }
            })
            .inner;
        if let Some((id, rule)) = edit {
            self.invalid_table = id.trim().is_empty()
                || id.chars().any(char::is_control)
                || if quick.is_some() {
                    write_quick(doc, scope, &id, &rule).is_none()
                } else {
                    write(doc, scope, &id, &rule).is_none()
                };
            self.quick_changed = quick.is_some() && !self.invalid_table;
        }
        if self.invalid_table {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "Check the app ID and app-launch table in your configuration.",
            );
        }
    }
}
