//! Window rule creation and summaries. Use Edit TOML for arbitrary callbacks.
use super::{View, config, design};
use eframe::egui;
use toml_edit::{Item, TableLike};

const EXAMPLE: &str = r"[[on-window-detected]]
if.window-title-regex-substring = 'Picture-in-Picture'
run = 'layout floating'";

const INLINE_EXAMPLE: &str =
    "{ if = { window-title-regex-substring = 'Picture-in-Picture' }, run = 'layout floating' }";

fn platform(name: &str) -> &str {
    match name {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        "gnome" => "GNOME",
        "kde" => "KDE",
        "wayland" => "Wayland",
        "x11" => "X11",
        other => other,
    }
}

fn scope_label(scope: &[&str], os: Option<&Item>) -> String {
    let mut parts: Vec<_> = scope
        .iter()
        .skip(1)
        .map(|key| platform(key).to_owned())
        .collect();
    if let Some(filter) = os {
        parts.push(if let Some(list) = filter.as_array() {
            list.iter()
                .filter_map(|v| v.as_str())
                .map(platform)
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            platform(filter.as_str().unwrap_or("Check OS filter")).to_owned()
        });
    }
    parts.dedup();
    parts.join(" · ")
}

fn condition(item: Option<&Item>, app_name: impl Fn(&str) -> String) -> String {
    let Some(item) = item else {
        return "All windows".into();
    };
    if let Some(expression) = item.as_str() {
        return expression.to_owned();
    }
    let Some(table) = item.as_table_like() else {
        return "Check condition in TOML".into();
    };
    table
        .iter()
        .map(|(key, value)| {
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            match key {
                "app-id" => app_name(&text),
                "window-title-regex-substring" => format!("Title: {text}"),
                "app-name-regex-substring" => format!("App: {text}"),
                "workspace" => format!("Workspace {text}"),
                _ => format!("{key}: {text}"),
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn action(table: &dyn TableLike) -> String {
    let Some(run) = table.get("run") else {
        return "Check action in TOML".into();
    };
    if let Some(shell) = config::parse_run_shell(run)
        && let Some(rule) = aero_config::simple_app_launch_shell(&shell)
    {
        let mut labels = Vec::new();
        if rule.floating {
            labels.push("Floating".to_owned());
        }
        if let Some(ws) = rule.workspace {
            labels.push(format!("Workspace {}", ws.as_str()));
        }
        if !labels.is_empty() {
            return labels.join(" · ");
        }
    }
    run.as_str()
        .map_or_else(|| run.to_string().trim().to_owned(), str::to_owned)
}

impl View<'_> {
    pub(super) fn custom_rules(&self, ui: &mut egui::Ui, show_guide: &mut bool) -> bool {
        let rules = &self.callbacks.custom;
        let muted = design::muted(ui);
        ui.add_space(18.0);
        if self.refresh.is_some() && rules.is_empty() {
            return false;
        }
        ui.horizontal(|ui| {
            ui.label(design::bold("Saved custom rules", 14.0));
            if !rules.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let noun = if rules.len() == 1 { "rule" } else { "rules" };
                    ui.colored_label(muted, format!("{} {noun}", rules.len()));
                });
            }
        });
        ui.add_space(4.0);
        design::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if rules.is_empty() {
                ui.label("Target specific windows by title. For example, float a Picture-in-Picture window while keeping the rest of your browser tiled.");
            }
            for (index, (scope, table)) in rules.iter().enumerate() {
                if index > 0 { ui.separator(); }
                let Some(table) = table else {
                    ui.label("Review this rule in the TOML editor.");
                    continue;
                };
                let title = condition(table.get("if"), |id| self.app_name(id).to_owned());
                let result = if config::window::overrides(self.doc, self.snapshot.profile, scope, *table) {
                    "Window rule takes priority on an exact title match".to_owned()
                } else if config::overridden(self.doc, scope, *table) {
                    "Overridden by launch rule".to_owned()
                } else {
                    action(*table)
                };
                ui.columns(2, |columns| {
                    columns[0].add(egui::Label::new(design::bold(title, 13.0)).wrap());
                    columns[1].with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        ui.add(egui::Label::new(result).wrap());
                    });
                });
                let mut caption = scope_label(scope, table.get("os"));
                if !caption.is_empty() { caption.push_str(" · "); }
                caption.push_str(if table.get("check-further-callbacks").and_then(Item::as_bool) == Some(true) {
                    "Continues after a match"
                } else {
                    "Stops after a match"
                });
                ui.colored_label(muted, caption);
            }
        });
        ui.add_space(6.0);
        if !rules.is_empty() {
            ui.colored_label(
                muted,
                "Custom rules run after launch rules and can change where a window opens.",
            );
        }
        let open = ui
            .horizontal_wrapped(|ui| {
                let label = if rules.is_empty() {
                    "Open configuration file"
                } else {
                    "Edit configuration file"
                };
                let open = ui.button(label).clicked();
                if ui
                    .link(if *show_guide {
                        "Hide documentation"
                    } else {
                        "View documentation"
                    })
                    .clicked()
                {
                    *show_guide = !*show_guide;
                }
                open
            })
            .inner;
        if *show_guide {
            ui.add_space(6.0);
            if self
                .doc
                .get("on-window-detected")
                .is_some_and(Item::is_array)
            {
                ui.label("In Edit TOML, add this entry inside the existing on-window-detected array. Separate entries with commas.");
                ui.monospace(INLINE_EXAMPLE);
            } else {
                ui.label("In Edit TOML, add a block like this at the end of the file.");
                ui.monospace(EXAMPLE);
            }
            ui.label("This example floats windows whose title matches “Picture-in-Picture”. Rules run in order and stop at the first match unless check-further-callbacks is true.");
        }
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use toml_edit::DocumentMut;

    #[test]
    fn inline_example_and_overridden_stop_rule() -> Result<(), toml_edit::TomlError> {
        let text = format!(
            "config-version = 2\non-window-detected = [{{ if = {{ app-id = 'browser' }}, run = 'layout floating' }}, {INLINE_EXAMPLE}]\n[app-launch.browser]\nworkspace = 'B'\n"
        );
        let parsed = aero_config::parse_config_str(&text, &aero_config::ParseOptions::default());
        assert_eq!(parsed.errors.len(), 0, "{:?}", parsed.errors);
        let doc = text.parse::<DocumentMut>()?;
        let groups = config::callbacks(&doc);
        let [(scope, Some(stop)), (_, Some(title))] = groups.custom.as_slice() else {
            panic!("both the stop rule and the title rule must stay visible");
        };
        assert!(config::overridden(&doc, scope, *stop));
        assert!(!config::overridden(&doc, scope, *title));
        Ok(())
    }

    #[test]
    fn summaries_preserve_order_filters_and_compound_commands() -> Result<(), toml_edit::TomlError>
    {
        let doc: DocumentMut = r#"
[[on-window-detected]]
if.app-id = "browser"
if.window-title-regex-substring = "Popup"
os = ["windows", "linux"]
run = ["layout floating", "move-node-to-workspace D"]

[[os.linux.kde.on-window-detected]]
if = "test %{app-id} = 'terminal'"
run = ["layout tiling", "focus left"]
"#
        .parse()?;
        let callbacks = config::callbacks(&doc);
        assert_eq!(callbacks.custom.len(), 2);
        let [(base, Some(first)), (overlay, Some(second))] = callbacks.custom.as_slice() else {
            panic!("expected two custom rules");
        };
        assert_eq!(scope_label(base, first.get("os")), "Windows, Linux");
        assert_eq!(
            condition(first.get("if"), str::to_uppercase),
            "BROWSER · Title: Popup"
        );
        assert_eq!(action(*first), "Floating · Workspace D");
        assert_eq!(scope_label(overlay, second.get("os")), "Linux · KDE");
        assert_eq!(
            condition(second.get("if"), str::to_owned),
            "test %{app-id} = 'terminal'"
        );
        assert_eq!(action(*second), r#"["layout tiling", "focus left"]"#);
        Ok(())
    }
}
