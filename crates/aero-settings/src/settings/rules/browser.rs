//! A window selection is identified by its window ID, never its app or list position.
use super::{
    Rule, View, design, ids,
    running::{Refresh, Window},
    title_rule::{Match, write_title},
    write,
};
use eframe::egui;
use toml_edit::DocumentMut;

// Do not derive Debug: titles and search text may contain private data.
#[derive(Default)]
pub(super) struct Browser {
    pub(super) manage: bool,
    icons: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    refresh: Refresh,
    history: Option<History>,
    open: bool,
    search: String,
    selected: Option<u64>,
    rule: Rule,
    loaded: Option<(String, Rule)>,
    limit: bool,
    kind: Match,
    text: String,
    error: Option<&'static str>,
}

const TITLE_ID: &str = "app-rules-browser-title";
const SEARCH_ID: &str = "app-rules-browser-search";

// Revert and session replacement can drop the editor without a Cancel click.
struct History(egui::Context);

impl History {
    fn clear(&self, field: &str) {
        self.0
            .data_mut(|data| data.remove::<egui::text_edit::TextEditState>(egui::Id::new(field)));
    }
}

impl Drop for History {
    fn drop(&mut self) {
        self.clear(TITLE_ID);
        self.clear(SEARCH_ID);
    }
}

impl Browser {
    pub(super) fn close(&mut self) {
        self.refresh.invalidate();
        *self = Self {
            refresh: std::mem::take(&mut self.refresh),
            ..Self::default()
        };
    }

    fn reload(&mut self) {
        self.close();
        self.open = true;
        self.refresh.request_windows();
    }

    fn select(&mut self, window: &Window) {
        if self.selected == Some(window.id) {
            return;
        }
        if let Some(history) = &self.history {
            history.clear(TITLE_ID);
        }
        self.selected = Some(window.id);
        self.limit = false;
        self.kind = Match::Contains;
        self.text.clone_from(&window.title);
        self.error = None;
    }

    fn current(&self) -> Option<&Window> {
        let id = self.selected?;
        self.refresh.windows().iter().find(|w| w.id == id)
    }

