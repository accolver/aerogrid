//! Shortcut list, mode selection and workspace annotations.
mod editor;
mod mapping;
mod model;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::BTreeMap;

use aero_config::TargetProfile;
use eframe::egui;
use toml_edit::DocumentMut;

use editor::Editor;
use model::{Binding, Model};

#[derive(Default)]
pub(super) struct Shortcuts {
    mode: String,
    query: String,
    group: &'static str,
    mapping: Option<mapping::Mapping>,
    editor: Option<Editor>,
    snapshot: Option<(String, String, TargetProfile, Model)>,
}

fn title(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |c| {
        format!("{}{}", c.to_uppercase(), chars.as_str())
    })
}

// The parent passes the running backend even when editing another OS.
fn scope_profile(scope: &[&str], host: TargetProfile) -> TargetProfile {
    match scope {
        ["os", "macos"] => TargetProfile::MacOs,
        ["os", "windows"] => TargetProfile::Windows,
        ["os", "linux", "kde"] => TargetProfile::LinuxKde,
        ["os", "linux", "gnome" | "wayland"] => TargetProfile::LinuxGnome,
        ["os", "linux", ..] => TargetProfile::LinuxX11,
        _ => host,
    }
}

pub(super) fn workspace_shortcut(doc: &DocumentMut, scope: &[&str], workspace: &str) -> String {
    // The workspace page asks once per row. Reuse the same synthesis for all rows.
    type Index = (String, String, BTreeMap<String, String>);
    thread_local! {
        static INDEX: RefCell<Option<Index>> = const { RefCell::new(None) };
    }
    let source = doc.to_string();
    let layer = scope.join(".");
    INDEX.with_borrow_mut(|cache| {
        if let Some((previous, path, map)) = cache
            && previous == &source
            && path == &layer
        {
            return map.get(workspace).cloned().unwrap_or_default();
        }
        let profile = scope_profile(scope, TargetProfile::MacOs);
        let model = Model::load(doc, scope, profile);
        let mut map = BTreeMap::new();
        for row in model.rows("main") {
            if let Some(id) = row.action().strip_prefix("workspace ") {
                map.entry(id.trim().to_owned())
                    .or_insert_with(|| row.key.split('-').map(title).collect::<Vec<_>>().join("+"));
            }
        }
        let result = map.get(workspace).cloned().unwrap_or_default();
        *cache = Some((source, layer, map));
        result
    })
}

impl Shortcuts {
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        profile: TargetProfile,
    ) {
        let profile = scope_profile(scope, profile);
        let source = doc.to_string();
        let layer = scope.join(".");
        if self
            .snapshot
            .as_ref()
            .is_none_or(|(s, l, p, _)| s != &source || l != &layer || *p != profile)
        {
            self.editor = None;
            self.mapping = self.mapping.take().map(|_| mapping::Mapping::default());
            self.snapshot = Some((source, layer, profile, Model::load(doc, scope, profile)));
        }
        let Some((_, _, _, model)) = &self.snapshot else {
            return;
        };
        if let Some(mapping) = &mut self.mapping {
            if mapping.ui(ui, doc, scope, model, &self.mode) {
                self.mapping = None;
            }
            return;
        }
        if !matches!(self.mode.as_str(), "main" | "service")
            && !model.modes.contains_key(&self.mode)
        {
            "main".clone_into(&mut self.mode);
        }
        let prior_mode = self.mode.clone();
        let (add, mapping) = toolbar(ui, &mut self.mode, model);
        if add {
            self.editor = Some(Editor::new(None));
        }
        if mapping {
            self.mapping = Some(mapping::Mapping::default());
        }
        if self.mode != prior_mode {
            self.group = "";
            self.query.clear();
        }
        if self.mode != "main" {
            let enter = format!("mode {}", self.mode);
            let hint = model
                .rows("main")
                .iter()
                .find(|r| r.action() == enter)
                .map_or_else(
                    || format!("No shortcut assigned to enter {} mode.", title(&self.mode)),
                    |r| format!("Enter from Main with {}", caps(&r.key, profile).join(" + ")),
                );
            ui.weak(hint);
        }
        let groups = groups(model, &self.mode);
        ui.add_space(8.0);
        filters(ui, &mut self.query, &mut self.group, &groups);
        if let Some(row) = list(ui, profile, groups, self.group, &normalize(&self.query)) {
            self.editor = Some(Editor::new(Some(row)));
        }
        if let Some(editor) = &mut self.editor
            && editor.show(ui.ctx(), doc, scope, &self.mode, profile, model)
        {
            if editor.added {
                self.query.clone_from(&editor.key);
                self.group = "";
                ui.scroll_to_rect(ui.min_rect(), Some(egui::Align::TOP));
            }
            self.editor = None;
        }
    }
}

