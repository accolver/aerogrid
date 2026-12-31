//! Launch preferences for the settings page and the focused tray editor.
mod config;

use eframe::egui;
use toml_edit::DocumentMut;

use super::{Snapshot, design, shortcuts::workspace_shortcut};
use config::{Rule, active_scope, effective, ids, label, write};

pub(super) fn count(doc: &DocumentMut) -> usize {
    ids(doc).len()
}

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
    id: String,
    rule: Rule,
}

struct View<'a> {
    doc: &'a DocumentMut,
    snapshot: &'a Snapshot,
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
    fn new(view: &View<'_>) -> Self {
        let rows = view
            .snapshot
            .workspaces
            .iter()
            .map(|id| {
                let mut text = label(view.doc, view.snapshot.profile, id);
                let shortcut =
                    workspace_shortcut(view.doc, active_scope(view.snapshot.profile), id);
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
    fn app(&self, ui: &mut egui::Ui, id: &str, quick: bool) {
        let name = self
            .snapshot
            .apps
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let width = ui.available_width();
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(32.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 8, design::tint(ui));
            let initial = name
                .rsplit('.')
                .next()
                .and_then(|s| s.chars().next())
                .unwrap_or('?');
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                initial.to_uppercase().to_string(),
                egui::FontId::proportional(17.0),
                design::accent(ui),
            );
            let remaining = width - 32.0 - ui.spacing().item_spacing.x;
            ui.vertical(|ui| {
                ui.set_width(remaining);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(design::bold(name, 13.0)).truncate())
                    .on_hover_text(name);
                if quick || name != id {
                    let detail = if quick { "Follow on launch" } else { id };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(detail)
                                .size(11.5)
                                .color(design::muted(ui)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(id);
                }
            });
        });
    }

    fn picker(&self, ui: &mut egui::Ui, workspace: &mut Option<String>) {
        let selected = workspace.as_deref().map_or_else(
            || "Current".to_owned(),
            |id| label(self.doc, self.snapshot.profile, id),
        );
        let key = ui.make_persistent_id("workspace-search");
        let cached = ui.data_mut(|data| data.remove_temp::<Picker>(key));
        egui::ComboBox::from_id_salt("destination")
            .width(146.0)
            .height(260.0)
            .close_behavior(egui::popup::PopupCloseBehavior::CloseOnClickOutside)
            .selected_text(&selected)
            .truncate()
            .show_ui(ui, |ui| {
                ui.set_width(250.0);
                let mut picker = cached.unwrap_or_else(|| Picker::new(self));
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
        ui.horizontal(|ui| {
            ui.label("Always float");
            design::toggle(ui, &mut rule.floating);
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Open on");
            self.picker(ui, &mut rule.workspace);
        });
    }

    fn quick(&self, ui: &mut egui::Ui, id: &str, state: &mut Rules) -> Option<Rule> {
        let original = effective(self.doc, self.snapshot.profile, id);
        let mut rule = original.clone();
        ui.set_max_width(ui.available_width().min(340.0));
        ui.spacing_mut().interact_size.y = 26.0;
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
        self.app(ui, id, true);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(design::bold("Always float", 13.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                design::toggle(ui, &mut rule.floating);
            });
        });
        ui.add_space(4.0);
        let selected = rule.workspace.as_deref().map_or_else(
            || "Current".to_owned(),
            |id| label(self.doc, self.snapshot.profile, id),
        );
        if ui
            .add_sized(
                [ui.available_width(), 30.0],
                egui::Button::new(format!("Open on    {selected}    ›"))
                    .frame(false)
                    .truncate(),
            )
            .clicked()
        {
            state.choosing = Some((id.to_owned(), Picker::new(self)));
        }
        ui.add_space(5.0);
        ui.separator();
        if ui.link("Manage app rules…  ↗").clicked() {
            state.manage = true;
        }
        (rule != original).then_some(rule)
    }

    fn add(&self, ui: &mut egui::Ui, draft: &mut Draft) -> Option<bool> {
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
        let duplicate = ids(self.doc).contains(&draft.id.as_str());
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

    fn row(&self, ui: &mut egui::Ui, id: Option<&str>) -> Option<Rule> {
        let height = if id.is_some() { 65.0 } else { 34.0 };
        let size = egui::vec2(ui.available_width(), height);
        let rect = egui::Rect::from_min_size(ui.next_widget_position(), size);
        if id.is_none() || ui.rect_contains_pointer(rect) {
            let color = if id.is_none() {
                design::muted(ui).gamma_multiply(0.09)
            } else {
                design::tint(ui)
            };
            ui.painter().rect_filled(rect, 6, color);
        }
        ui.allocate_ui_with_layout(
            size,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_size(size);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(14.0);
                let float_width = (size.x * 0.145).min(94.0);
                let app_width = ui.available_width() - float_width - 146.0 - 24.0 - 14.0 - 24.0;
                let Some(id) = id else {
                    let muted = design::muted(ui);
                    ui.allocate_ui(egui::vec2(app_width, height), |ui| {
                        ui.set_width(app_width);
                        ui.colored_label(muted, "Application");
                    });
                    ui.allocate_ui(egui::vec2(float_width, height), |ui| {
                        ui.set_width(float_width);
                        ui.colored_label(muted, "Float");
                    });
                    ui.colored_label(muted, "Open on");
                    return None;
                };
                let original = effective(self.doc, self.snapshot.profile, id);
                let mut rule = original.clone();
                ui.allocate_ui(egui::vec2(app_width, height), |ui| {
                    ui.set_width(app_width);
                    self.app(ui, id, false);
                });
                ui.allocate_ui(egui::vec2(float_width, height), |ui| {
                    ui.set_width(float_width);
                    design::toggle(ui, &mut rule.floating)
                        .on_hover_text(format!("Always float {id}"));
                });
                ui.spacing_mut().interact_size.y = 30.0;
                self.picker(ui, &mut rule.workspace);
                if remove_button(ui, id) {
                    return Some(Rule::default());
                }
                (rule != original).then_some(rule)
            },
        )
        .inner
    }

    fn page(&self, ui: &mut egui::Ui, adding: &mut Option<Draft>) -> Option<(String, Rule)> {
        ui.set_max_width(ui.available_width().min(644.0));
        ui.spacing_mut().interact_size.y = 26.0;
        ui.colored_label(
            design::muted(ui),
            "When an app launches, follow it to its workspace. Later windows won’t switch your workspace.",
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(design::bold("Launch rules", 14.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if adding.is_none()
                    && ui
                        .add_sized(
                            [104.0, 32.0],
                            egui::Button::new(design::bold("+   Add app", 13.0)),
                        )
                        .clicked()
                {
                    *adding = Some(Draft {
                        id: String::new(),
                        rule: Rule {
                            floating: true,
                            workspace: None,
                        },
                    });
                }
            });
        });
        if let Some(draft) = adding
            && let Some(commit) = design::card(ui)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.push_id("new", |ui| self.add(ui, draft)).inner
                })
                .inner
        {
            let edit = commit.then(|| (draft.id.clone(), draft.rule.clone()));
            *adding = None;
            if edit.is_some() {
                return edit;
            }
        }
        ui.add_space(5.0);
        let apps = ids(self.doc);
        let edit = design::card(ui)
            .inner_margin(0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if apps.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(16.0);
                        ui.colored_label(
                            design::muted(ui),
                            "No launch rules. Add a running app or enter an app ID.",
                        );
                        ui.add_space(16.0);
                    });
                    return None;
                }
                ui.spacing_mut().item_spacing.y = 0.0;
                self.row(ui, None);
                for id in apps {
                    let (line, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 1.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(line, 0, design::border(ui));
                    if let Some(rule) = ui
                        .push_id(("launch", id), |ui| self.row(ui, Some(id)))
                        .inner
                    {
                        return Some((id.to_owned(), rule));
                    }
                }
                None
            })
            .inner;
        ui.add_space(10.0);
        ui.colored_label(design::muted(ui), "“Current” uses the workspace you’re on at launch. Turn off Float and choose Current to clear the rule. Edits apply across operating systems.");
        self.custom_rules(ui);
        edit
    }

    fn custom_rules(&self, ui: &mut egui::Ui) {
        ui.add_space(18.0);
        ui.label(design::bold("Custom rules", 14.0));
        ui.add_space(4.0);
        design::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut found = false;
            for scope in config::SCOPES {
                if let Some(callbacks) = config::at(self.doc, scope).and_then(|t| t.get("on-window-detected")) {
                    found = true;
                    ui.push_id(scope, |ui| {
                        ui.collapsing("Window detection rules", |ui| {
                            ui.label("These run after launch rules. Edit them in your configuration file.");
                            ui.monospace(callbacks.to_string());
                        });
                    });
                }
            }
            if !found {
                ui.collapsing("Window detection rules", |ui| {
                    ui.label("Add on-window-detected callbacks in your configuration file to match specific windows. They run after launch rules.");
                });
            }
        });
    }
}