    fn reconcile_selection(&mut self, previous: Option<&Window>) {
        if self.selected.is_none() {
            return;
        }
        if let (Some(window), Some(old)) = (self.current(), previous)
            && window.app_id == old.app_id
        {
            // Never overwrite an in-progress title edit, even if a tab changed its caption.
            if !self.limit && self.text == old.title && self.text != window.title {
                self.text = window.title.clone();
            }
            return;
        }
        if let Some(history) = &self.history {
            history.clear(TITLE_ID);
        }
        self.selected = None;
        self.loaded = None;
        self.limit = false;
        self.kind = Match::Contains;
        self.text.clear();
        self.rule = Rule::default();
        self.error = None;
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, view: &View<'_>) -> bool {
        if !self.open {
            self.reload();
        }
        self.history
            .get_or_insert_with(|| History(ui.ctx().clone()));
        let pending = self.refresh.is_pending();
        let previous = if pending {
            self.current().cloned()
        } else {
            None
        };
        self.refresh.poll_windows(ui.ctx());
        if pending && !self.refresh.is_pending() && !self.refresh.failed() {
            self.reconcile_selection(previous.as_ref());
        }
        if self.selected.is_none()
            && let Some(first) = self
                .refresh
                .windows()
                .iter()
                .find(|w| view.snapshot.focus_app.as_ref() == Some(&w.app_id))
                .or_else(|| self.refresh.windows().first())
        {
            self.select(&first.clone());
        }
        ui.spacing_mut().interact_size.y = 28.0;
        ui.horizontal(|ui| {
            ui.label(design::bold("Active windows", 15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Refresh")
                    .on_hover_text("Refresh the window list now")
                    .clicked()
                    && !self.refresh.is_pending()
                {
                    self.refresh.request_windows();
                }
                if ui
                    .button("Manage defaults")
                    .on_hover_text("Edit app defaults, exact window titles or add a closed app")
                    .clicked()
                {
                    self.manage = true;
                }
            });
        });
        ui.add_space(3.0);
        design::card(ui)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if self.refresh.windows().is_empty() {
                    ui.weak(if self.refresh.failed() {
                        "Couldn’t load windows. Retrying…"
                    } else if self.refresh.is_pending() && !self.refresh.has_snapshot() {
                        "Loading windows…"
                    } else {
                        "No running windows with an app ID."
                    });
                    return false;
                }
                if self.refresh.failed() {
                    ui.weak("Showing the last window list. Retrying…");
                }
                if ui.available_width() < 505.0 {
                    self.list(ui);
                    ui.separator();
                    self.editor(ui, view)
                } else {
                    let top = ui.cursor().top();
                    let x = ui.max_rect().center().x;
                    ui.spacing_mut().item_spacing.x = 26.0;
                    let result = ui.columns(2, |cols| {
                        for col in cols.iter_mut() {
                            col.spacing_mut().item_spacing.x = 9.0;
                        }
                        self.list(&mut cols[0]);
                        self.editor(&mut cols[1], view)
                    });
                    ui.painter().vline(
                        x,
                        top - 13.0..=ui.min_rect().bottom() + 13.0,
                        (1.0, design::border(ui)),
                    );
                    result
                }
            })
            .inner
    }

    fn list(&mut self, ui: &mut egui::Ui) {
        let changed = ui
            .add(
                egui::TextEdit::singleline(&mut self.search)
                    .id(egui::Id::new(SEARCH_ID))
                    .hint_text("Search by title or app…")
                    .desired_width(f32::INFINITY),
            )
            .changed();
        let query = self.search.trim().to_lowercase();
        let rows: Vec<_> = self
            .refresh
            .windows()
            .iter()
            .filter(|w| {
                query.is_empty()
                    || [&w.app_name, &w.app_id, &w.title]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&query))
            })
            .collect();
        ui.label(
            egui::RichText::new(format!(
                "{} of {} windows",
                rows.len(),
                self.refresh.windows().len()
            ))
            .small()
            .color(design::muted(ui)),
        );
        if rows.is_empty() {
            ui.weak("No matching windows.");
            return;
        }
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("windows")
            .max_height(265.0)
            .auto_shrink([false, true]);
        if changed {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let mut chosen = None;
        scroll.show_rows(ui, 48.0, rows.len(), |ui, range| {
            for w in &rows[range] {
                if window_row(ui, w, self.selected == Some(w.id), &mut self.icons) {
                    chosen = Some((*w).clone());
                }
            }
        });
        if let Some(window) = chosen {
            self.select(&window);
        }
    }
}

fn window_row(
    ui: &mut egui::Ui,
    w: &Window,
    selected: bool,
    icons: &mut std::collections::HashMap<String, Option<egui::TextureHandle>>,
) -> bool {
    let title = if w.title.trim().is_empty() {
        "Untitled"
    } else {
        w.title.as_str()
    };
    let name = display_name(w);
    let details = format!("{name} · Workspace {}", w.workspace);
    let response = ui
        .push_id(w.id, |ui| {
            let response = ui.add_sized(
                [ui.available_width(), 48.0],
                egui::Button::new("").frame(false),
            );
            let rect = response.rect;
            if selected || response.hovered() {
                ui.painter().rect_filled(
                    rect,
                    4,
                    if selected {
                        design::tint(ui)
                    } else {
                        ui.visuals().widgets.hovered.bg_fill
                    },
                );
            }
            if selected {
                ui.painter()
                    .vline(rect.left() + 1.5, rect.y_range(), (3.0, design::accent(ui)));
            }
            paint_icon(
                ui,
                egui::Rect::from_min_size(
                    rect.min + egui::vec2(10.0, 10.0),
                    egui::Vec2::splat(28.0),
                ),
                w,
                icons,
            );
            // Paint each line independently. Overlay widgets would intercept row clicks.
            for (line, style, color, top) in [
                (
                    title.replace(['\r', '\n'], " "),
                    egui::TextStyle::Body,
                    if selected {
                        design::accent(ui)
                    } else {
                        ui.visuals().text_color()
                    },
                    5.0,
                ),
                (
                    details.clone(),
                    egui::TextStyle::Small,
                    design::muted(ui),
                    26.0,
                ),
            ] {
                let galley = egui::WidgetText::from(line).into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    response.rect.width() - 54.0,
                    style,
                );
                ui.painter()
                    .galley(response.rect.min + egui::vec2(46.0, top), galley, color);
            }
            response
        })
        .inner;
    response
        .on_hover_text(format!("{title}\n{details}\n{}", w.app_id))
        .clicked()
}

