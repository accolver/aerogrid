//! Simple, editable placement rules. Arbitrary callbacks stay in the TOML editor.
use super::{
    Rule, View, design, effective, ids, label, storage,
    title_rule::{self, SavedTitle},
    write,
};
use aero_config::WindowLaunchLayout;
use eframe::egui;
use std::collections::HashMap;
use toml_edit::DocumentMut;

#[cfg(test)]
mod tests;

pub(super) enum Target {
    App(String),
    Exact(String, String),
    Title(SavedTitle),
}

impl Target {
    fn app_id(&self) -> &str {
        match self {
            Self::App(id) | Self::Exact(id, _) => id,
            Self::Title(saved) => &saved.app_id,
        }
    }

    fn condition(&self) -> String {
        match self {
            Self::App(_) => "All windows".into(),
            Self::Exact(_, title) => format!("Exact title: {title} (case-sensitive)"),
            Self::Title(saved) => format!("{}: {}", saved.kind.label(), saved.text),
        }
    }

    fn remove(&self, doc: &mut DocumentMut) -> bool {
        match self {
            Self::App(id) => write(doc, id, &Rule::default()).is_some(),
            Self::Exact(id, title) => storage::write(doc, id, title, None).is_some(),
            Self::Title(saved) => title_rule::remove_title(doc, saved),
        }
    }
}

pub(super) struct Confirmation {
    target: Target,
    original: String,
}

impl Confirmation {
    pub(super) fn new(target: Target, doc: &DocumentMut) -> Self {
        Self {
            target,
            original: doc.to_string(),
        }
    }

    pub(super) fn show(
        &self,
        ctx: &egui::Context,
        apps: &[super::AppInfo],
        icons: &mut HashMap<String, Option<egui::TextureHandle>>,
    ) -> Option<bool> {
        let frame = egui::Frame::window(&ctx.style())
            .inner_margin(24)
            .corner_radius(15);
        let modal = egui::Modal::new("delete-placement-rule".into()).frame(frame).show(ctx, |ui| {
            ui.set_width(375.0_f32.min(ctx.screen_rect().width() - 64.0));
            ui.label(design::bold("Delete this rule?", 18.0));
            ui.add_space(10.0);
            design::card(ui).inner_margin(12).show(ui, |ui| {
                ui.set_width(ui.available_width());
                View::app_identity(ui,apps,self.target.app_id(),icons);
                ui.add_space(4.0);
                egui::ScrollArea::vertical().max_height(90.0).show(ui, |ui| {
                    ui.label(self.target.condition());
                });
            });
            ui.add_space(10.0);
            let message = match self.target {
                Target::App(_) => "This removes the app default and simple launch rules on all platforms. Title rules stay in place.",
                Target::Exact(_,_) => "This removes the exact title rule and its platform overrides. Other titles stay in place.",
                Target::Title(_) => "Only this title rule will be removed. Later rules may apply to these windows.",
            };
            ui.colored_label(design::muted(ui),message);
            ui.add_space(15.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if delete_button(ui).clicked(){return Some(true);}
                if ui.add_sized([76.0,34.0],egui::Button::new("Cancel")).clicked(){return Some(false);}
                None
            }).inner
        });
        if modal.should_close() {
            Some(false)
        } else {
            modal.inner
        }
    }

    pub(super) fn apply(self, doc: &mut DocumentMut) -> bool {
        if doc.to_string() != self.original {
            return false;
        }
        let mut updated = doc.clone();
        if !self.target.remove(&mut updated) {
            return false;
        }
        *doc = updated;
        true
    }
}

fn delete_button(ui: &mut egui::Ui) -> egui::Response {
    ui.scope(|ui| {
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(186, 49, 54);
        widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(207, 56, 61);
        widgets.active.weak_bg_fill = egui::Color32::from_rgb(156, 36, 42);
        ui.add(
            egui::Button::new(design::bold("Delete rule", 12.5).color(egui::Color32::WHITE))
                .stroke(egui::Stroke::NONE)
                .corner_radius(7)
                .min_size(egui::vec2(96.0, 34.0)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

struct Row {
    target: Target,
    workspace: Option<String>,
    layout: &'static str,
}

impl Row {
    fn placement(target: Target, rule: &Rule) -> Self {
        let callback = matches!(target, Target::Title(_));
        Self {
            target,
            workspace: rule.workspace.clone(),
            layout: if rule.floating {
                "Floating"
            } else if callback {
                "Layout unchanged"
            } else {
                "Default layout"
            },
        }
    }
}

impl View<'_> {
    fn saved_rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for id in ids(self.doc) {
            let rule = effective(self.doc, self.snapshot.profile, id);
            rows.push(Row::placement(Target::App(id.to_owned()), &rule));
        }
        for (id, titles) in self.saved {
            for (title, rule) in titles {
                rows.push(Row {
                    target: Target::Exact(id.clone(), title.clone()),
                    workspace: rule.workspace.clone(),
                    layout: match rule.layout {
                        WindowLaunchLayout::Default => "Default layout",
                        WindowLaunchLayout::Tiling => "Tiled",
                        WindowLaunchLayout::Floating => "Floating",
                    },
                });
            }
        }
        for saved in title_rule::saved_titles(self.doc) {
            let rule = saved.rule.clone();
            rows.push(Row::placement(Target::Title(saved), &rule));
        }
        rows.sort_by(|a, b| a.target.app_id().cmp(b.target.app_id()));
        rows
    }

    pub(super) fn saved_rules(
        &self,
        ui: &mut egui::Ui,
        icons: &mut HashMap<String, Option<egui::TextureHandle>>,
    ) -> Option<Confirmation> {
        let rows = self.saved_rows();
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.label(design::bold("Saved rules", 15.0));
            ui.weak(rows.len().to_string());
        });
        ui.add_space(4.0);
        let mut pending = None;
        design::card(ui).inner_margin(12).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if rows.is_empty() {
                ui.weak("No saved rules yet.");
            }
            for (index, row) in rows.into_iter().enumerate() {
                if index != 0 {
                    ui.separator();
                }
                let workspace = row.workspace.as_deref().map_or_else(
                    || {
                        if matches!(row.target, Target::Title(_)) {
                            "Workspace unchanged".into()
                        } else {
                            "Current workspace".into()
                        }
                    },
                    |ws| format!("Workspace {}", label(self.doc, self.snapshot.profile, ws)),
                );
                let id = row.target.app_id();
                let condition = row.target.condition();
                let delete = ui
                    .push_id(("saved-rule", index), |ui| {
                        ui.horizontal(|ui| {
                            let width = ui.available_width();
                            ui.allocate_ui(egui::vec2(width * 0.35, 40.0), |ui| {
                                self.app(ui, id, icons);
                            });
                            ui.allocate_ui(
                                egui::vec2((width * 0.65 - 90.0).max(80.0), 40.0),
                                |ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 3.0;
                                        ui.add(egui::Label::new(&condition).truncate())
                                            .on_hover_text(&condition);
                                        let action = format!("{workspace} · {}", row.layout);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&action)
                                                    .small()
                                                    .color(design::muted(ui)),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(action);
                                    });
                                },
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.button("Delete")
                                    .on_hover_text(format!("Delete {id} · {condition}"))
                                    .clicked()
                            })
                            .inner
                        })
                        .inner
                    })
                    .inner;
                if delete {
                    pending = Some(Confirmation::new(row.target, self.doc));
                }
            }
        });
        pending
    }
}
