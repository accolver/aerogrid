//! Launch preferences for the settings page and the focused tray editor.
mod browser;
mod custom;
mod running;
mod saved;
mod title_rule;
mod windows;

use aero_config::WindowLaunchRule;
use aero_daemon::app_rules::config::window as storage;

use aero_daemon::app_rules::config;
use aero_daemon::desktop::{
    AppIcon, AppInfo, MAX_APP_ICON_PNG_SIDE, resolve_app_icon, validate_png_dimensions,
};
use eframe::egui;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use toml_edit::DocumentMut;

use super::{Snapshot, design, shortcuts::workspace_shortcut_with_defaults};
pub(super) use config::callback_workspaces;
use config::{Rule, active_scope, effective, ids, label, write};

pub(super) fn count(doc: &DocumentMut) -> usize {
    ids(doc).len() + storage::count(doc) + title_rule::saved_titles(doc).len()
}

const MAX_CACHED_ICONS: usize = 128;
const MAX_RUNNING_APP_ROWS: usize = 4;

fn running_apps_popup_id(ui: &egui::Ui, loading: bool, visible_rows: usize) -> egui::Id {
    let salt = egui::Id::new(("running-apps", loading, visible_rows));
    ui.make_persistent_id(salt).with("popup")
}

fn running_apps_menu_height(ctx: &egui::Context) -> f32 {
    let spacing = &ctx.style().spacing;
    let row_height = spacing.interact_size.y;
    let rows = f32::from(u8::try_from(MAX_RUNNING_APP_ROWS).unwrap_or(4));
    row_height * rows + spacing.item_spacing.y * (rows - 1.0)
}

#[derive(Default)]
pub(super) struct Rules {
    adding: Option<Draft>,
    browser: browser::Browser,
    window: Option<windows::Draft>,
    refresh: running::Refresh,
    highlighted: Option<String>,
    scroll_to_highlighted: bool,
    invalid_table: bool,
    // None hides the legacy complex editor; Some tracks its guide visibility.
    show_guide: Option<bool>,
    deletion: Option<saved::Confirmation>,
    icons: HashMap<String, Option<egui::TextureHandle>>,
}

impl std::fmt::Debug for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rules")
            .field("adding", &self.adding)
            .field("editing_window", &self.window.is_some())
            .field("refresh_pending", &self.refresh.is_pending())
            .field("highlighted", &self.highlighted)
            .field("scroll_to_highlighted", &self.scroll_to_highlighted)
            .field("invalid_table", &self.invalid_table)
            .field("show_guide", &self.show_guide)
            .field("cached_icons", &self.icons.len())
            // Window titles and search text may contain private data.
            .finish_non_exhaustive()
    }
}

fn decode_app_icon_image(icon: AppIcon) -> Option<egui::ColorImage> {
    match icon {
        AppIcon::PremultipliedRgba {
            width,
            height,
            pixels,
        } => {
            let w = usize::try_from(width).ok()?;
            let h = usize::try_from(height).ok()?;
            let expected = w.checked_mul(h)?.checked_mul(4)?;
            (w > 0
                && h > 0
                && width <= MAX_APP_ICON_PNG_SIDE
                && height <= MAX_APP_ICON_PNG_SIDE
                && pixels.len() == expected)
                .then(|| egui::ColorImage::from_rgba_premultiplied([w, h], &pixels))
        }
        AppIcon::Png(bytes) => {
            validate_png_dimensions(&bytes, MAX_APP_ICON_PNG_SIDE)?;
            let decoded = eframe::icon_data::from_png_bytes(&bytes).ok()?;
            let w = usize::try_from(decoded.width).ok()?;
            let h = usize::try_from(decoded.height).ok()?;
            let expected = w.checked_mul(h)?.checked_mul(4)?;
            (w > 0
                && h > 0
                && decoded.width <= MAX_APP_ICON_PNG_SIDE
                && decoded.height <= MAX_APP_ICON_PNG_SIDE
                && decoded.rgba.len() == expected)
                .then(|| egui::ColorImage::from_rgba_unmultiplied([w, h], &decoded.rgba))
        }
    }
}

fn prune_icon_cache(icons: &mut HashMap<String, Option<egui::TextureHandle>>, active_ids: &[&str]) {
    if icons.len() >= MAX_CACHED_ICONS {
        let keep: HashSet<&str> = active_ids.iter().copied().collect();
        icons.retain(|k, _| keep.contains(k.as_str()));
    }
}

