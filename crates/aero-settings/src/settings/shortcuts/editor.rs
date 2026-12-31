use aero_config::TargetProfile;
use eframe::egui;
use toml_edit::{DocumentMut, Value};

use super::{Binding, Model, describe, model, paint_caps, primary, title};

#[derive(Default)]
pub(super) struct Editor {
    old: Option<Binding>,
    pub key: String,
    command: String,
    recording: bool,
    pub added: bool,
    error: String,
}

fn command(value: &Value) -> String {
    value.as_str().map_or_else(
        || {
            let mut copy = value.clone();
            copy.decor_mut().clear();
            copy.to_string()
        },
        str::to_owned,
    )
}

impl Editor {
    pub fn new(row: Option<&Binding>) -> Self {
        Self {
            old: row.cloned(),
            key: row.map_or_else(String::new, |r| r.key.clone()),
            command: row.map_or_else(String::new, |r| command(&r.value)),
            ..Self::default()
        }
    }

    fn value(&self) -> Result<Value, String> {
        if let Some(old) = &self.old
            && command(&old.value) == self.command
        {
            return Ok(old.value.clone());
        }
        let text = self.command.trim();
        let mut value = if text.starts_with('[') {
            text.parse::<Value>().map_err(|e| e.to_string())?
        } else {
            Value::from(text)
        };
        if let Some(old) = &self.old {
            *value.decor_mut() = old.value.decor().clone();
        }
        Ok(value)
    }

    fn validate(&self, model: &Model, mode: &str, profile: TargetProfile) -> Result<bool, String> {
        let key = self.key.trim();
        let id = model.id(profile, key)?;
        for row in model.rows(mode) {
            if self.old.as_ref().is_some_and(|old| old.key == row.key) {
                continue;
            }
            if model.id(profile, &row.key).as_ref() == Ok(&id) {
                let (_, name) = describe(row.action(), model);
                return Err(format!(
                    "Already assigned to “{name}” in {} mode. Choose different keys.",
                    title(mode)
                ));
            }
        }
        Ok(self
            .old
            .as_ref()
            .is_some_and(|old| model.id(profile, &old.key).as_ref() == Ok(&id)))
    }

    fn recorder(&mut self, ui: &mut egui::Ui, profile: TargetProfile) {
        ui.strong("Shortcut");
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 94.0), egui::Sense::click());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        let hint = if self.recording {
            "Press a key combination · Esc cancels"
        } else {
            "Click to record a shortcut"
        };
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, hint));
        let style = ui.style().interact(&response);
        ui.painter().rect(
            rect,
            10,
            ui.visuals().extreme_bg_color,
            style.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let key = if self.key.is_empty() {
            "—"
        } else {
            &self.key
        };
        let area = egui::Rect::from_center_size(
            rect.center() - egui::vec2(0.0, 14.0),
            egui::vec2(rect.width() - 20.0, 40.0),
        );
        paint_caps(ui, area, key, profile, true);
        ui.painter().text(
            rect.center() + egui::vec2(0.0, 21.0),
            egui::Align2::CENTER_CENTER,
            hint,
            egui::FontId::proportional(12.0),
            ui.visuals().weak_text_color(),
        );
        if response.clicked() {
            response.request_focus();
            self.recording = !self.recording;
        }
        if self.recording {
            ui.painter().rect_stroke(
                response.rect,
                10,
                ui.visuals().selection.stroke,
                egui::StrokeKind::Inside,
            );
        }
        ui.collapsing("Enter keys as text", |ui| {
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.key)
                        .hint_text("alt-shift-h")
                        .desired_width(f32::INFINITY),
                )
                .has_focus()
            {
                self.recording = false;
            }
        });
    }

    fn header(&mut self, ui: &mut egui::Ui, scope: &[&str], mode: &str, model: &Model) {
        ui.heading(if self.old.is_some() {
            "Edit shortcut"
        } else {
            "Add shortcut"
        });
        let subtitle = self.old.as_ref().map_or_else(
            || {
                if scope.is_empty() {
                    "All platforms".into()
                } else {
                    scope.join(" / ")
                }
            },
            |r| describe(r.action(), model).1,
        );
        ui.weak(format!("{subtitle} · {} mode", title(mode)));
        if self.old.as_ref().is_some_and(|r| r.inherited) {
            ui.weak("Inherited · Changes apply only to this platform.");
        }
        ui.add_space(10.0);
        let edit = |ui: &mut egui::Ui| {
            let field = if self.command.trim_start().starts_with('[') {
                egui::TextEdit::multiline(&mut self.command).desired_rows(2)
            } else {
                egui::TextEdit::singleline(&mut self.command)
            };
            if ui
                .add(
                    field
                        .desired_width(f32::INFINITY)
                        .hint_text("e.g. workspace M"),
                )
                .has_focus()
            {
                self.recording = false;
            }
        };
        if self.old.is_some() {
            ui.collapsing("AeroGrid command", edit);
        } else {
            ui.strong("AeroGrid command");
            ui.scope(edit);
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        doc: &mut DocumentMut,
        scope: &[&str],
        mode: &str,
        profile: TargetProfile,
        model: &Model,
    ) -> bool {
        let recording = self.recording;
        let logical = profile.is_linux() && !model.mapping.use_physical_preset;
        if recording && let Some(key) = capture(ctx, logical) {
            self.recording = false;
            if !key.is_empty() {
                self.key = key;
            }
        }
        let mut close = false;
        let mut remove = false;
        let mut apply = false;
        let frame = egui::Frame::window(&ctx.style())
            .inner_margin(24)
            .corner_radius(15);
        let dialog = egui::Modal::new("shortcut-editor".into())
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(375.0_f32.min(ctx.screen_rect().width() - 64.0));
                self.header(ui, scope, mode, model);
                ui.add_space(6.0);
                self.recorder(ui, profile);
                let valid = self.validate(model, mode, profile);
                let error = ui.visuals().error_fg_color;
                if !self.key.trim().is_empty()
                    && let Err(message) = &valid
                {
                    ui.colored_label(error, message);
                } else if !self.error.is_empty() {
                    ui.colored_label(error, &self.error);
                }
                let changed = self
                    .old
                    .as_ref()
                    .is_none_or(|r| r.key != self.key.trim() || command(&r.value) != self.command);
                let enabled =
                    valid.is_ok() && changed && !self.recording && !self.command.trim().is_empty();
                ui.add_space(15.0);
                ui.horizontal(|ui| {
                    if self.old.is_some() {
                        remove = ui
                            .add(
                                egui::Button::new(egui::RichText::new("Remove").color(error))
                                    .frame(false),
                            )
                            .clicked();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if self.old.is_some() {
                            "Apply"
                        } else {
                            "Add shortcut"
                        };
                        apply = ui.add_enabled(enabled, primary(ui, label)).clicked();
                        close = ui.button("Cancel").clicked();
                    });
                });
            });
        if remove || apply {
            let result = if remove {
                model::change(doc, scope, mode, self.old.as_ref(), None, false)
            } else {
                self.value().and_then(|value| {
                    model::change(
                        doc,
                        scope,
                        mode,
                        self.old.as_ref(),
                        Some((self.key.trim(), value)),
                        self.validate(model, mode, profile)?,
                    )
                })
            };
            match result {
                Ok(()) => {
                    self.added = apply && self.old.is_none();
                    return true;
                }
                Err(e) => self.error = e,
            }
        }
        close || (!recording && dialog.should_close())
    }
}

