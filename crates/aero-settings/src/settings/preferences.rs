mod catalog;
mod collections;
pub(super) use collections::escape_regex_literal;
mod illustrations;

use super::design;

use aero_cli_args::LogicalWorkspaceName;
use aero_config::{
    ConfigVersion, ParseConfigResult, ParseOptions, TargetProfile, parse_config_str,
};
use aero_daemon::desktop::MonitorSnap;
use catalog::{FIELDS, Field};
use eframe::egui;
use std::collections::BTreeSet;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

const INNER_GAP_KEYS: &[&str] = &["gaps.inner.horizontal", "gaps.inner.vertical"];
const OUTER_GAP_KEYS: &[&str] = &[
    "gaps.outer.left",
    "gaps.outer.right",
    "gaps.outer.top",
    "gaps.outer.bottom",
];

fn apply_unified_gap(doc: &mut DocumentMut, keys: &[&str], value: i64) {
    for &key in keys {
        let segments = path(&[], key);
        put(doc, &segments, value.into());
    }
}

fn reset_unified_gap(doc: &mut DocumentMut, keys: &[&str]) {
    for &key in keys {
        let segments = path(&[], key);
        remove(doc.as_item_mut(), &segments);
    }
}

#[derive(Debug, Default)]
pub(super) struct Preferences {
    pub(super) requested_page: Option<&'static str>,
    pub(super) upgrade_requested: bool,
    filter: String,
    new_label: (String, String),
    new_variable: (String, String),
    new_assignment: (String, String),
    new_workspace: String,
    adding_label: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    Toggle(bool),
    Number(i64),
    Choice(&'static [&'static str]),
    Layout,
    Labels,
    Persistent,
    List,
    Map,
    Link(&'static str),
}

// Only schema keys are split on dots. User keys (workspace IDs, variables) are literal.
fn path<'a>(scope: &[&'a str], key: &'a str) -> Vec<&'a str> {
    scope.iter().copied().chain(key.split('.')).collect()
}

fn get<'a>(doc: &'a DocumentMut, keys: &[&str]) -> Option<&'a Item> {
    keys.iter()
        .try_fold(doc.as_item(), |item, key| item.get(*key))
}

fn layers<'a>(scope: &'a [&'a str]) -> Vec<&'a [&'a str]> {
    let mut result = vec![&[][..]];
    if scope.len() >= 2 {
        result.push(&scope[..2]);
    }
    if matches!(scope, ["os", "linux", "gnome" | "kde"]) {
        result.push(&["os", "linux", "wayland"]);
    }
    if scope.len() > 2 {
        result.push(scope);
    }
    result
}

fn effective<'a>(doc: &'a DocumentMut, scope: &[&str], key: &str) -> Option<&'a Item> {
    layers(scope)
        .into_iter()
        .rev()
        .find_map(|layer| get(doc, &path(layer, key)))
}