fn cached_app_icon<'a>(
    icons: &'a mut HashMap<String, Option<egui::TextureHandle>>,
    ctx: &egui::Context,
    id: &str,
) -> Option<&'a egui::TextureHandle> {
    if !icons.contains_key(id) {
        if icons.len() >= MAX_CACHED_ICONS {
            return None;
        }
        let texture = resolve_app_icon(id, 64)
            .and_then(decode_app_icon_image)
            .map(|image| {
                ctx.load_texture(
                    format!("app-icon:{id}"),
                    image,
                    egui::TextureOptions::LINEAR,
                )
            });
        icons.insert(id.to_owned(), texture);
    }
    icons.get(id).and_then(Option::as_ref)
}

fn fit_icon_rect(bounds: egui::Rect, tex_size: egui::Vec2) -> egui::Rect {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width() / tex_size.x).min(bounds.height() / tex_size.y);
    let fitted = tex_size * scale;
    egui::Rect::from_center_size(bounds.center(), fitted)
}

impl Rules {
    pub(super) fn focus(&mut self, app_id: String) {
        self.highlighted = Some(app_id);
        self.scroll_to_highlighted = true;
    }

    #[cfg(test)]
    pub(super) fn highlighted(&self) -> Option<&str> {
        self.highlighted.as_deref()
    }
}

#[derive(Debug, Default)]
struct Draft {
    id: String,
    rule: Rule,
}

enum Edit {
    App(String, Rule),
    Window(String, String, Option<WindowLaunchRule>),
}

struct View<'a> {
    doc: &'a DocumentMut,
    snapshot: &'a Snapshot,
    merge_defaults: bool,
    callbacks: config::Callbacks<'a>,
    refresh: Option<&'a mut running::Refresh>,
    saved: &'a windows::Groups,
    window: &'a mut Option<windows::Draft>,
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
                let shortcut = workspace_shortcut_with_defaults(
                    view.doc,
                    active_scope(view.snapshot.profile),
                    id,
                    view.merge_defaults,
                );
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

fn title_case_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut at_word_start = true;
    for ch in segment.chars() {
        if ch == '-' || ch == '_' || ch.is_whitespace() {
            out.push(ch);
            at_word_start = true;
        } else if at_word_start {
            out.extend(ch.to_uppercase());
            at_word_start = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn fallback_app_name(id: &str) -> String {
    let trimmed = id.trim();
    let stem = trimmed
        .strip_suffix(".desktop")
        .or_else(|| {
            trimmed
                .len()
                .checked_sub(4)
                .filter(|&split| {
                    trimmed.is_char_boundary(split) && trimmed[split..].eq_ignore_ascii_case(".exe")
                })
                .map(|split| &trimmed[..split])
        })
        .filter(|prefix| !prefix.trim_matches('.').is_empty())
        .unwrap_or(trimmed);
    let Some(last) = stem.rsplit('.').find(|part| !part.trim().is_empty()) else {
        return id.to_owned();
    };
    title_case_segment(last.trim())
}

fn app_display_name<'a>(apps: &'a [AppInfo], id: &str) -> Cow<'a, str> {
    apps.iter()
        .find(|a| a.id == id)
        .map(|a| a.name.trim())
        .filter(|name| !name.is_empty() && *name != id)
        .map_or_else(|| Cow::Owned(fallback_app_name(id)), Cow::Borrowed)
}

fn rule_name<'a>(ctx: &egui::Context, apps: &'a [AppInfo], id: &str) -> Cow<'a, str> {
    #[cfg(not(target_os = "linux"))]
    let _ = ctx;
    #[cfg(target_os = "linux")]
    {
        let key = egui::Id::new(("desktop-name", id));
        let cached = ctx.data(|data| data.get_temp::<Option<String>>(key));
        let name = cached.unwrap_or_else(|| {
            let name = aero_daemon::desktop::desktop_app_name(id).filter(|name| name != id);
            ctx.data_mut(|data| data.insert_temp(key, name.clone()));
            name
        });
        if let Some(name) = name {
            return Cow::Owned(name);
        }
    }
    app_display_name(apps, id)
}