impl Browser {
    fn editor(&mut self, ui: &mut egui::Ui, view: &View<'_>) -> bool {
        let Some(window) = self.current() else {
            ui.weak("Select a window to choose its workspace and layout.");
            return false;
        };
        let app_id = window.app_id.clone();
        let window = window.clone();
        // Read placement from the configuration, not the window's current workspace.
        // A new snapshot of the same app must not reset an in-progress edit.
        let saved = super::effective(view.doc, view.snapshot.profile, &app_id);
        if !self
            .loaded
            .as_ref()
            .is_some_and(|(id, value)| id == &app_id && value == &saved)
        {
            self.rule.clone_from(&saved);
            self.loaded = Some((app_id.clone(), saved));
            self.error = None;
        }
        self.editor_header(ui, view, &window);
        self.rule_controls(ui, view, &app_id)
    }

    fn editor_header(&mut self, ui: &mut egui::Ui, view: &View<'_>, window: &Window) {
        let app_id = &window.app_id;
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(30.0), egui::Sense::hover());
            paint_icon(ui, rect, window, &mut self.icons);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(design::bold(display_name(window), 14.0)).truncate());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("{app_id} · Workspace {}", window.workspace))
                            .small()
                            .color(design::muted(ui)),
                    )
                    .truncate(),
                );
            });
        });
        ui.add_space(5.0);
        ui.horizontal_wrapped(|ui| {
            ui.vertical(|ui| {
                ui.set_width(148.0);
                ui.label("Workspace");
                view.picker(ui, &mut self.rule.workspace);
            });
            ui.add_space(8.0);
            ui.label("Floating");
            design::toggle(ui, &mut self.rule.floating);
        });
        ui.add_space(3.0);
        ui.separator();
        ui.horizontal(|ui| {
            if ui.checkbox(&mut self.limit, "Match Title").changed() { self.error = None; }
            let (rect,info)=ui.allocate_exact_size(egui::Vec2::splat(18.0),egui::Sense::hover());
            let color=if info.hovered(){design::accent(ui)}else{design::muted(ui)};
            ui.painter().circle_stroke(rect.center(),8.0,(1.0,color));
            ui.painter().text(rect.center(),egui::Align2::CENTER_CENTER,"i",egui::FontId::proportional(12.0),color);
            info.on_hover_text("Off: apply to all new windows of this app. On: save the title text to your configuration and apply only to matching windows. Matching ignores case.");
        });
    }

    fn rule_controls(&mut self, ui: &mut egui::Ui, view: &View<'_>, app_id: &str) -> bool {
        let mut valid = self.rule != Rule::default();
        let mut action = "Add rule";
        if self.limit {
            self.title_fields(ui);
            ui.weak("Unset options leave the window’s workspace or layout unchanged.");
            valid &= self.preview(ui, app_id);
            if self.kind == Match::Equals
                && view
                    .saved
                    .get(app_id)
                    .is_some_and(|titles| titles.contains_key(&self.text))
            {
                ui.weak("An exact launch rule takes priority for this title. Edit it in Manage defaults.");
            }
            if !view.callbacks.custom.is_empty() || !view.callbacks.launch_ids.is_empty() {
                ui.weak(
                    "Earlier matching callbacks can stop this rule. Check the order in Edit TOML.",
                );
            }
        } else if ids(view.doc).contains(&app_id) {
            action = "Update rule";
            valid &= self
                .loaded
                .as_ref()
                .is_some_and(|(_, saved)| saved != &self.rule);
            if self.rule == Rule::default() {
                ui.weak("Use Delete under Saved rules to remove this app rule.");
            } else if valid {
                ui.weak("Updates this app across platforms and replaces its simple launch rules.");
            }
        }
        if let Some(msg) = self.error {
            ui.colored_label(ui.visuals().error_fg_color, msg);
        }
        ui.add_space(6.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 34.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                let add = ui
                    .add_enabled(
                        valid,
                        egui::Button::new(
                            egui::RichText::new(action)
                                .color(if ui.visuals().dark_mode {
                                    egui::Color32::BLACK
                                } else {
                                    egui::Color32::WHITE
                                })
                                .strong(),
                        )
                        .fill(design::accent(ui))
                        .min_size(egui::vec2(96.0, 34.0)),
                    )
                    .on_disabled_hover_text(
                        "Change the workspace or Floating setting, then check your match.",
                    )
                    .clicked();
                if self.limit
                    && ui
                        .button("Copy title")
                        .on_hover_text("Copy the original window title")
                        .clicked()
                    && let Some(window) = self.current()
                {
                    ui.ctx().copy_text(window.title.clone());
                }
                add
            },
        )
        .inner
    }

    fn title_fields(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.label("Match title");
                egui::ComboBox::from_id_salt("match-title")
                    .width(106.0)
                    .selected_text(self.kind.label())
                    .show_ui(ui, |ui| {
                        for kind in [Match::Contains, Match::Equals, Match::StartsWith] {
                            ui.selectable_value(&mut self.kind, kind, kind.label());
                        }
                    });
            });
            ui.vertical(|ui| {
                ui.label("Window title");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.text)
                            .id(egui::Id::new(TITLE_ID))
                            .desired_width(f32::INFINITY),
                    )
                    .changed()
                {
                    self.error = None;
                }
            });
        });
    }

    fn preview(&self, ui: &mut egui::Ui, app_id: &str) -> bool {
        if self.text.trim().is_empty() {
            ui.weak("Enter a nonempty title.");
            return false;
        }
        let Ok(matches) = self.kind.pattern(&self.text) else {
            ui.weak("Use a shorter title without control characters.");
            return false;
        };
        let app = self.refresh.windows().iter().filter(|w| w.app_id == app_id);
        let total = app.clone().count();
        let matching = app.filter(|w| matches(&w.title));
        let count = matching.clone().count();
        let noun = if total == 1 { "window" } else { "windows" };
        ui.colored_label(
            design::accent(ui),
            format!("Matches {count} of {total} {noun}"),
        );
        for window in matching.take(3) {
            ui.add(egui::Label::new(&window.title).truncate())
                .on_hover_text(&window.title);
        }
        if count > 3 {
            ui.weak(format!("And {} more", count - 3));
        }
        ui.weak("Title text will be saved in your configuration.");
        count > 0
    }

    pub(super) fn save(&mut self, doc: &mut DocumentMut, profile: aero_config::TargetProfile) {
        let Some(window) = self.current() else {
            return;
        };
        let id = &window.app_id;
        let result = if self.limit {
            write_title(doc, profile, id, self.kind, &self.text, &self.rule)
        } else {
            write(doc, id, &self.rule)
                .ok_or("Check the app ID and app-launch table in your configuration.")
        };
        match result {
            Ok(()) if self.limit => self.close(),
            Ok(()) => {
                self.loaded = None;
                self.error = None;
            }
            Err(msg) => self.error = Some(msg),
        }
    }
}