fn toolbar(ui: &mut egui::Ui, mode: &mut String, model: &Model) -> (bool, bool) {
    let mut add = false;
    let mut mapping = false;
    ui.horizontal(|ui| {
        let custom = model
            .modes
            .keys()
            .any(|m| !matches!(m.as_str(), "main" | "service"));
        if custom || ui.available_width() < 410.0 {
            egui::ComboBox::from_id_salt("shortcut-mode")
                .selected_text(title(mode))
                .width(138.0)
                .show_ui(ui, |ui| {
                    for name in ["main", "service"].into_iter().chain(
                        model
                            .modes
                            .keys()
                            .map(String::as_str)
                            .filter(|m| !matches!(*m, "main" | "service")),
                    ) {
                        ui.selectable_value(mode, name.to_owned(), title(name));
                    }
                });
        } else {
            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color)
                .corner_radius(8)
                .inner_margin(3)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for name in ["main", "service"] {
                        let selected = mode == name;
                        let button = egui::Button::new(title(name))
                            .frame(selected)
                            .min_size(egui::vec2(66.0, 28.0));
                        if ui.add(button).clicked() {
                            name.clone_into(mode);
                        }
                    }
                });
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let label = if ui.available_width() > 245.0 {
                "+  Add shortcut"
            } else {
                "+ Add"
            };
            add = ui.add(primary(ui, label)).clicked();
            mapping = ui
                .add(egui::Button::new("Key mapping").frame(false))
                .clicked();
        });
    });
    (add, mapping)
}

fn list<'a>(
    ui: &mut egui::Ui,
    profile: TargetProfile,
    groups: Groups<'a>,
    selected: &str,
    query: &str,
) -> Option<&'a Binding> {
    let mut clicked = None;
    let mut matches = false;
    for (group, rows) in groups {
        if !selected.is_empty() && selected != group {
            continue;
        }
        let mut visible = rows
            .into_iter()
            .filter(|(row, name)| {
                query.is_empty()
                    || normalize(&format!(
                        "{} {name} {group} {} {}",
                        row.key,
                        row.value,
                        caps(&row.key, profile).join("-")
                    ))
                    .contains(query)
            })
            .peekable();
        if visible.peek().is_none() {
            continue;
        }
        matches = true;
        ui.add_space(14.0);
        ui.strong(group);
        ui.add_space(3.0);
        panel(ui).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (index, (row, name)) in visible.enumerate() {
                if shortcut_row(ui, row, &name, profile, index != 0) {
                    clicked = Some(row);
                }
            }
        });
    }
    if !matches {
        ui.add_space(20.0);
        ui.weak("No matching shortcuts. Try a command or a key, like Alt+H.");
    }
    clicked
}

fn primary(ui: &egui::Ui, label: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(label.to_owned())
            .strong()
            .color(ui.visuals().selection.stroke.color),
    )
    .fill(ui.visuals().selection.bg_fill)
    .min_size(egui::vec2(62.0, 33.0))
}

fn panel(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(10)
}