impl View<'_> {
    fn app_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.snapshot
            .apps
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(id)
    }

    fn app(
        &self,
        ui: &mut egui::Ui,
        id: &str,
        icons: &mut HashMap<String, Option<egui::TextureHandle>>,
    ) {
        Self::app_identity(ui, &self.snapshot.apps, id, icons);
    }

    fn app_identity(
        ui: &mut egui::Ui,
        apps: &[AppInfo],
        id: &str,
        icons: &mut HashMap<String, Option<egui::TextureHandle>>,
    ) {
        let name = rule_name(ui.ctx(), apps, id);
        let name = name.as_ref();
        let width = ui.available_width();
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(32.0), egui::Sense::hover());
            if let Some(texture) = cached_app_icon(icons, ui.ctx(), id) {
                let target = fit_icon_rect(rect, texture.size_vec2());
                egui::Image::from_texture(texture)
                    .fit_to_exact_size(target.size())
                    .corner_radius(6.0)
                    .paint_at(ui, target);
            } else {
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
            }
            let remaining = width - 32.0 - ui.spacing().item_spacing.x;
            ui.vertical(|ui| {
                ui.set_width(remaining);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(design::bold(name, 13.0)).truncate())
                    .on_hover_text(name);
                if name != id {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(id).size(11.5).color(design::muted(ui)),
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
            ui.label("Start floating");
            design::toggle(ui, &mut rule.floating);
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Open on");
            self.picker(ui, &mut rule.workspace);
        });
    }

    fn add(&mut self, ui: &mut egui::Ui, adding: &mut Option<Draft>) -> Option<Edit> {
        let draft = adding.as_mut()?;
        let previous_id = draft.id.clone();
        ui.horizontal(|ui| {
            ui.label("Application");
            let loading = self
                .refresh
                .as_deref()
                .is_some_and(running::Refresh::is_pending);
            let visible_rows = if loading {
                0
            } else {
                self.snapshot.apps.len().min(MAX_RUNNING_APP_ROWS)
            };
            let current_popup = running_apps_popup_id(ui, loading, visible_rows);
            let mut was_open = ui.memory(|m| m.is_popup_open(current_popup));
            if !was_open {
                let other_open = (0..=MAX_RUNNING_APP_ROWS)
                    .map(|rows| running_apps_popup_id(ui, false, rows))
                    .chain(std::iter::once(running_apps_popup_id(ui, true, 0)))
                    .any(|id| id != current_popup && ui.memory(|m| m.is_popup_open(id)));
                if other_open {
                    was_open = true;
                    ui.memory_mut(|m| m.open_popup(current_popup));
                }
            }
            egui::ComboBox::from_id_salt(("running-apps", loading, visible_rows))
                .selected_text("Choose a running app…")
                .width(240.0)
                .height(running_apps_menu_height(ui.ctx()))
                .truncate()
                .show_ui(ui, |ui| {
                    if let Some(refresh) = &mut self.refresh {
                        if !was_open {
                            refresh.request();
                            ui.ctx().request_repaint();
                        } else if refresh.loading(ui) {
                            return;
                        }
                    }
                    if self.snapshot.apps.is_empty() {
                        ui.weak("No running apps");
                    }
                    for app in &self.snapshot.apps {
                        let display = rule_name(ui.ctx(), std::slice::from_ref(app), &app.id);
                        if ui
                            .selectable_label(
                                draft.id == app.id,
                                format!("{display}  ·  {}", app.id),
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
        if draft.id != previous_id {
            self.window.take_if(|window| window.id == previous_id);
        }
        let duplicate = ids(self.doc).contains(&draft.id.as_str());
        let valid_id = !draft.id.trim().is_empty() && !draft.id.chars().any(char::is_control);
        if valid_id {
            let edit = self.window_rules(ui, &draft.id);
            if edit.is_some() || self.editing_window(&draft.id) {
                return edit;
            }
        }
        self.controls(ui, &mut draft.rule);
        let empty = draft.rule == Rule::default();
        if duplicate {
            ui.label("This app already has a rule. Edit it below.");
        } else if empty {
            ui.label("Turn on Start floating or choose a workspace.");
        }
        let valid = valid_id && !duplicate && !empty;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(valid, egui::Button::new("Add rule"))
                .clicked()
            {
                return adding.take().map(|draft| Edit::App(draft.id, draft.rule));
            }
            if ui.button("Cancel").clicked() {
                *adding = None;
            }
            None
        })
        .inner
    }

    fn row(
        &self,
        ui: &mut egui::Ui,
        id: Option<&str>,
        highlighted: bool,
        has_rule: bool,
        icons: &mut HashMap<String, Option<egui::TextureHandle>>,
    ) -> (Option<Rule>, egui::Response) {
        let height = if id.is_some() { 65.0 } else { 34.0 };
        let size = egui::vec2(ui.available_width(), height);
        let rect = egui::Rect::from_min_size(ui.next_widget_position(), size);
        if id.is_none() || highlighted || ui.rect_contains_pointer(rect) {
            let color = if id.is_none() {
                design::muted(ui).gamma_multiply(0.09)
            } else {
                design::tint(ui)
            };
            ui.painter().rect_filled(rect, 6, color);
        }
        if highlighted {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                6,
                egui::Stroke::new(1.5_f32, design::accent(ui)),
                egui::StrokeKind::Inside,
            );
        }
        let allocated = ui.allocate_ui_with_layout(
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
                    self.app(ui, id, icons);
                });
                ui.allocate_ui(egui::vec2(float_width, height), |ui| {
                    ui.set_width(float_width);
                    design::toggle(ui, &mut rule.floating)
                        .on_hover_text(format!("Start {id} floating"));
                });
                ui.spacing_mut().interact_size.y = 30.0;
                self.picker(ui, &mut rule.workspace);
                if has_rule {
                    if remove_button(ui, id) {
                        return Some(Rule::default());
                    }
                } else {
                    ui.allocate_exact_size(egui::vec2(24.0, 28.0), egui::Sense::hover());
                }
                (rule != original).then_some(rule)
            },
        );
        (allocated.inner, allocated.response)
    }

    fn page(
        &mut self,
        ui: &mut egui::Ui,
        adding: &mut Option<Draft>,
        highlighted: Option<&str>,
        scroll_to_highlighted: &mut bool,
        icons: &mut HashMap<String, Option<egui::TextureHandle>>,
    ) -> Option<Edit> {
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
                    *adding = Some(Draft::default());
                }
            });
        });
        if adding.is_some()
            && let Some(edit) = design::card(ui)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.push_id("new", |ui| self.add(ui, adding)).inner
                })
                .inner
        {
            *adding = None;
            return Some(edit);
        }
        ui.add_space(5.0);
        let existing = ids(self.doc);
        let apps = windows::app_ids(&existing, self.saved, highlighted);
        prune_icon_cache(icons, &apps);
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
                self.row(ui, None, false, false, icons);
                for &id in &apps {
                    let (line, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 1.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(line, 0, design::border(ui));
                    let is_highlighted = highlighted == Some(id);
                    let has_rule = existing.contains(&id);
                    let (edit, response) = ui
                        .push_id(("launch", id), |ui| {
                            self.row(ui, Some(id), is_highlighted, has_rule, icons)
                        })
                        .inner;
                    if self.callbacks.launch_ids.contains(id) {
                        egui::Frame::NONE.inner_margin(egui::Margin::symmetric(14, 6)).show(ui, |ui| {
                            ui.colored_label(design::muted(ui), "Editing this app replaces its simple window rules in TOML. Removing it clears those rules.");
                        });
                    }
                    if is_highlighted && *scroll_to_highlighted {
                        response.scroll_to_me(Some(egui::Align::Center));
                        *scroll_to_highlighted = false;
                    }
                    if let Some(rule) = edit {
                        return Some(Edit::App(id.to_owned(), rule));
                    }
                    if adding.as_ref().is_some_and(|draft| draft.id == id) {
                        continue;
                    }
                    if let Some(edit) = egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(18, 6))
                        .show(ui, |ui| self.window_rules(ui, id)).inner
                    {
                        return Some(edit);
                    }
                }
                None
            })
            .inner;
        ui.add_space(10.0);
        ui.colored_label(design::muted(ui), "“Current” uses the workspace you’re on at launch. Turn off Float and choose Current to clear only the app rule. Edits apply across operating systems.");
        edit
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
    #[cfg(test)]
    pub(super) fn enable_complex_editor(&mut self) {
        self.show_guide = Some(false);
    }

    pub(super) fn reset_apps(&mut self) {
        self.browser.close();
        self.deletion = None;
        self.refresh.invalidate();
        self.window = None;
    }

    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        snapshot: &mut Snapshot,
        live: bool,
        merge_defaults: bool,
    ) -> bool {
        if live && self.browser.manage && self.scroll_to_highlighted && !self.refresh.is_pending() {
            self.refresh.request();
        }
        self.refresh.poll(&mut snapshot.apps);
        if self.refresh.is_pending() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(30));
        }
        let mut view = View {
            doc,
            snapshot,
            merge_defaults,
            refresh: live.then_some(&mut self.refresh),
            callbacks: config::callbacks(doc),
            saved: &windows::groups(storage::all(doc, snapshot.profile)),
            window: &mut self.window,
        };
        view.discard_stale_window_draft();
        let (edit, add_window, open_config) = ui
            .push_id("rules", |ui| {
                ui.set_max_width(ui.available_width().min(720.0));
                if live && !self.browser.manage {
                    let add = self.browser.show(ui, &view);
                    if let Some(request) = view.saved_rules(ui, &mut self.icons) {
                        self.deletion = Some(request);
                    }
                    return (None, add, false);
                }
                if live && ui.button("←  Back to running windows").clicked() {
                    self.browser.manage = false;
                }
                let edit = view.page(
                    ui,
                    &mut self.adding,
                    self.highlighted.as_deref(),
                    &mut self.scroll_to_highlighted,
                    &mut self.icons,
                );
                (
                    edit,
                    false,
                    self.show_guide
                        .as_mut()
                        .is_some_and(|guide| view.custom_rules(ui, guide)),
                )
            })
            .inner;
        if add_window {
            self.browser.save(doc, snapshot.profile);
        } else if let Some(edit) = edit {
            self.invalid_table = match edit {
                Edit::App(id, rule)
                    if rule == Rule::default() && ids(doc).contains(&id.as_str()) =>
                {
                    self.deletion = Some(saved::Confirmation::new(saved::Target::App(id), doc));
                    false
                }
                Edit::Window(id, title, None) => {
                    self.deletion = Some(saved::Confirmation::new(
                        saved::Target::Exact(id, title),
                        doc,
                    ));
                    false
                }
                Edit::App(id, rule) => {
                    id.trim().is_empty()
                        || id.chars().any(char::is_control)
                        || write(doc, &id, &rule).is_none()
                }
                Edit::Window(id, title, rule) => {
                    storage::write(doc, &id, &title, rule.as_ref()).is_none()
                }
            };
        }
        if let Some(choice) = self
            .deletion
            .as_ref()
            .and_then(|request| request.show(ui.ctx(), &snapshot.apps, &mut self.icons))
            && let Some(request) = self.deletion.take()
            && choice
        {
            self.invalid_table = !request.apply(doc);
        }
        if self.invalid_table {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "Check the app ID, title and app-launch or window-launch table in your configuration.",
            );
        }
        open_config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_deduplicates_app_launch_and_unifiable_callbacks() -> Result<(), toml_edit::TomlError> {
        let doc: DocumentMut = r"config-version = 2
[app-launch.'com.spotify.client']
workspace = 'M'

[[on-window-detected]]
if.app-id = 'com.spotify.client'
run = 'move-node-to-workspace M'

[[on-window-detected]]
if.app-id = 'com.apple.finder'
run = 'layout floating'

[[on-window-detected]]
if.app-id = 'com.google.Chrome'
if.window-title-regex-substring = 'Meet'
run = 'layout floating'
"
        .parse()?;
        assert_eq!(ids(&doc).len(), 2);
        assert_eq!(count(&doc), 3, "Meet is a separate literal title rule");
        Ok(())
    }

    #[test]
    fn count_includes_distinct_titles_even_without_an_app_rule() -> Result<(), toml_edit::TomlError>
    {
        let doc: DocumentMut = r"[app-launch.steam]
floating = true
[window-launch.steam.Steam]
layout = 'default'
[window-launch.steam.'Friends List']
layout = 'floating'
[os.linux.window-launch.steam.Steam]
layout = 'tiling'
[window-launch.other.Steam]
layout = 'default'"
            .parse()?;
        assert_eq!(count(&doc), 4);
        Ok(())
    }

    pub(super) fn panel(mut rules: Rules, live: bool) -> impl FnMut(&mut DocumentMut, &str) {
        let mut snapshot = Snapshot {
            profile: aero_config::TargetProfile::LinuxKde,
            path: None,
            explicit: true,
            native_tabs: false,
            workspaces: vec!["M".into()],
            monitors: Vec::new(),
            apps: Vec::new(),
            focus_app: None,
            open_app_rules: false,
        };
        let ctx = egui::Context::default();
        design::install(&ctx);
        move |doc: &mut DocumentMut, text: &str| {
            let mut render = |events| {
                ctx.run(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let _ = rules.ui(ui, doc, &mut snapshot, live, false);
                        });
                    },
                )
            };
            let _ = render(vec![]);
            let output = render(vec![]);
            // Target the foreground dialog or exact-title picker over the app picker.
            let mut shapes = output.shapes.iter();
            let find = |c: &egui::epaint::ClippedShape| match &c.shape {
                egui::Shape::Text(t) if t.galley.text() == text => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                _ => None,
            };
            let pos = if text == "Cancel" {
                shapes.rev().find_map(find)
            } else {
                shapes.find_map(find)
            }
            .unwrap_or_else(|| panic!("missing {text}"));
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            };
            let _ = render(vec![
                egui::Event::PointerMoved(pos),
                button(true),
                button(false),
            ]);
        }
    }

    #[test]
    fn title_only_app_can_add_app_rule_without_overwriting_title()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = r"[window-launch.steam.Steam]