fn capture(ctx: &egui::Context, logical: bool) -> Option<String> {
    ctx.input_mut(|input| {
        let index = input.events.iter().position(|e| {
            matches!(
                e,
                egui::Event::Key {
                    pressed: true,
                    repeat: false,
                    ..
                }
            )
        })?;
        let egui::Event::Key {
            key,
            physical_key,
            modifiers,
            ..
        } = input.events.remove(index)
        else {
            return None;
        };
        if key == egui::Key::Escape {
            return Some(String::new());
        }
        let physical = physical_key.unwrap_or(key);
        let name = notation(key, modifiers);
        if logical && aero_config::KeyCode::parse_qwerty(name.rsplit('-').next()?).is_some() {
            Some(name)
        } else {
            Some(notation(physical, modifiers))
        }
    })
}

fn notation(key: egui::Key, mods: egui::Modifiers) -> String {
    use egui::Key;
    let mut parts = Vec::new();
    if mods.ctrl {
        parts.push("ctrl");
    }
    if mods.alt {
        parts.push("alt");
    }
    if mods.shift {
        parts.push("shift");
    }
    if mods.mac_cmd {
        parts.push("cmd");
    }
    let name = key.name().to_lowercase();
    parts.push(match key {
        Key::OpenBracket => "leftSquareBracket",
        Key::CloseBracket => "rightSquareBracket",
        Key::Equals | Key::Plus => "equal",
        Key::Delete => "forwardDelete",
        Key::PageUp => "pageUp",
        Key::PageDown => "pageDown",
        _ => &name,
    });
    parts.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_chord_conflicts_with_reordered_alias_only_in_same_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let doc: DocumentMut = r"
[key-mapping.modifier-aliases]
mod = 'alt'
[mode.main.binding]
shift-mod-semicolon = 'focus down'
"
        .parse()?;
        let profile = TargetProfile::LinuxX11;
        let model = Model::load(&doc, &[], profile);
        let mut editor = Editor::new(None);
        editor.key = notation(
            egui::Key::Semicolon,
            egui::Modifiers::ALT | egui::Modifiers::SHIFT,
        );
        assert!(
            editor
                .validate(&model, "main", profile)
                .is_err_and(|e| e.contains("Focus down"))
        );
        assert!(editor.validate(&model, "service", profile).is_ok());
        Ok(())
    }
}