fn caps(key: &str, profile: TargetProfile) -> Vec<String> {
    key.split('-')
        .map(|k| match k {
            "alt" if profile == TargetProfile::MacOs => "Option".into(),
            "cmd" | "super" | "win" | "meta" => match profile {
                TargetProfile::MacOs => "Command",
                TargetProfile::Windows => "Win",
                _ => "Super",
            }
            .into(),
            "semicolon" => ";".into(),
            "slash" => "/".into(),
            "comma" => ",".into(),
            "equal" => "=".into(),
            "minus" => "−".into(),
            _ => title(k),
        })
        .collect()
}

fn normalize(text: &str) -> String {
    text.to_lowercase()
        .replace("option", "alt")
        .split('+')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("-")
}

type Groups<'a> = Vec<(&'static str, Vec<(&'a Binding, String)>)>;

fn filters(ui: &mut egui::Ui, query: &mut String, group: &mut &'static str, groups: &Groups<'_>) {
    if !groups.iter().any(|(g, _)| g == group) {
        *group = "";
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 34.0;
        ui.add_sized(
            [ui.available_width() - 170.0, 34.0],
            egui::TextEdit::singleline(query)
                .hint_text("Search actions or keys")
                .vertical_align(egui::Align::Center),
        );
        egui::ComboBox::from_id_salt("shortcut-group")
            .width(160.0)
            .selected_text(if group.is_empty() {
                "All groups"
            } else {
                *group
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(group, "", "All groups");
                for &(name, _) in groups {
                    ui.selectable_value(group, name, name);
                }
            });
    });
}

fn groups<'a>(model: &'a Model, mode: &str) -> Groups<'a> {
    let mut groups = BTreeMap::new();
    for row in model.rows(mode) {
        let (index, name) = describe(row.action(), model);
        groups
            .entry(index)
            .or_insert_with(Vec::new)
            .push((row, name));
    }
    groups
        .into_iter()
        .map(|(i, rows)| (GROUPS[i], rows))
        .collect()
}

const GROUPS: [&str; 10] = [
    "Focus windows",
    "Move windows",
    "Layout & sizing",
    "Workspace controls",
    "Switch workspace",
    "Move to workspace",
    "AeroGrid",
    "Window controls",
    "Join windows",
    "Custom actions",
];

fn describe(action: &str, model: &Model) -> (usize, String) {
    let (verb, arg) = action.split_once(' ').unwrap_or((action, ""));
    match action {
        "layout tiles horizontal vertical" => (2, "Toggle tile orientation".into()),
        "layout accordion horizontal vertical" => (2, "Toggle accordion orientation".into()),
        "resize smart -100" => (2, "Shrink window by 100".into()),
        "resize smart +100" => (2, "Grow window by 100".into()),
        "gaps all -5" => (2, "Decrease all gaps by 5".into()),
        "gaps all +5" => (2, "Increase all gaps by 5".into()),
        "gaps inner -5" => (2, "Decrease inner gaps by 5".into()),
        "gaps inner +5" => (2, "Increase inner gaps by 5".into()),
        "workspace-back-and-forth" => (3, "Return to previous workspace".into()),
        "move-workspace-to-monitor --wrap-around next" => {
            (3, "Move workspace to next display".into())
        }
        "enable toggle" => (6, "Enable or disable AeroGrid".into()),
        "reload-config" => (7, "Reload configuration".into()),
        "flatten-workspace-tree" => (7, "Flatten workspace layout".into()),
        "layout floating tiling" => (7, "Toggle floating and tiling".into()),
        "close-all-windows-but-current" => (7, "Close other windows".into()),
        "" => (9, "Swallow shortcut".into()),
        _ => match verb {
            "focus" => (0, format!("Focus {arg}")),
            "move" => (1, format!("Move {arg}")),
            "resize" | "gaps" | "layout" => (2, title(action)),
            "workspace" => (4, format!("Switch to {}", model.workspace(arg))),
            "move-node-to-workspace" => (5, format!("Move window to {}", model.workspace(arg))),
            "mode" => (6, format!("Enter {} mode", title(arg))),
            "join-with" => (8, format!("Join with window {arg}")),
            _ => (9, action.into()),
        },
    }
}