fn display_name(window: &Window) -> &str {
    if window.app_name.is_empty() {
        &window.app_id
    } else {
        &window.app_name
    }
}

fn paint_icon(
    ui: &egui::Ui,
    rect: egui::Rect,
    window: &Window,
    icons: &mut std::collections::HashMap<String, Option<egui::TextureHandle>>,
) {
    if let Some(texture) = super::cached_app_icon(icons, ui.ctx(), &window.app_id) {
        egui::Image::from_texture(texture)
            .corner_radius(5.0)
            .paint_at(ui, super::fit_icon_rect(rect, texture.size_vec2()));
    } else {
        ui.painter().rect_filled(rect, 6, design::tint(ui));
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            display_name(window)
                .chars()
                .next()
                .unwrap_or('?')
                .to_uppercase()
                .to_string(),
            egui::FontId::proportional(16.0),
            design::accent(ui),
        );
    }
}

impl Match {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Contains => "Contains",
            Self::Equals => "Equals",
            Self::StartsWith => "Starts with",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_browser_discards_text_edit_history() {
        let ctx = egui::Context::default();
        let browser = Browser {
            history: Some(History(ctx.clone())),
            ..Browser::default()
        };
        for field in [TITLE_ID, SEARCH_ID] {
            egui::TextEdit::store_state(
                &ctx,
                egui::Id::new(field),
                egui::text_edit::TextEditState::default(),
            );
        }
        drop(browser);
        for field in [TITLE_ID, SEARCH_ID] {
            assert!(egui::TextEdit::load_state(&ctx, egui::Id::new(field)).is_none());
        }
    }