fn put(doc: &mut DocumentMut, keys: &[&str], mut value: Value) {
    let Some((&key, parents)) = keys.split_last() else {
        return;
    };
    let mut node = doc.as_item_mut();
    for &name in parents {
        let inline = node.is_inline_table();
        let dotted = node.as_table().is_some_and(Table::is_dotted);
        let Some(table) = node.as_table_like_mut() else {
            return;
        };
        if !table.contains_key(name) {
            let child = if inline {
                Item::Value(InlineTable::new().into())
            } else {
                let mut child = Table::new();
                child.set_implicit(name != "workspace-to-monitor-force-assignment");
                child.set_dotted(dotted);
                Item::Table(child)
            };
            table.insert(name, child);
        }
        let Some(child) = table.get_mut(name) else {
            return;
        };
        node = child;
    }
    let Some(table) = node.as_table_like_mut() else {
        return;
    };
    if let Some(item) = table.get_mut(key) {
        if let Some(old) = item.as_value_mut() {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
    } else {
        table.insert(key, Item::Value(value));
    }
}

fn remove(node: &mut Item, keys: &[&str]) {
    let Some((&name, rest)) = keys.split_first() else {
        return;
    };
    let Some(table) = node.as_table_like_mut() else {
        return;
    };
    if let Some(child) = table.get_mut(name) {
        if !rest.is_empty() {
            remove(child, rest);
            if !child
                .as_table_like()
                .is_some_and(toml_edit::TableLike::is_empty)
            {
                return;
            }
        }
        table.remove(name);
    }
}

fn table_exists(doc: &DocumentMut, keys: &[&str]) -> bool {
    get(doc, keys).and_then(Item::as_table_like).is_some()
}

fn ws_set(workspaces: &[LogicalWorkspaceName]) -> BTreeSet<LogicalWorkspaceName> {
    workspaces.iter().cloned().collect()
}

fn ws_array(workspaces: &BTreeSet<LogicalWorkspaceName>) -> Value {
    let mut array = Array::new();
    for ws in workspaces {
        array.push(ws.as_str());
    }
    Value::Array(array)
}

fn derived_set_with_stripped(
    doc: &DocumentMut,
    strip: &[&[&str]],
    profile: TargetProfile,
    opts: &ParseOptions,
) -> BTreeSet<LogicalWorkspaceName> {
    let mut stripped = doc.clone();
    for keys in strip {
        remove(stripped.as_item_mut(), keys);
    }
    let parsed = parse_config_str(&stripped.to_string(), opts);
    ws_set(&parsed.profiles[&profile].persistent_workspaces)
}

/// Quietly upgrades a valid `config-version = 1` document to `config-version = 2`
/// while preserving each profile's v1-derived `persistent-workspaces` without
/// fabricating nonexistent `[os.*]` overlay tables.
pub(super) fn migrate_v1_to_v2(
    doc: &mut DocumentMut,
    parsed: &ParseConfigResult,
    opts: &ParseOptions,
) -> bool {
    if parsed.active_config().version != ConfigVersion::V1 {
        return false;
    }

    // Compute the un-overlaid root workspace set deterministically, independent of
    // which OS is running Settings.
    let root_ws = derived_set_with_stripped(doc, &[&["os"]], opts.active_profile, opts);
    let linux_exists = table_exists(doc, &["os", "linux"]);
    let linux_ws = if linux_exists {
        derived_set_with_stripped(
            doc,
            &[
                &["os", "linux", "x11"],
                &["os", "linux", "wayland"],
                &["os", "linux", "gnome"],
                &["os", "linux", "kde"],
            ],
            TargetProfile::LinuxX11,
            opts,
        )
    } else {
        root_ws.clone()
    };
    let wayland_exists = table_exists(doc, &["os", "linux", "wayland"]);
    let wayland_ws = if wayland_exists {
        derived_set_with_stripped(
            doc,
            &[&["os", "linux", "gnome"], &["os", "linux", "kde"]],
            TargetProfile::LinuxGnome,
            opts,
        )
    } else {
        linux_ws.clone()
    };

    put(doc, &["config-version"], Value::from(2));
    if !root_ws.is_empty() {
        put(doc, &["persistent-workspaces"], ws_array(&root_ws));
    }

    if table_exists(doc, &["os", "macos"]) {
        let mac_ws = ws_set(&parsed.profiles[&TargetProfile::MacOs].persistent_workspaces);
        if mac_ws != root_ws {
            put(
                doc,
                &["os", "macos", "persistent-workspaces"],
                ws_array(&mac_ws),
            );
        }
    }
    if table_exists(doc, &["os", "windows"]) {
        let win_ws = ws_set(&parsed.profiles[&TargetProfile::Windows].persistent_workspaces);
        if win_ws != root_ws {
            put(
                doc,
                &["os", "windows", "persistent-workspaces"],
                ws_array(&win_ws),
            );
        }
    }
    if linux_exists && linux_ws != root_ws {
        put(
            doc,
            &["os", "linux", "persistent-workspaces"],
            ws_array(&linux_ws),
        );
    }
    if table_exists(doc, &["os", "linux", "x11"]) {
        let x11_ws = ws_set(&parsed.profiles[&TargetProfile::LinuxX11].persistent_workspaces);
        if x11_ws != linux_ws {
            put(
                doc,
                &["os", "linux", "x11", "persistent-workspaces"],
                ws_array(&x11_ws),
            );
        }
    }
    if wayland_exists && wayland_ws != linux_ws {
        put(
            doc,
            &["os", "linux", "wayland", "persistent-workspaces"],
            ws_array(&wayland_ws),
        );
    }
    if table_exists(doc, &["os", "linux", "gnome"]) {
        let gnome_ws = ws_set(&parsed.profiles[&TargetProfile::LinuxGnome].persistent_workspaces);
        if gnome_ws != wayland_ws {
            put(
                doc,
                &["os", "linux", "gnome", "persistent-workspaces"],
                ws_array(&gnome_ws),
            );
        }
    }
    if table_exists(doc, &["os", "linux", "kde"]) {
        let kde_ws = ws_set(&parsed.profiles[&TargetProfile::LinuxKde].persistent_workspaces);
        if kde_ws != wayland_ws {
            put(
                doc,
                &["os", "linux", "kde", "persistent-workspaces"],
                ws_array(&kde_ws),
            );
        }
    }
    true
}

fn restricted(field: &Field, scope: &[&str]) -> Option<&'static str> {
    match field.key {
        "modal-overlay" if scope != ["os", "linux", "kde"] => Some("KDE Plasma"),
        "key-mapping.use-physical-preset" if !scope.starts_with(&["os", "linux"]) => Some("Linux"),
        _ if field.group == "Windows" && scope != ["os", "windows"] => Some("Windows"),
        _ if field.group == "macOS" && !scope.is_empty() && scope != ["os", "macos"] => {
            Some("macOS")
        }
        _ => None,
    }
}