fn paint_caps(
    ui: &egui::Ui,
    area: egui::Rect,
    key: &str,
    profile: TargetProfile,
    centered: bool,
) -> f32 {
    let p = ui.painter().with_clip_rect(area);
    let edge = ui.visuals().widgets.noninteractive.bg_stroke;
    let text = ui.visuals().text_color();
    let size = if centered { 14.0 } else { 12.5 };
    let height = if centered { 32.0 } else { 26.0 };
    let keys: Vec<_> = caps(key, profile)
        .into_iter()
        .map(|cap| {
            let galley = p.layout_no_wrap(cap, egui::FontId::proportional(size), text);
            let width = (galley.size().x + 16.0).max(height + 1.0);
            (galley, width)
        })
        .collect();
    let mut right = area.right();
    if centered {
        let total = keys.iter().map(|(_, w)| w + 6.0).sum::<f32>() - 6.0;
        right = area.center().x + total / 2.0;
    }
    for (galley, w) in keys.into_iter().rev() {
        let rect = egui::Rect::from_center_size(
            egui::pos2(right - w / 2.0, area.center().y),
            egui::vec2(w, height),
        );
        p.rect_filled(rect.translate(egui::vec2(0.0, 1.5)), 5, edge.color);
        p.rect(
            rect,
            5,
            ui.visuals().panel_fill,
            edge,
            egui::StrokeKind::Inside,
        );
        p.galley(rect.center() - galley.size() / 2.0, galley, text);
        right -= w + 6.0;
    }
    right
}

fn shortcut_row(
    ui: &mut egui::Ui,
    row: &Binding,
    name: &str,
    profile: TargetProfile,
    divider: bool,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 51.0), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Edit {name}: {}", row.key),
        )
    });
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let visuals = ui.visuals();
        let edge = visuals.widgets.noninteractive.bg_stroke;
        if divider {
            p.hline(rect.x_range(), rect.top(), edge);
        }
        if response.hovered() || response.has_focus() {
            p.rect_filled(rect.shrink(2.0), 8, visuals.widgets.hovered.weak_bg_fill);
        }
        let y = rect.center().y;
        let pen = rect.right_center() - egui::vec2(22.0, 0.0);
        let ink = visuals.weak_text_color();
        p.line_segment(
            [pen + egui::vec2(-4.0, 4.0), pen + egui::vec2(4.0, -4.0)],
            egui::Stroke::new(2.5_f32, ink),
        );
        p.circle_filled(pen + egui::vec2(-6.0, 6.0), 0.9, ink);
        let arrow = match row.action().split_whitespace().last() {
            Some("left") => "←",
            Some("right") => "→",
            Some("up") => "↑",
            Some("down") => "↓",
            _ if row.inherited => "↳",
            _ => "·",
        };
        p.text(
            egui::pos2(rect.left() + 24.0, y),
            egui::Align2::CENTER_CENTER,
            arrow,
            egui::FontId::proportional(18.0),
            ink,
        );
        let left = rect.left() + 46.0;
        let text = visuals.text_color();
        let area = egui::Rect::from_min_max(
            egui::pos2(left + 80.0, rect.top()),
            rect.max - egui::vec2(49.0, 0.0),
        );
        let right = paint_caps(ui, area, &row.key, profile, false);
        let label = egui::Rect::from_min_max(
            egui::pos2(left, rect.top()),
            egui::pos2((right - 5.0).max(left + 70.0), rect.bottom()),
        );
        p.with_clip_rect(label).text(
            label.left_center(),
            egui::Align2::LEFT_CENTER,
            name,
            egui::TextStyle::Body.resolve(ui.style()),
            text,
        );
    }
    let origin = if row.inherited { "Inherited · " } else { "" };
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{origin}{} = {}", row.key, row.value))
        .clicked()
}
