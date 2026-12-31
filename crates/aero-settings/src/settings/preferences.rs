mod catalog;
mod collections;

use aero_config::TargetProfile;
use catalog::{FIELDS, Field};
use eframe::egui;
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value};

#[derive(Debug, Default)]
pub(super) struct Preferences {
    pub(super) requested_page: Option<&'static str>,
    filter: String,
    new_label: (String, String),
    new_variable: (String, String),
    new_assignment: (String, String),
    new_workspace: String,
    layer: String,
}

#[derive(Clone, Copy)]
enum Kind {
    Toggle(bool),
    Number(i64),
    Choice(&'static [&'static str]),
    Version,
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

fn restricted(field: &Field, scope: &[&str]) -> Option<&'static str> {
    match field.key {
        "config-version" if !scope.is_empty() => Some("All platforms"),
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

impl Preferences {
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        page: &str,
        search: &str,
        profile: TargetProfile,
    ) {
        let layer = scope.join(".");
        if self.layer != layer {
            *self = Self {
                layer,
                ..Self::default()
            };
        }
        let all = page == "All settings";
        let query = search.to_lowercase().replace(['-', '.', '_'], " ");
        let mut group = "";
        let mut owner = "";
        ui.spacing_mut().interact_size.y = 28.0;
        for field in FIELDS {
            if (!all && page != field.page) || !matches_search(field, &query) {
                continue;
            }
            let compact_gaps = !all && query.trim().is_empty() && field.group == "Gaps";
            if compact_gaps && field.key != "gaps.inner.horizontal" {
                continue;
            }
            if field.group == group {
                ui.separator();
            } else {
                group = field.group;
                ui.add_space(if owner.is_empty() { 6.0 } else { 16.0 });
                owner = field.page;
                if all && owner != page {
                    ui.strong(format!("{owner}  /  {group}"));
                } else if !matches!(field.kind, Kind::Labels) {
                    ui.strong(group);
                }
                ui.add_space(4.0);
            }
            if compact_gaps {
                self.gap_rows(ui, doc, scope);
                continue;
            }
            ui.push_id((scope, field.key), |ui| {
                if all {
                    ui.add(
                        egui::Label::new(egui::RichText::new(field.key).monospace().weak()).wrap(),
                    );
                }
                if let Some(target) = restricted(field, scope) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(field.title);
                        ui.weak(format!("Select {target} to edit."));
                    });
                } else {
                    self.field(ui, doc, scope, field, profile, all);
                }
            });
        }
        if group.is_empty() {
            ui.label("No matching settings. Try a different name or TOML key.");
        }
        ui.add_space(16.0);
    }

    fn gap_rows(&mut self, ui: &mut egui::Ui, doc: &mut DocumentMut, scope: &[&str]) {
        for (prefix, title, help) in [
            ("gaps.inner.", "Inner gaps", "Between windows"),
            ("gaps.outer.", "Outer gaps", "At display edges"),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(135.0);
                    ui.label(title);
                    ui.label(help);
                });
                for field in FIELDS.iter().filter(|field| field.key.starts_with(prefix)) {
                    ui.push_id(field.key, |ui| {
                        ui.vertical(|ui| {
                            ui.label(field.title);
                            let keys = path(scope, field.key);
                            let current = effective(doc, scope, field.key);
                            if let Some(value) = self.scalar(ui, field, current) {
                                put(doc, &keys, value);
                            }
                            if !scope.is_empty() {
                                if get(doc, &keys).is_none() {
                                    ui.weak("Inherited");
                                } else if ui.small_button("Inherit").clicked() {
                                    remove(doc.as_item_mut(), &keys);
                                }
                            }
                        });
                    });
                }
            });
        }
    }

    fn field(
        &mut self,
        ui: &mut egui::Ui,
        doc: &mut DocumentMut,
        scope: &[&str],
        field: &Field,
        profile: TargetProfile,
        all: bool,
    ) {
        let keys = path(scope, field.key);
        let local = get(doc, &keys).is_some();
        let current = effective(doc, scope, field.key);
        let inherited = !scope.is_empty() && !local;
        match field.kind {
            Kind::Labels if !all => self.labels(ui, doc, scope),
            Kind::Labels => self.link(ui, field, "Workspaces"),
            Kind::Link(page) => self.link(ui, field, page),
            Kind::Map => self.map(ui, doc, scope, field),
            Kind::Persistent if doc.get("config-version").and_then(Item::as_integer) != Some(2) => {
                ui.label("Version 1 keeps workspaces from shortcuts and display assignments. To edit this list, select version 2 in General.");
                if ui.link("General").clicked() {
                    self.requested_page = Some("General");
                }
            }
            _ => {
                let mut change = None;
                let mut reset = false;
                ui.horizontal(|ui| {
                    if !matches!(field.kind, Kind::Toggle(_)) {
                        ui.label(field.title);
                    }
                    if let Kind::Toggle(default) = field.kind {
                        let mut v = current.and_then(Item::as_bool).unwrap_or(default);
                        if ui.checkbox(&mut v, field.title).changed() {
                            change = Some(v.into());
                        }
                    }
                    if inherited {
                        ui.weak("Inherited");
                    }
                    if local
                        && ui
                            .small_button(if scope.is_empty() { "Reset" } else { "Inherit" })
                            .on_hover_text("Remove this setting from the selected layer")
                            .clicked()
                    {
                        reset = true;
                    }
                    if matches!(
                        field.kind,
                        Kind::Choice(_) | Kind::Number(_) | Kind::Version
                    ) {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            change = self.scalar(ui, field, current);
                        });
                    }
                });
                let help = match (field.key, current.and_then(Item::as_str)) {
                    ("new-window-placement", Some("root")) => {
                        "Join the workspace root, even when a nested group has focus."
                    }
                    ("new-window-placement", _) => {
                        "Use the focused group’s layout. If no tiled window is focused here, join the workspace root."
                    }
                    _ => field.help,
                };
                ui.label(help);
                match field.kind {
                    Kind::Layout => {
                        change = layouts(ui, current.and_then(Item::as_str).unwrap_or("tiles"));
                    }
                    Kind::List => change = self.list(ui, field, current, profile),
                    Kind::Persistent => change = self.persistent(ui, current),
                    _ => {}
                }
                if reset {
                    remove(doc.as_item_mut(), &keys);
                } else if let Some(value) = change {
                    put(doc, &keys, value);
                }
            }
        }
    }

    fn link(&mut self, ui: &mut egui::Ui, field: &Field, page: &'static str) {
        ui.horizontal_wrapped(|ui| {
            ui.label(field.title);
            if ui.link(page).clicked() {
                self.requested_page = Some(page);
            }
        });
        ui.label(field.help);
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
                    self.raw(ui);
                    ui.weak("Per display");
                    return None;
                }
                let mut v = current.and_then(Item::as_integer).unwrap_or(default);
                let range = if field.key == "mask-key-vk" {
                    0..=255
                } else {
                    i64::from(i32::MIN)..=i64::from(i32::MAX)
                };
                ui.add(egui::DragValue::new(&mut v).range(range))
                    .changed()
                    .then(|| v.into())
            }
            Kind::Version => {
                let mut v = current.and_then(Item::as_integer).unwrap_or(1);
                let before = v;
                ui.selectable_value(&mut v, 2, "2");
                ui.selectable_value(&mut v, 1, "1");
                (before != v).then(|| v.into())
            }
            Kind::Choice(options) => {
                let before = current.and_then(Item::as_str).unwrap_or(options[0]);
                let mut v = before;
                egui::ComboBox::from_id_salt("choice")
                    .width(158.0)
                    .selected_text(display(v))
                    .show_ui(ui, |ui| {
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

fn display(value: &str) -> String {
    match value {
        "focused" => "Focused group".into(),
        "root" => "Workspace root".into(),
        "register-hotkey" => "RegisterHotKey".into(),
        "low-level-hook" => "Low-level hook".into(),
        _ => {
            let mut text = value.to_owned();
            if let Some(first) = text.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            text
        }
    }
}

fn layouts(ui: &mut egui::Ui, current: &str) -> Option<Value> {
    let mut change = None;
    ui.columns(2, |columns| {
        for (ui, (name, help)) in columns.iter_mut().zip([
            ("tiles", "Fit windows side by side."),
            ("accordion", "Stack windows with visible edges."),
        ]) {
            let selected = name == current;
            let mut frame = egui::Frame::group(ui.style());
            if selected {
                frame.stroke = ui.visuals().selection.stroke;
            }
            let response = frame
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if ui.available_width() > 220.0 {
                            layout_preview(ui, name, selected);
                        }
                        ui.vertical(|ui| {
                            if ui.radio(selected, display(name)).clicked() {
                                change = Some(name.into());
                            }
                            ui.label(help);
                        });
                    });
                })
                .response;
            if response.interact(egui::Sense::click()).clicked() {
                change = Some(name.into());
            }
        }
    });
    change
}