fn matches_search(field: &Field, query: &str) -> bool {
    let text = format!(
        "{} {} {} {} {}",
        field.page, field.group, field.key, field.title, field.help
    )
    .to_lowercase()
    .replace(['-', '.', '_'], " ");
    query.split_whitespace().all(|word| text.contains(word))
}

fn help(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(13.).color(design::muted(ui)));
}

fn description(ui: &mut egui::Ui, title: &str, detail: &str) {
    ui.label(design::bold(title, 13.));
    help(ui, detail);
}

fn divider(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.), egui::Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, (1_f32, design::border(ui)));
}

fn row(
    ui: &mut egui::Ui,
    title: &str,
    detail: &str,
    control_width: f32,
    control: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        let label_width = ui.available_width() - control_width - ui.spacing().item_spacing.x;
        ui.vertical(|ui| {
            ui.set_width(label_width);
            description(ui, title, detail);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

fn form(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    design::card(ui)
        .inner_margin(egui::Margin::symmetric(15, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            contents(ui);
        });
}

impl Preferences {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        workspaces: &[String],
        page: &str,
        search: &str,
        profile: TargetProfile,
        monitors: &[MonitorSnap],
        merge_defaults: bool,
    ) {
        let all = page == "Search";
        let query = search.to_lowercase().replace(['-', '.', '_'], " ");
        let mut shown = false;
        ui.spacing_mut().item_spacing = egui::vec2(8., 4.);
        ui.spacing_mut().interact_size.y = 32.;
        ui.spacing_mut().button_padding = egui::vec2(10., 5.);
        let border = design::border(ui);
        let surface = design::surface(ui);
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.weak_bg_fill = surface;
        widgets.inactive.bg_fill = surface;
        widgets.inactive.bg_stroke = egui::Stroke::new(1_f32, border);
        widgets.inactive.corner_radius = 6.into();
        widgets.hovered.corner_radius = 6.into();
        widgets.active.corner_radius = 6.into();
        for group in FIELDS.chunk_by(|a, b| a.group == b.group && a.page == b.page) {
            let fields: Vec<_> = group
                .iter()
                .filter(|f| {
                    (all || page == f.page)
                        && f.page != "Platform"
                        && restricted(f, &[]).is_none()
                        && matches_search(f, &query)
                })
                .collect();
            let Some(first) = fields.first() else {
                continue;
            };
            if shown {
                ui.add_space(20.);
            }
            shown = true;
            if !all && matches!(first.kind, Kind::Labels) {
                self.labels(ui, doc, &[], workspaces, monitors, merge_defaults);
                continue;
            }
            let heading = if all && first.page != page {
                format!("{}  /  {}", first.page, first.group)
            } else {
                first.group.to_owned()
            };
            ui.label(design::bold(heading, 14.));
            ui.add_space(5.);
            let compact = !all && query.trim().is_empty();
            let mut rows = fields.as_slice();
            if compact && matches!(first.kind, Kind::Layout) {
                help(ui, first.help);
                ui.add_space(8.);
                self.field(ui, doc, first, profile, monitors);
                ui.add_space(6.);
                rows = &rows[1..];
            }
            form(ui, |ui| {
                if first.group == "Gaps" {
                    self.gap_rows(ui, doc, rows, &query);
                    return;
                }
                for (i, field) in rows.iter().enumerate() {
                    if i > 0 {
                        ui.add_space(8.);
                        divider(ui);
                        ui.add_space(8.);
                    }
                    ui.push_id(field.key, |ui| {
                        if all {
                            ui.label(
                                egui::RichText::new(field.key)
                                    .monospace()
                                    .size(12.)
                                    .color(design::muted(ui)),
                            );
                            if matches!(field.kind, Kind::Layout) {
                                description(ui, field.title, field.help);
                            }
                        }
                        self.field(ui, doc, field, profile, monitors);
                    });
                }
            });
        }
        if !shown {
            help(
                ui,
                "No matching settings. Try a different name or TOML key.",
            );
        }
        ui.add_space(16.);
    }

    fn gap_rows(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        fields: &[&Field],
        query: &str,
    ) {
        let show_inner =
            query.trim().is_empty() || fields.iter().any(|f| f.key.starts_with("gaps.inner."));
        let show_outer =
            query.trim().is_empty() || fields.iter().any(|f| f.key.starts_with("gaps.outer."));
        let mut rendered = 0usize;
        for (show, id, title, detail, keys) in [
            (
                show_inner,
                "gaps.inner",
                "Inner gaps",
                "Between windows",
                INNER_GAP_KEYS,
            ),
            (
                show_outer,
                "gaps.outer",
                "Outer gaps",
                "At display edges",
                OUTER_GAP_KEYS,
            ),
        ] {
            if !show {
                continue;
            }
            if rendered > 0 {
                ui.add_space(8.);
                divider(ui);
                ui.add_space(8.);
            }
            rendered += 1;
            self.gap_row(ui, doc, id, title, detail, keys);
        }
    }

    fn gap_row(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        id: &str,
        title: &str,
        detail: &str,
        keys: &[&str],
    ) {
        ui.push_id(id, |ui| {
            let paths: Vec<Vec<&str>> = keys.iter().map(|k| path(&[], k)).collect();
            let items: Vec<Option<&Item>> = paths.iter().map(|p| get(doc, p)).collect();
            let has_any = items.iter().any(Option::is_some);
            let has_non_int = items.iter().flatten().any(|item| !item.is_integer());
            let values: Vec<i64> = items
                .iter()
                .map(|item| item.and_then(Item::as_integer).unwrap_or(0))
                .collect();
            let mixed = !has_non_int && values.windows(2).any(|w| w[0] != w[1]);
            let mut change = None;
            let mut reset = false;
            let builder = egui::UiBuilder::new().sense(egui::Sense::click());
            let response = ui
                .scope_builder(builder, |ui| {
                    row(ui, title, detail, 128., |ui| {
                        if has_non_int {
                            if ui
                                .link("TOML")
                                .on_hover_text("Edit per-display values")
                                .clicked()
                            {
                                self.requested_page = Some("Edit TOML");
                            }
                            return;
                        }
                        let mut v = values[0];
                        let changed = ui
                            .scope(|ui| {
                                ui.spacing_mut().interact_size.x = 54.0;
                                ui.spacing_mut().text_edit_width = 54.0;
                                ui.spacing_mut().button_padding.x = 4.0;
                                ui.add_sized(
                                    [54.0, 32.0],
                                    egui::DragValue::new(&mut v).range(0..=i64::from(i32::MAX)),
                                )
                                .changed()
                            })
                            .inner;
                        if mixed {
                            ui.label(
                                egui::RichText::new("mixed")
                                    .size(12.)
                                    .color(design::muted(ui)),
                            )
                            .on_hover_text(
                                "Edges currently have different values; editing sets all edges to the same value.",
                            );
                        }
                        if changed {
                            change = Some(v);
                        }
                    });
                })
                .response;
            if has_any {
                response.context_menu(|ui| {
                    if ui.button("Reset to default").clicked() {
                        reset = true;
                        ui.close_menu();
                    }
                });
            }
            if reset {
                reset_unified_gap(doc, keys);
            } else if let Some(v) = change {
                apply_unified_gap(doc, keys, v);
            }
        });
    }

    fn field(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        field: &Field,
        profile: TargetProfile,
        monitors: &[MonitorSnap],
    ) {
        if matches!(field.kind, Kind::Map) {
            if field.key == "workspace-to-monitor-force-assignment" {
                self.assignments(ui, doc, &[], field, monitors);
            } else {
                self.map(ui, doc, &[], field);
            }
            return;
        }
        let keys = path(&[], field.key);
        let current = get(doc, &keys);
        let mut change = None;
        let mut reset = false;
        let builder = egui::UiBuilder::new().sense(egui::Sense::click());
        let version = doc.get("config-version").and_then(Item::as_integer);
        let response = ui.scope_builder(builder, |ui| match field.kind {
            Kind::Labels => self.link(ui, field, "Workspaces"),
            Kind::Link(page) => self.link(ui, field, page),
            Kind::Map => {}
            Kind::Persistent if version != Some(2) => {
                let detail = "Version 1 derives workspaces automatically and upgrades to version 2 on save.";
                row(ui, field.title, detail, 118., |ui| {
                    if ui.button("Upgrade to 2").clicked() {
                        self.upgrade_requested = true;
                    }
                });
            }
            Kind::Persistent | Kind::List => {
                description(ui, field.title, field.help);
                ui.add_space(5.);
                change = if matches!(field.kind, Kind::List) {
                    self.list(ui, field, current, profile)
                } else {
                    self.persistent(ui, current)
                };
            }
            Kind::Layout => {
                let layout = current.and_then(Item::as_str).unwrap_or("tiles");
                change = illustrations::layouts(ui, layout);
            }
            Kind::Toggle(default) => row(ui, field.title, field.help, 36., |ui| {
                let mut v = current.and_then(Item::as_bool).unwrap_or(default);
                if design::toggle(ui, &mut v).changed() {
                    change = Some(v.into());
                }
            }),
            _ if field.key == "new-window-placement" => {
                change = self.placement(ui, field, current);
            }
            _ => row(ui, field.title, field.help, 118., |ui| {
                change = self.scalar(ui, field, current);
            }),
        }).response;
        if current.is_some() && !matches!(field.kind, Kind::Labels | Kind::Link(_)) {
            response.context_menu(|ui| {
                if ui.button("Reset to default").clicked() {
                    reset = true;
                    ui.close_menu();
                }
            });
        }
        if reset {
            remove(doc.as_item_mut(), &keys);
        } else if let Some(value) = change {
            put(doc, &keys, value);
        }
    }

    fn placement(
        &mut self,
        ui: &mut egui::Ui,
        field: &Field,
        current: Option<&Item>,
    ) -> Option<Value> {
        let focused = current.and_then(Item::as_str) != Some("root");
        let (explanation, caption) = if focused {
            (
                "Use the focused group’s layout. If no tiled window is focused here, join the workspace root.",
                "Here, the orange window joins the accordion.",
            )
        } else {
            (
                "Use the workspace’s top-level layout, even when a window in a nested group has focus.",
                "Here, the orange window becomes a third tile.",
            )
        };
        let mut change = None;
        ui.add_space(4.);
        ui.horizontal(|ui| {
            let width = (ui.available_width() * 0.255).min(156.);
            let start = ui.cursor().min;
            ui.add_space(width + 20.);
            let text = ui
                .vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(design::bold(field.title, 13.));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            change = self.scalar(ui, field, current);
                        });
                    });
                    ui.add_space(3.);
                    help(ui, explanation);
                    help(ui, caption);
                })
                .response
                .rect;
            illustrations::placement(ui, focused, width, egui::pos2(start.x, text.center().y));
        });
        ui.add_space(4.);
        change
    }

    fn link(&mut self, ui: &mut egui::Ui, field: &Field, page: &'static str) {
        row(ui, field.title, field.help, 120., |ui| {
            if ui.link(page).clicked() {
                self.requested_page = Some(page);
            }
        });
    }

    fn raw(&mut self, ui: &mut egui::Ui) {
        if ui.link("Edit TOML").clicked() {
            self.requested_page = Some("Edit TOML");
        }
    }

    fn scalar(
        &mut self,
        ui: &mut egui::Ui,
        field: &Field,
        current: Option<&Item>,
    ) -> Option<Value> {
        match field.kind {
            Kind::Number(default) => {
                if current.is_some_and(|item| !item.is_integer()) {
                    if ui
                        .link("TOML")
                        .on_hover_text("Edit per-display values")
                        .clicked()
                    {
                        self.requested_page = Some("Edit TOML");
                    }
                    return None;
                }
                let mut v = current.and_then(Item::as_integer).unwrap_or(default);
                let range = i64::from(i32::MIN)..=i64::from(i32::MAX);
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.x = 54.0;
                    ui.spacing_mut().text_edit_width = 54.0;
                    ui.spacing_mut().button_padding.x = 4.0;
                    ui.add_sized([54.0, 32.0], egui::DragValue::new(&mut v).range(range))
                        .changed()
                        .then(|| v.into())
                })
                .inner
            }
            Kind::Choice(options) => {
                let before = current.and_then(Item::as_str).unwrap_or(options[0]);
                let mut v = before;
                let width = if field.key == "new-window-placement" {
                    140.
                } else {
                    104.
                };
                picker(ui, width, &display(v)).show_ui(ui, |ui| {
                    for &choice in options {
                        ui.selectable_value(&mut v, choice, display(choice));
                    }
                });
                (before != v).then(|| v.into())
            }
            _ => None,
        }
    }
}