layout = 'tiling'"
            .parse()?;
        let mut click = panel(
            Rules {
                adding: Some(Draft {
                    id: "steam".into(),
                    rule: Rule {
                        floating: true,
                        workspace: None,
                    },
                }),
                ..Default::default()
            },
            false,
        );
        click(&mut doc, "Add rule");
        assert_eq!(doc["app-launch"]["steam"]["floating"].as_bool(), Some(true));
        assert_eq!(
            doc["window-launch"]["steam"]["Steam"]["layout"].as_str(),
            Some("tiling")
        );
        assert_eq!(count(&doc), 2);
        Ok(())
    }

    #[test]
    fn changing_the_document_discards_the_old_title_draft() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut =
            "[window-launch.steam.'Friends List']\nlayout = 'tiling'".parse()?;
        let mut click = panel(Rules::default(), false);
        click(&mut doc, "Friends List");
        click(&mut doc, "Floating");
        doc["window-launch"]["steam"]["Friends List"]["workspace"] = toml_edit::value("M");
        click(&mut doc, "+ Window rule");
        assert_eq!(
            doc["window-launch"]["steam"]["Friends List"]["workspace"].as_str(),
            Some("M")
        );
        Ok(())
    }

    #[test]
    fn saved_rules_confirm_before_deleting_and_reject_changed_configs()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc:DocumentMut = "[app-launch.closed]\nworkspace='M'\n[[on-window-detected]]\nif.window-title-regex-substring='other.*'\nrun='close'\n".parse()?;
        title_rule::write_title(
            &mut doc,
            aero_config::TargetProfile::LinuxKde,
            "steam",
            title_rule::Match::Contains,
            "Friends",
            &Rule {
                floating: true,
                workspace: None,
            },
        )?;
        let mut click = panel(Rules::default(), true);
        let before = doc.to_string();
        click(&mut doc, "Delete");
        click(&mut doc, "Cancel");
        assert_eq!(doc.to_string(), before);
        click(&mut doc, "Delete");
        doc["app-launch"]["closed"]["workspace"] = toml_edit::value("C");
        click(&mut doc, "Delete rule");
        assert_eq!(count(&doc), 2);
        click(&mut doc, "Delete");
        click(&mut doc, "Delete rule");
        assert_eq!(count(&doc), 1);
        assert_eq!(title_rule::saved_titles(&doc).len(), 1);
        click(&mut doc, "Delete");
        click(&mut doc, "Delete rule");
        assert_eq!(count(&doc), 0);
        assert!(doc.to_string().contains("other.*"));
        Ok(())
    }

    #[test]
    fn saved_title_only_app_can_be_edited_and_removed_offline()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc: DocumentMut = r"config-version = 2
