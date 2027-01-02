//! Exact-title rules are explicit overrides, even with Default and Current selected.
use super::{Edit, View, WindowLaunchRule, design, label};
use aero_config::WindowLaunchLayout;
use eframe::egui;
use std::collections::BTreeMap;

pub(super) type Groups = BTreeMap<String, BTreeMap<String, WindowLaunchRule>>;

pub(super) fn groups(rules: BTreeMap<(String, String), WindowLaunchRule>) -> Groups {
    let mut grouped = Groups::new();
    for ((id, title), rule) in rules {
        grouped.entry(id).or_default().insert(title, rule);
    }
    grouped
}

pub(super) fn app_ids<'a>(
    existing: &[&'a str],
    saved: &'a Groups,
    highlighted: Option<&'a str>,
) -> Vec<&'a str> {
    let mut apps = existing.to_vec();
    apps.extend(
        saved
            .keys()
            .map(String::as_str)
            .filter(|id| !existing.contains(id)),
    );
    if let Some(id) = highlighted
        && !apps.contains(&id)
    {
        apps.insert(0, id);
    }
    apps
}

pub(super) struct Draft {
    pub(super) id: String,
    title: String,
    rule: WindowLaunchRule,
    original: Option<WindowLaunchRule>,
}

fn layout_name(layout: WindowLaunchLayout) -> &'static str {
    match layout {
        WindowLaunchLayout::Default => "Default",
        WindowLaunchLayout::Tiling => "Tiled",
        WindowLaunchLayout::Floating => "Floating",
    }
}

impl View<'_> {
    pub(super) fn discard_stale_window_draft(&mut self) {
        self.window.take_if(|draft| {
            draft.original.is_some()
                && self
                    .saved
                    .get(&draft.id)
                    .and_then(|titles| titles.get(&draft.title))
                    != draft.original.as_ref()
        });
    }

    pub(super) fn editing_window(&self, id: &str) -> bool {
        self.window.as_ref().is_some_and(|draft| draft.id == id)
    }

    fn running_titles(&self, ui: &mut egui::Ui, id: &str) -> Option<String> {
        let refresh = self.refresh.as_deref()?;
        let saved = self.saved.get(id);
        let mut titles = refresh
            .titles
            .get(id)?
            .iter()
            .filter(|title| !saved.is_some_and(|rules| rules.contains_key(*title)))
            .peekable();
        titles.peek()?;
        ui.horizontal_wrapped(|ui| {
            ui.weak("Running windows");
            for title in titles {
                if ui
                    .add(egui::Button::new(title).truncate())
                    .on_hover_text(title)
                    .clicked()
                {
                    return Some(title.clone());
                }
            }
            None
        })
        .inner
    }

    fn editor(&mut self, ui: &mut egui::Ui, mut draft: Draft) -> Option<Edit> {
        let id = &draft.id;
        if draft.original.is_some() {
            ui.label(format!("Exact title: “{}”", draft.title));
            if super::storage::has_overlay(self.doc, id, &draft.title) {
                ui.label("Saving or removing this rule replaces its platform-specific settings on all operating systems.");
            }
        } else {
            if let Some(refresh) = &self.refresh {
                refresh.loading(ui);
            }
            ui.horizontal(|ui| {
                ui.label("Exact title");
                ui.add(
                    egui::TextEdit::singleline(&mut draft.title)
                        .hint_text("Enter the window title, including spaces")
                        .desired_width(350.0),
                );
            });
        }
        ui.colored_label(design::muted(ui), "Matches the exact, case-sensitive title when the window first opens. Saving writes this title to your config; it may contain private information.");
        ui.horizontal(|ui| {
            ui.label("Layout");
            for layout in [
                WindowLaunchLayout::Default,
                WindowLaunchLayout::Tiling,
                WindowLaunchLayout::Floating,
            ] {
                ui.radio_value(&mut draft.rule.layout, layout, layout_name(layout));
            }
        });
        ui.horizontal(|ui| {
            ui.label("Open on");
            self.picker(ui, &mut draft.rule.workspace);
        });
        ui.weak("Overrides both app settings. Default uses normal window behavior; Current uses your current workspace.");
        let duplicate = draft.original.is_none()
            && self
                .saved
                .get(id)
                .is_some_and(|rules| rules.contains_key(&draft.title));
        if duplicate {
            ui.label("This title already has a rule. Select it above to edit it.");
        }
        let valid = !duplicate
            && !draft.title.trim().is_empty()
            && !draft.title.chars().any(char::is_control);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(valid, egui::Button::new("Save window rule"))
                .clicked()
            {
                return Some(Edit::Window(draft.id, draft.title, Some(draft.rule)));
            }
            if draft.original.is_some() && ui.button("Remove window rule").clicked() {
                let remove = Edit::Window(draft.id.clone(), draft.title.clone(), None);
                *self.window = Some(draft);
                return Some(remove);
            }
            if !ui.button("Cancel").clicked() {
                *self.window = Some(draft);
            }
            None
        })
        .inner
    }

    pub(super) fn window_rules(&mut self, ui: &mut egui::Ui, id: &str) -> Option<Edit> {
        ui.push_id(("windows", id), |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            if let Some(saved) = self.saved.get(id) {
                for (title, rule) in saved {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(egui::Button::new(title).truncate())
                            .on_hover_text(title)
                            .clicked()
                        {
                            *self.window = Some(Draft {
                                id: id.to_owned(),
                                title: title.clone(),
                                rule: rule.clone(),
                                original: Some(rule.clone()),
                            });
                        }
                        let workspace = rule.workspace.as_deref().map_or_else(
                            || "Current".to_owned(),
                            |ws| label(self.doc, self.snapshot.profile, ws),
                        );
                        let layout = layout_name(rule.layout);
                        ui.weak(format!("{layout} · {workspace}"));
                        if super::storage::has_overlay(self.doc, id, title) {
                            ui.weak("Platform-specific");
                        }
                    });
                }
            }
            let selected = self.running_titles(ui, id);
            if selected.is_some()
                || (!self.editing_window(id) && ui.button("+ Window rule").clicked())
            {
                if let Some(refresh) = &mut self.refresh {
                    refresh.request();
                    ui.ctx().request_repaint();
                }
                *self.window = Some(Draft {
                    id: id.to_owned(),
                    title: selected.unwrap_or_default(),
                    rule: WindowLaunchRule::default(),
                    original: None,
                });
            }
            let draft = self.window.take_if(|draft| draft.id == id)?;
            self.editor(ui, draft)
        })
        .inner
    }
}