fn picker(ui: &mut egui::Ui, width: f32, text: &str) -> egui::ComboBox {
    ui.spacing_mut().icon_width = 12.;
    ui.spacing_mut().icon_spacing = 5.;
    egui::ComboBox::from_id_salt("choice")
        .width(width)
        .selected_text(text)
        .icon(|ui, r, _, _, _| {
            let c = r.center();
            ui.painter().add(egui::Shape::line(
                vec![
                    c + egui::vec2(-4., -2.),
                    c + egui::vec2(0., 2.),
                    c + egui::vec2(4., -2.),
                ],
                (1.6_f32, ui.visuals().text_color()),
            ));
        })
}

fn display(value: &str) -> String {
    match value {
        "focused" => "Focused group".into(),
        "root" => "Workspace root".into(),
        _ => {
            let mut text = value.to_owned();
            if let Some(first) = text.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            text
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_preserve_comments_and_siblings() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = "# note\ngaps.inner.horizontal = 4 # keep\n[mode.main.binding]\nalt-a = 'workspace A'\n".parse()?;
        put(&mut doc, &["gaps", "inner", "horizontal"], 7.into());
        put(&mut doc, &["gaps", "outer", "left"], 12.into());
        let source = doc.to_string();
        assert!(source.contains("# note\ngaps.inner.horizontal = 7 # keep"));
        assert!(source.contains("alt-a = 'workspace A'"));
        let reread: DocumentMut = source.parse()?;
        assert_eq!(reread["gaps"]["outer"]["left"].as_integer(), Some(12));
        Ok(())
    }

    #[test]
    fn wayland_is_inherited_and_reset_removes_empty_groups() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut =
            "gaps.outer.top = 1\n[os.linux.wayland]\ngaps.outer.top = 3\n".parse()?;
        let scope = &["os", "linux", "gnome"];
        let keys = path(scope, "gaps.outer.top");
        put(&mut doc, &keys, 6.into());
        let value = |doc: &DocumentMut, scope: &[&str]| {
            effective(doc, scope, "gaps.outer.top").and_then(Item::as_integer)
        };
        assert_eq!(value(&doc, scope), Some(6));
        assert_eq!(value(&doc, &["os", "linux", "x11"]), Some(1));
        remove(doc.as_item_mut(), &keys);
        assert_eq!(value(&doc, scope), Some(3));
        assert!(get(&doc, scope).is_none());
        Ok(())
    }

    #[test]
    fn platform_edits_validate_across_profiles() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = aero_config::DEFAULT_CONFIG_TOML.parse()?;
        for (query, scope, value) in [
            (
                "modal overlay",
                &["os", "linux", "kde"][..],
                Value::from(true),
            ),
            ("mask key vk", &["os", "windows"][..], Value::from(233)),
            ("physical preset", &["os", "linux"][..], Value::from(true)),
        ] {
            let fields: Vec<_> = FIELDS.iter().filter(|f| matches_search(f, query)).collect();
            assert_eq!(fields.len(), 1);
            let field = fields[0];
            assert!(restricted(field, &[]).is_some());
            assert!(restricted(field, scope).is_none());
            put(&mut doc, &path(scope, field.key), value);
        }
        let parsed =
            aero_config::parse_config_str(&doc.to_string(), &aero_config::ParseOptions::default());
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(
            parsed.profiles[&TargetProfile::Windows].windows.mask_key_vk,
            233
        );
        assert!(
            parsed.profiles[&TargetProfile::LinuxGnome]
                .linux
                .use_physical_preset
        );
        Ok(())
    }

    #[test]
    fn opening_every_pane_is_read_only() -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = aero_config::DEFAULT_CONFIG_TOML.parse()?;
        let before = doc.to_string();
        let ctx = egui::Context::default();
        design::install(&ctx);
        let mut prefs = Preferences::default();
        let monitors = vec![MonitorSnap {
            output_id: Some("cg-display-1".into()),
            index: 1,
            name: "Built-in Retina Display".into(),
            is_primary: true,
        }];
        for (page, query) in [
            ("General", ""),
            ("Layout & gaps", ""),
            ("Workspaces", ""),
            ("Automation", ""),
            ("Environment", ""),
            ("Platform", ""),
            ("Search", "gaps"),
        ] {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(650.0);
                    prefs.ui(
                        ui,
                        &mut doc,
                        &[],
                        page,
                        query,
                        TargetProfile::MacOs,
                        &monitors,
                        false,
                    );
                });
            });
        }
        assert_eq!(before, doc.to_string());
        Ok(())
    }

    #[test]
    fn unified_gaps_write_all_constituent_keys_and_reset_removes_all()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut = "gaps.inner.horizontal = 4\ngaps.outer.top = 8\n".parse()?;
        apply_unified_gap(&mut doc, INNER_GAP_KEYS, 12);
        assert_eq!(doc["gaps"]["inner"]["horizontal"].as_integer(), Some(12));
        assert_eq!(doc["gaps"]["inner"]["vertical"].as_integer(), Some(12));
        apply_unified_gap(&mut doc, OUTER_GAP_KEYS, 16);
        for edge in ["left", "right", "top", "bottom"] {
            assert_eq!(doc["gaps"]["outer"][edge].as_integer(), Some(16));
        }
        reset_unified_gap(&mut doc, INNER_GAP_KEYS);
        assert!(get(&doc, &["gaps", "inner"]).is_none());
        reset_unified_gap(&mut doc, OUTER_GAP_KEYS);
        assert!(get(&doc, &["gaps", "outer"]).is_none());
        Ok(())
    }

    #[test]
    fn unified_gaps_preserve_non_integer_per_monitor_values_on_render()
    -> Result<(), toml_edit::TomlError> {
        let mut doc: DocumentMut =
            "gaps.outer.top = [{ monitor.main = 10 }, 4]\ngaps.outer.bottom = 4\n".parse()?;
        let before = doc.to_string();
        let ctx = egui::Context::default();
        design::install(&ctx);
        let mut prefs = Preferences::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(650.0);
                prefs.ui(
                    ui,
                    &mut doc,
                    &[],
                    "Layout & gaps",
                    "",
                    TargetProfile::MacOs,
                    &[],
                    false,
                );
            });
        });
        assert_eq!(doc.to_string(), before);
        Ok(())
    }

    #[test]
    fn config_version_setting_is_removed_from_catalog() {
        assert!(
            FIELDS
                .iter()
                .all(|f| f.key != "config-version" && f.title != "Configuration version"),
            "Configuration version setting must not appear in Settings catalog"
        );
    }
}