fn layout_preview(ui: &mut egui::Ui, name: &str, selected: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(76.0, 52.0), egui::Sense::hover());
    let accent = if selected {
        ui.visuals().selection.stroke.color
    } else {
        ui.visuals().weak_text_color()
    };
    let tile = |x, y, w, h, fill| {
        let r = egui::Rect::from_min_size(rect.min + egui::vec2(x, y), egui::vec2(w, h));
        ui.painter().rect_filled(r, 4.0, fill);
        ui.painter()
            .rect_stroke(r, 4.0, (1.0, accent), egui::StrokeKind::Inside);
    };
    let bg = ui.visuals().extreme_bg_color;
    if name == "tiles" {
        tile(0.0, 0.0, 36.0, 52.0, accent);
        tile(40.0, 0.0, 36.0, 24.0, bg);
        tile(40.0, 28.0, 36.0, 24.0, bg);
    } else {
        tile(16.0, 0.0, 60.0, 52.0, bg);
        tile(8.0, 0.0, 60.0, 52.0, bg);
        tile(0.0, 0.0, 60.0, 52.0, accent);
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
        let mut prefs = Preferences::default();
        for page in [
            "General",
            "Layout & gaps",
            "Workspaces",
            "Automation",
            "Environment",
            "Platform",
            "All settings",
        ] {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(650.0);
                    prefs.ui(ui, &mut doc, &[], page, "", TargetProfile::MacOs);
                });
            });
        }
        assert_eq!(before, doc.to_string());
        Ok(())
    }
}