[window-launch.steam.'Friends List']
layout = 'floating'
workspace = 'M'"
            .parse()?;
        let mut click = panel(Rules::default(), false);
        click(&mut doc, "Friends List");
        click(&mut doc, "Tiled");
        click(&mut doc, "Save window rule");
        assert_eq!(
            doc["window-launch"]["steam"]["Friends List"]["layout"].as_str(),
            Some("tiling")
        );
        assert_eq!(
            doc["window-launch"]["steam"]["Friends List"]["workspace"].as_str(),
            Some("M")
        );
        assert!(!doc.contains_key("app-launch"));
        click(&mut doc, "Friends List");
        click(&mut doc, "Default");
        click(&mut doc, "M");
        click(&mut doc, "Current workspace");
        click(&mut doc, "Remove window rule");
        assert_eq!(count(&doc), 1, "removal requires confirmation");
        click(&mut doc, "Cancel");
        assert_eq!(count(&doc), 1);
        click(&mut doc, "Save window rule");
        assert_eq!(
            doc["window-launch"]["steam"]["Friends List"]["layout"].as_str(),
            Some("default")
        );
        assert!(
            doc["window-launch"]["steam"]["Friends List"]
                .get("workspace")
                .is_none()
        );
        click(&mut doc, "Friends List");
        click(&mut doc, "Remove window rule");
        click(&mut doc, "Delete rule");
        assert_eq!(count(&doc), 0);
        Ok(())
    }

    #[test]
    fn decode_app_icon_image_validates_dimensions_and_byte_lengths() {
        assert!(
            decode_app_icon_image(AppIcon::PremultipliedRgba {
                width: 2,
                height: 2,
                pixels: vec![0; 16],
            })
            .is_some()
        );
        assert!(
            decode_app_icon_image(AppIcon::PremultipliedRgba {
                width: 2,
                height: 2,
                pixels: vec![0; 12],
            })
            .is_none()
        );
        assert!(
            decode_app_icon_image(AppIcon::PremultipliedRgba {
                width: 0,
                height: 2,
                pixels: Vec::new(),
            })
            .is_none()
        );
        assert!(
            decode_app_icon_image(AppIcon::PremultipliedRgba {
                width: MAX_APP_ICON_PNG_SIDE + 1,
                height: 1,
                pixels: vec![0; usize::try_from(MAX_APP_ICON_PNG_SIDE + 1).unwrap_or(0) * 4],
            })
            .is_none()
        );
        assert!(decode_app_icon_image(AppIcon::Png(b"not a png".to_vec())).is_none());
        let decoded = decode_app_icon_image(AppIcon::Png(super::super::APP_ICON_PNG.to_vec()))
            .unwrap_or_else(|| panic!("expected real embedded PNG to decode"));
        assert_eq!(decoded.size, [256, 256]);
    }

    #[test]
    fn icon_cache_prunes_stale_entries_and_caps_at_max_without_thrashing() {
        let ctx = egui::Context::default();
        let mut cache = HashMap::new();
        for i in 0..MAX_CACHED_ICONS {
            cache.insert(format!("stale.{i}"), None);
        }
        let active = ["com.example.kept"];
        prune_icon_cache(&mut cache, &active);
        let _ = cached_app_icon(&mut cache, &ctx, "com.example.kept");
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key("com.example.kept"));

        // When all 128 cached entries are active, a 129th lookup returns None without clearing.
        cache.clear();
        let owned: Vec<String> = (0..MAX_CACHED_ICONS)
            .map(|i| format!("active.{i}"))
            .collect();
        for id in &owned {
            cache.insert(id.clone(), None);
        }
        let mut active_refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        active_refs.push("overflow.app");
        prune_icon_cache(&mut cache, &active_refs);
        assert!(cached_app_icon(&mut cache, &ctx, "overflow.app").is_none());
        assert_eq!(cache.len(), MAX_CACHED_ICONS);
        assert!(!cache.contains_key("overflow.app"));
    }

    #[test]
    fn placeholder_name_does_not_hide_app_id() {
        let id = "com.discordapp.Discord";
        let apps = [AppInfo {
            id: id.into(),
            name: id.into(),
        }];
        assert_eq!(app_display_name(&apps, id), "Discord");
    }

    #[test]
    fn new_draft_and_tray_selection_start_tiled() {
        assert!(!Draft::default().rule.floating);
        assert!(
            !effective(
                &DocumentMut::new(),
                aero_config::TargetProfile::LinuxX11,
                "new.app"
            )
            .floating
        );
    }

    #[test]
    fn app_display_name_uses_known_name_or_title_cased_final_id_segment() {
        let apps = vec![
            AppInfo {
                id: "com.spotify.client".to_owned(),
                name: "Spotify".to_owned(),
            },
            AppInfo {
                id: "com.example.blank".to_owned(),
                name: "   ".to_owned(),
            },
        ];

        assert_eq!(app_display_name(&apps, "com.spotify.client"), "Spotify");
        assert_eq!(app_display_name(&apps, "com.example.blank"), "Blank");
        assert_eq!(
            app_display_name(&apps, "com.google.antigravity"),
            "Antigravity"
        );
        assert_eq!(app_display_name(&apps, "com.microsoft.VSCode"), "VSCode");
        assert_eq!(app_display_name(&apps, "com.example.my-app"), "My-App");
        assert_eq!(app_display_name(&apps, "com.example.my_app"), "My_App");
        assert_eq!(
            app_display_name(&apps, "org.gnome.Nautilus.desktop"),
            "Nautilus"
        );
        assert_eq!(
            app_display_name(&apps, "com.bitwarden.desktop"),
            "Bitwarden"
        );
        assert_eq!(app_display_name(&apps, "notepad.exe"), "Notepad");
        assert_eq!(app_display_name(&apps, "Code.EXE"), "Code");
        assert_eq!(
            app_display_name(&apps, "com.google.antigravity."),
            "Antigravity"
        );
        assert_eq!(app_display_name(&apps, "antigravity"), "Antigravity");
        assert_eq!(app_display_name(&apps, "..."), "...");
        assert_eq!(app_display_name(&apps, ""), "");
    }

    #[test]
    fn running_apps_dropdown_grows_up_to_four_rows_even_after_smaller_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc: DocumentMut = "config-version = 2\n".parse()?;
        let make_apps = |count: usize| -> Vec<AppInfo> {
            (1..=count)
                .map(|i| AppInfo {
                    id: format!("com.example.app{i}"),
                    name: format!("App {i}"),
                })
                .collect()
        };
        let mut snapshot = Snapshot {
            profile: aero_config::TargetProfile::MacOs,
            path: Some(std::path::PathBuf::from("/tmp/test-aerogrid.toml")),
            explicit: true,
            native_tabs: false,
            workspaces: vec!["1".into()],
            monitors: Vec::new(),
            apps: make_apps(2),
            focus_app: None,
            open_app_rules: false,
        };
        let mut rules = Rules {
            adding: Some(Draft {
                id: String::new(),
                rule: Rule {
                    floating: true,
                    workspace: None,
                },
            }),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        design::install(&ctx);
        let mut render = |rules: &mut Rules, snapshot: &mut Snapshot, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(720.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = rules.ui(ui, &mut doc, snapshot, false, false);
                });
            })
        };
        let visible_rows = |out: &egui::FullOutput| -> usize {
            out.shapes
                .iter()
                .filter(|clipped| match &clipped.shape {
                    egui::Shape::Text(t) if t.galley.text().contains("com.example.app") => {
                        let rect = egui::Rect::from_min_size(t.pos, t.galley.rect.size());
                        rect.min.y >= clipped.clip_rect.min.y - 0.5
                            && rect.max.y <= clipped.clip_rect.max.y + 0.5
                    }
                    _ => false,
                })
                .count()
        };

        let initial = render(&mut rules, &mut snapshot, vec![]);
        let pos = initial
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                egui::Shape::Text(t) if t.galley.text() == "Choose a running app…" => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                _ => None,
            })
            .ok_or("missing running-apps combo button")?;
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        let _ = render(
            &mut rules,
            &mut snapshot,
            vec![egui::Event::PointerMoved(pos), click(true), click(false)],
        );
        let two_apps_out = render(&mut rules, &mut snapshot, vec![]);
        assert_eq!(visible_rows(&two_apps_out), 2);

        snapshot.apps = make_apps(6);
        let _ = render(&mut rules, &mut snapshot, vec![]);
        let six_apps_out = render(&mut rules, &mut snapshot, vec![]);
        assert_eq!(visible_rows(&six_apps_out), 4);
        Ok(())
    }
}