fn remove_button(ui: &mut egui::Ui, id: &str) -> bool {
    let response = ui
        .add_sized([24.0, 28.0], egui::Button::new("").frame(false))
        .on_hover_text(format!("Remove rule for {id}"));
    let center = response.rect.center();
    let stroke = egui::Stroke::new(
        1.2_f32,
        if response.hovered() {
            ui.visuals().error_fg_color
        } else {
            design::muted(ui)
        },
    );
    let point = |x, y| center + egui::vec2(x, y);
    let painter = ui.painter();
    painter.line_segment([point(-6.0, -4.0), point(6.0, -4.0)], stroke);
    painter.line_segment([point(-2.0, -6.0), point(2.0, -6.0)], stroke);
    painter.add(egui::Shape::line(
        vec![
            point(-4.5, -4.0),
            point(-3.5, 6.0),
            point(3.5, 6.0),
            point(4.5, -4.0),
        ],
        stroke,
    ));
    for x in [-1.4, 1.4] {
        painter.line_segment([point(x, -1.5), point(x, 3.5)], stroke);
    }
    response.clicked()
}

impl Rules {
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        snapshot: &Snapshot,
        _scope: &[&str],
        quick: Option<&str>,
    ) {
        self.quick_changed = false;
        self.manage = false;
        let view = View { doc, snapshot };
        let edit = ui
            .push_id(("rules", quick), |ui| {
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
                || write(doc, &id, &rule).is_none();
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