    fn brave_browser() -> Browser {
        Browser {
            open: true,
            refresh: Refresh::from_windows_json(
                r#"[
                {"window-id":1,"app-bundle-id":"brave-browser","app-name":"Brave","workspace":"1","window-title":"Inbox"},
                {"window-id":2,"app-bundle-id":"brave-browser","app-name":"Brave","workspace":"2","window-title":"Picture-in-Picture"}
            ]"#,
            ),
            ..Browser::default()
        }
    }

    fn snapshot() -> super::super::Snapshot {
        super::super::Snapshot {
            profile: aero_config::TargetProfile::LinuxKde,
            path: None,
            explicit: true,
            native_tabs: false,
            workspaces: vec!["1".into(), "2".into()],
            monitors: Vec::new(),
            apps: Vec::new(),
            focus_app: None,
            open_app_rules: true,
        }
    }

    #[test]
    fn right_pane_loads_saved_app_defaults_and_keeps_edits_across_polls()
    -> Result<(), toml_edit::TomlError> {
        let ctx = egui::Context::default();
        design::install(&ctx);
        let mut doc =
            "[app-launch.antigravity]\nworkspace='C'\n[app-launch.steam]\nfloating=true\n"
                .parse::<DocumentMut>()?;
        let mut snapshot = snapshot();
        snapshot.workspaces.push("C".into());
        let mut rules = super::super::Rules::default();
        rules.browser.open = true;
        let rows = r#"[
          {"window-id":4,"app-bundle-id":"antigravity","app-name":"Antigravity","window-title":"editor","workspace":"1"},
          {"window-id":5,"app-bundle-id":"steam","app-name":"Steam","window-title":"Steam","workspace":"2"},
          {"window-id":6,"app-bundle-id":"other","app-name":"Other","window-title":"other","workspace":"C"}
        ]"#;
        rules.browser.refresh = Refresh::from_windows_json(rows);
        let mut frame = |rules: &mut super::super::Rules, doc: &mut DocumentMut| {
            ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    rules.ui(ui, doc, &mut snapshot, true, true);
                });
            })
        };
        let first = frame(&mut rules, &mut doc);
        assert_eq!(rules.browser.rule.workspace.as_deref(), Some("C"));
        assert!(
            first
                .shapes
                .iter()
                .any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text()=="C"))
        );
        assert!(!rules.browser.rule.floating);
        rules.browser.rule.floating = true;
        rules.browser.search = "editor".into();
        rules.browser.limit = true;
        rules.browser.text = "edit".into();
        rules.browser.refresh = Refresh::from_windows_json(&rows.replace("editor", "new editor"));
        frame(&mut rules, &mut doc);
        assert!(rules.browser.rule.floating && rules.browser.limit);
        assert_eq!(rules.browser.text, "edit");
        assert_eq!(rules.browser.search, "editor");
        rules.browser.search.clear();
        let steam = rules.browser.refresh.windows()[1].clone();
        rules.browser.select(&steam);
        frame(&mut rules, &mut doc);
        assert!(!rules.browser.limit && rules.browser.rule.floating);
        assert_eq!(rules.browser.rule.workspace, None);
        let other = rules.browser.refresh.windows()[2].clone();
        rules.browser.select(&other);
        frame(&mut rules, &mut doc);
        assert_eq!(rules.browser.rule, Rule::default());
        let editor = rules.browser.refresh.windows()[0].clone();
        rules.browser.select(&editor);
        frame(&mut rules, &mut doc);
        assert_eq!(rules.browser.rule.workspace.as_deref(), Some("C"));
        rules.browser.rule.workspace = Some("2".into());
        let changed = frame(&mut rules, &mut doc);
        assert!(
            changed
                .shapes
                .iter()
                .any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text()=="Update rule"))
        );
        rules
            .browser
            .save(&mut doc, aero_config::TargetProfile::LinuxKde);
        assert_eq!(
            doc["app-launch"]["antigravity"]["workspace"].as_str(),
            Some("2")
        );
        assert_eq!(doc["app-launch"]["steam"]["floating"].as_bool(), Some(true));
        Ok(())
    }

    #[test]
    fn live_app_rules_opens_the_two_pane_browser_without_the_legacy_editor() {
        let ctx = egui::Context::default();
        design::install(&ctx);
        let mut rules = super::super::Rules {
            browser: brave_browser(),
            ..Default::default()
        };
        let mut doc = r"[app-launch.closed]
workspace = 'C'
[window-launch.steam.'Friends List']
layout = 'floating'
[[on-window-detected]]
if.app-id = 'hidden'
if.window-title-regex-substring = 'secret.*'
run = 'close'
"
        .parse::<DocumentMut>()
        .unwrap_or_else(|e| panic!("{e}"));
        let mut snapshot = snapshot();
        assert!(
            write_title(
                &mut doc,
                snapshot.profile,
                "brave-browser",
                Match::Contains,
                "Video",
                &Rule {
                    floating: true,
                    workspace: None
                }
            )
            .is_ok()
        );
        snapshot.focus_app = Some("brave-browser".into());
        rules.focus("brave-browser".into());
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(660.0, 900.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    rules.ui(ui, &mut doc, &mut snapshot, true, true);
                });
            },
        );
        let pos = |text: &str| {
            output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == text => Some(t.pos),
                _ => None,
            })
        };
        assert!(
            !rules.refresh.is_pending(),
            "tray focus must not start the hidden editor's IPC worker"
        );
        assert!(pos("Launch rules").is_none());
        assert!(pos("App defaults").is_none());
        assert!(pos("Active windows").is_some());
        assert!(pos("Saved rules").is_some());
        assert!(pos("Saved custom rules").is_none());
        let rendered = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        for expected in [
            "closed",
            "Friends List",
            "Contains: Video",
            "Workspace unchanged · Floating",
        ] {
            assert!(rendered.contains(expected), "{expected}: {rendered}");
        }
        assert!(!rendered.contains("secret.*"));
        let (Some(window), Some(toggle), Some(add)) =
            (pos("Inbox"), pos("Match Title"), pos("Add rule"))
        else {
            panic!("missing window browser controls")
        };
        assert!(window.x < 300.0 && toggle.x > 300.0 && add.y < 480.0);
    }

    #[test]
    fn browser_switch_hides_fields_and_saves_only_the_selected_window_rule() {
        let mut browser = brave_browser();
        let snapshot = snapshot();
        let profile = snapshot.profile;
        let mut doc = DocumentMut::new();
        let mut saved = super::super::windows::Groups::new();
        saved
            .entry("brave-browser".into())
            .or_default()
            .insert("Inbox".into(), aero_config::WindowLaunchRule::default());
        let ctx = egui::Context::default();
        design::install(&ctx);
        let render = |browser: &mut Browser, events: Vec<egui::Event>| {
            let view = View {
                doc: &doc,
                snapshot: &snapshot,
                merge_defaults: true,
                callbacks: super::super::config::callbacks(&doc),
                saved: &saved,
                window: &mut None,
                refresh: None,
            };
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(660.0, 580.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        browser.show(ui, &view);
                    });
                },
            )
        };
        let find = |out: &egui::FullOutput, label: &str| {
            out.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with(label) => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                _ => None,
            })
        };
        let click = |browser: &mut Browser, label: &str| {
            let out = render(browser, vec![]);
            let pos = find(&out, label).unwrap_or_else(|| panic!("missing {label}"));
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            };
            render(
                browser,
                vec![egui::Event::PointerMoved(pos), button(true), button(false)],
            );
            render(browser, vec![])
        };
        let off = click(&mut browser, "Inbox");
        assert!(find(&off, "Brave · Workspace 2").is_some());
        assert!(find(&off, "Window title").is_none());
        let on = click(&mut browser, "Match Title");
        let (Some(mode), Some(title)) = (find(&on, "Match title"), find(&on, "Window title"))
        else {
            panic!("missing title controls")
        };
        assert!(mode.x < title.x && title.x < 660.0 && (mode.y - title.y).abs() < f32::EPSILON);
        assert!(find(&on, "Matches 1 of 2").is_some());
        let title_id = egui::Id::new(TITLE_ID);
        assert!(egui::TextEdit::load_state(&ctx, title_id).is_some());
        browser.kind = Match::Equals;
        assert!(find(&render(&mut browser, vec![]), "An exact launch rule").is_some());
        let switched = click(&mut browser, "Picture-in-Picture");
        assert_eq!(browser.selected, Some(2));
        assert!(egui::TextEdit::load_state(&ctx, title_id).is_none());
        assert!(find(&switched, "Window title").is_none());
        click(&mut browser, "Match Title");
        browser.rule.floating = true;
        browser.save(&mut doc, profile);
        assert!(!browser.open);
        assert!(egui::TextEdit::load_state(&ctx, title_id).is_none());
        assert!(egui::TextEdit::load_state(&ctx, egui::Id::new(SEARCH_ID)).is_none());
        let saved = doc.to_string();
        assert!(saved.contains("Picture-in-Picture") && !saved.contains("Inbox"));
        assert!(!saved.contains("app-launch"));
    }

    #[test]
    fn polling_does_not_replace_a_temporarily_unchecked_title_edit() {
        let mut browser = brave_browser();
        browser.select(&browser.refresh.windows()[0].clone());
        browser.limit = true;
        browser.text = "Important".into();
        browser.limit = false;
        let previous = browser.current().cloned();
        browser.reconcile_selection(previous.as_ref());
        assert_eq!(browser.text, "Important");
    }

    #[test]
    fn selection_change_resets_only_title_options_even_for_another_window_of_the_same_app() {
        let mut draft = Browser::default();
        let first = Window {
            id: 14,
            app_id: "brave-browser".into(),
            app_name: "Brave".into(),
            title: "First".into(),
            workspace: "1".into(),
        };
        let second = Window {
            id: 15,
            title: "Second".into(),
            ..first.clone()
        };
        draft.select(&first);
        draft.rule.floating = true;
        draft.rule.workspace = Some("2".into());
        draft.limit = true;
        draft.kind = Match::Equals;
        draft.text = "edited".into();
        draft.select(&first);
        assert!(draft.limit);
        assert_eq!(draft.text, "edited");
        draft.select(&second);
        assert!(!draft.limit);
        assert_eq!(draft.kind, Match::Contains);
        assert_eq!(draft.text, "Second");
        assert!(draft.rule.floating);
        assert_eq!(draft.rule.workspace.as_deref(), Some("2"));
        draft.limit = true;
        draft.select(&Window {
            id: 16,
            app_id: "other".into(),
            ..second
        });
        assert!(!draft.limit);
        draft.close();
        assert!(draft.selected.is_none() && draft.text.is_empty());
        assert_eq!(draft.rule, Rule::default());
    }
}
