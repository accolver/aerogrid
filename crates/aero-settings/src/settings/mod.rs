//! Separate native editor: no compositor objects, hotkey hooks or daemon lock in this process.
mod design;
#[cfg(target_os = "linux")]
mod linux_theme;
mod preferences;
mod rules;
mod shared;
mod shortcuts;

use super::config_file::{Document, Result, io};
use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_daemon::desktop::Snapshot;
use eframe::egui::{self, ViewportCommand, vec2};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use toml_edit::DocumentMut;

const PAGES: &[&str] = &[
    "General",
    "Layout & gaps",
    "Workspaces",
    "App rules",
    "Shortcuts",
    "Automation",
    "Environment",
    "All settings",
    "Edit TOML",
];

fn profile() -> TargetProfile {
    if cfg!(windows) {
        return TargetProfile::Windows;
    }
    if cfg!(target_os = "macos") {
        return TargetProfile::MacOs;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if desktop.to_ascii_lowercase().contains("kde") {
            return TargetProfile::LinuxKde;
        }
        return TargetProfile::LinuxGnome;
    }
    TargetProfile::LinuxX11
}

pub(super) fn dispatch() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().unwrap_or_else(|| "--settings".into());
    let result = if first == "--settings-session" {
        let Some(path) = args.next() else {
            return Some(ExitCode::FAILURE);
        };
        run(Some(PathBuf::from(path)), None)
    } else if first == "--settings" {
        let explicit = match (args.next(), args.next(), args.next()) {
            (None, None, None) => None,
            (Some(k), Some(p), None) if k == "--config-path" => Some(PathBuf::from(p)),
            _ => {
                eprintln!("Usage: aerogrid-daemon --settings [--config-path FILE]");
                return Some(ExitCode::FAILURE);
            }
        };
        run(None, explicit.as_deref())
    } else {
        return None;
    };
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("AeroGrid Settings: {e}");
            ExitCode::FAILURE
        }
    })
}

fn read_selection(dir: &Path) -> Result<Snapshot> {
    let path = dir.join("selection");
    // Rename first: a newer activation cannot be lost between reading and deleting.
    let current = dir.join("reading");
    io(fs::rename(path, &current))?;
    let request = io(fs::read(&current))?;
    let _ = fs::remove_file(current);
    serde_json::from_slice(&request).map_err(|e| e.to_string())
}

fn size(quick: bool) -> egui::Vec2 {
    if quick {
        vec2(370., 300.)
    } else {
        vec2(955., 706.)
    }
}
fn minimum(quick: bool) -> egui::Vec2 {
    if quick {
        vec2(320., 240.)
    } else {
        vec2(780., 510.)
    }
}
fn title(quick: bool) -> &'static str {
    if quick {
        "AeroGrid · App preferences"
    } else {
        "AeroGrid Settings"
    }
}
fn activate_running_daemon() -> Result<bool> {
    use aero_ipc::client::{IpcClient, IpcClientConfig, IpcClientError};
    #[cfg(unix)]
    let (endpoint, has_token) = {
        let path = io(aero_ipc::unix_sec::resolve_default_socket_path())?;
        if !path.exists() {
            return Ok(false);
        }
        let token = path
            .parent()
            .is_some_and(|p| p.join("session.token").exists());
        (path, token)
    };
    #[cfg(windows)]
    let (endpoint, has_token) = {
        let path = std::env::var("AEROGRID_SOCKET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"\\.\pipe\aerogrid".into());
        aero_ipc::validate_windows_pipe_path(&path)?;
        (
            PathBuf::from(path),
            aero_ipc::win_sec::default_windows_session_token_path().is_ok_and(|p| p.exists()),
        )
    };
    let mut cfg = IpcClientConfig::new(endpoint);
    cfg.require_session_token = has_token
        || std::env::var("AEROGRID_REQUIRE_SESSION_TOKEN")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let request = aero_ipc::ClientRequest::new(
        vec!["internal-open-settings".into()],
        String::new(),
        None,
        None,
    );
    match IpcClient::new(cfg).send_request(&request) {
        Ok(answer) if answer.exit_code == 0 => Ok(true),
        Ok(answer) => Err(answer.stderr),
        Err(IpcClientError::Connect { source, .. })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn run(dir: Option<PathBuf>, explicit: Option<&Path>) -> Result<()> {
    if dir.is_none() && explicit.is_none() && activate_running_daemon()? {
        return Ok(());
    }
    let snapshot = if let Some(path) = &dir {
        read_selection(path)?
    } else {
        let loaded = aero_daemon::load_config_source_blocking(explicit)?;
        Snapshot {
            profile: profile(),
            path: loaded.active_path,
            explicit: explicit.is_some(),
            native_tabs: false,
            apps: Vec::new(),
            workspaces: Vec::new(),
            quick: None,
        }
    };
    let quick = snapshot.quick.is_some();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("org.aerogrid.Settings")
            .with_inner_size(size(quick))
            .with_min_inner_size(minimum(quick))
            .with_active(true),
        ..Default::default()
    };
    eframe::run_native(
        title(quick),
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            design::install(ctx);
            #[cfg(target_os = "linux")]
            linux_theme::follow(ctx);
            Ok(Box::new(
                Settings::open(snapshot, dir).map_err(std::io::Error::other)?,
            ))
        }),
    )
    .map_err(|e| e.to_string())
}

fn parse_options(snapshot: &Snapshot) -> ParseOptions {
    ParseOptions {
        active_profile: snapshot.profile,
        inherited_env: std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect(),
        running_experimental_native_tabs: Some(snapshot.native_tabs),
    }
}

fn validate(raw: &str, snapshot: &Snapshot) -> Result<aero_config::ParseConfigResult> {
    let parsed = parse_config_str(raw, &parse_options(snapshot));
    if parsed.errors.is_empty() {
        Ok(parsed)
    } else {
        Err(parsed
            .errors
            .iter()
            .map(aero_config::ConfigDiagnostic::format_upstream)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

struct Settings {
    snapshot: Snapshot,
    session: Option<PathBuf>,
    owner: Option<File>,
    source: Document,
    doc: DocumentMut,
    raw: Option<String>,
    page: &'static str,
    search: String,
    preferences: preferences::Preferences,
    rules: rules::Rules,
    shortcuts: shortcuts::Shortcuts,
    message: String,
    error: Option<String>,
    pending: Option<([u8; 32], Instant)>,
    poll: Instant,
    confirm_close: bool,
    confirm_copy: bool,
    closing: bool,
}

impl Settings {
    fn open(mut snapshot: Snapshot, session: Option<PathBuf>) -> Result<Self> {
        let owner = if let Some(dir) = &session {
            let file = io(File::options()
                .read(true)
                .write(true)
                .open(dir.join("owner")))?;
            if !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                return Err("The originating session has ended.".into());
            }
            Some(file)
        } else {
            None
        };
        let source = Document::open(
            snapshot.path.as_deref(),
            snapshot.explicit,
            snapshot.native_tabs,
        )?;
        let (doc, raw, error) = match source.original.raw_toml.parse::<DocumentMut>() {
            Ok(doc) => (doc, None, None),
            Err(e) => (
                DocumentMut::new(),
                Some(source.original.raw_toml.clone()),
                Some(e.to_string()),
            ),
        };
        if let Ok(parsed) = validate(&source.original.raw_toml, &snapshot) {
            for id in &parsed.active_config().persistent_workspaces {
                if !snapshot.workspaces.iter().any(|w| w == id.as_str()) {
                    snapshot.workspaces.push(id.as_str().to_owned());
                }
            }
        }
        let page = if raw.is_some() {
            snapshot.quick = None;
            "Edit TOML"
        } else {
            "General"
        };
        Ok(Self {
            snapshot,
            session,
            owner,
            source,
            doc,
            raw,
            page,
            search: String::new(),
            preferences: preferences::Preferences::default(),
            rules: rules::Rules::default(),
            shortcuts: shortcuts::Shortcuts::default(),
            message: String::new(),
            error,
            pending: None,
            poll: Instant::now(),
            confirm_close: false,
            confirm_copy: false,
            closing: false,
        })
    }

    fn text(&self) -> String {
        self.raw.clone().unwrap_or_else(|| self.doc.to_string())
    }
    fn dirty(&self) -> bool {
        self.text() != self.source.original.raw_toml
    }

    fn navigate(&mut self, page: &'static str) {
        if let Some(text) = &self.raw {
            match text.parse::<DocumentMut>() {
                Ok(doc) => self.doc = doc,
                Err(e) => {
                    self.error = Some(e.to_string());
                    return;
                }
            }
            self.raw = None;
        }
        if page == "Edit TOML" {
            self.raw = Some(self.doc.to_string());
        }
        if page != "All settings" {
            self.search.clear();
        }
        self.page = page;
    }

    fn save(&mut self, copy: bool) -> Result<()> {
        let mut text = self.text();
        let mut doc = text.parse::<DocumentMut>().map_err(|e| e.to_string())?;
        let mut parsed = validate(&text, &self.snapshot)?;
        let legacy = self.source.is_legacy();
        // Even ordinary controls can introduce AeroGrid-specific syntax, e.g.
        // a shortcut under os.linux. Never edit a shared legacy file in place.
        if legacy && !copy {
            self.confirm_copy = true;
            return Ok(());
        }
        if parsed.active_config().version == aero_config::ConfigVersion::V1
            && preferences::migrate_v1_to_v2(&mut doc, &parsed, &parse_options(&self.snapshot))
        {
            text = doc.to_string();
            parsed = validate(&text, &self.snapshot)?;
        }
        let path = if legacy && copy {
            self.source.copy_to_native(&text)?
        } else {
            self.source.persist_validated(&text)?;
            self.source.file.clone()
        };
        let written = Document::open(
            Some(&path),
            self.snapshot.explicit,
            self.snapshot.native_tabs,
        )?;
        if written.original.raw_toml != text {
            return Err(
                "Another editor changed the file after saving. Review the file before retrying."
                    .into(),
            );
        }
        self.snapshot.path = Some(path);
        self.doc = doc;
        if self.raw.is_some() {
            self.raw = Some(text);
        }
        self.source = written;
        self.error = None;
        self.message = "Saved".into();
        for id in &parsed.active_config().persistent_workspaces {
            if !self.snapshot.workspaces.iter().any(|w| w == id.as_str()) {
                self.snapshot.workspaces.push(id.as_str().to_owned());
            }
        }
        if let Some(dir) = &self.session {
            let _ = fs::remove_file(dir.join("accepted"));
            fs::write(dir.join("reload"), [])
                .map_err(|e| format!("Saved, but could not request reload: {e}"))?;
            self.pending = Some((self.source.original.content_hash, Instant::now()));
            self.message = "Saved · Reloading…".into();
        } else {
            self.message = "Saved · Use Reload Config in AeroGrid".into();
        }
        if !parsed.warnings.is_empty() {
            self.error = Some(
                parsed
                    .warnings
                    .iter()
                    .map(aero_config::ConfigDiagnostic::format_upstream)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        Ok(())
    }

    fn try_save(&mut self, copy: bool) {
        if let Err(e) = self.save(copy) {
            self.error = Some(e);
        }
    }

    fn upgrade_v1(&mut self) {
        match validate(&self.doc.to_string(), &self.snapshot) {
            Ok(parsed) => {
                preferences::migrate_v1_to_v2(
                    &mut self.doc,
                    &parsed,
                    &parse_options(&self.snapshot),
                );
                self.error = None;
            }
            Err(err) => self.error = Some(err),
        }
    }

    fn resize(&self, ctx: &egui::Context) {
        let quick = self.snapshot.quick.is_some();
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(minimum(quick)));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size(quick)));
        ctx.send_viewport_cmd(ViewportCommand::Title(title(quick).to_owned()));
    }

    fn poll_session(&mut self, ctx: &egui::Context) {
        let Some(dir) = &self.session else { return };
        ctx.request_repaint_after(Duration::from_millis(200));
        if self.poll.elapsed() < Duration::from_millis(150) {
            return;
        }
        self.poll = Instant::now();
        if self
            .owner
            .as_ref()
            .is_some_and(|f| !matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)))
        {
            if self.dirty() {
                self.error = Some("AeroGrid closed. Review your changes before saving.".into());
                self.session = None;
                self.pending = None;
            } else {
                self.closing = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            return;
        }
        if let Some((expected, since)) = self.pending {
            if fs::read(dir.join("accepted")).is_ok_and(|b| b == expected) {
                self.pending = None;
                self.message = "Saved & reloaded".into();
            } else if since.elapsed() > Duration::from_secs(5) {
                self.message = "Saved · Reload unconfirmed".into();
                self.pending = None;
                self.error=Some("AeroGrid has not confirmed this revision. If paused, enable it and choose Reload Config.".into());
            }
        }
        if dir.join("selection").is_file() {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            match read_selection(dir) {
                Ok(next) if !self.dirty() && !self.confirm_copy => {
                    let was_quick = self.snapshot.quick.is_some();
                    if next.quick.is_none() && !was_quick && next.path == self.snapshot.path {
                        self.snapshot = next;
                    } else {
                        match Self::open(next, self.session.clone()) {
                            Ok(mut editor) => {
                                editor.pending = self.pending;
                                *self = editor;
                                if self.snapshot.quick.is_some() != was_quick {
                                    self.resize(ctx);
                                }
                            }
                            Err(e) => self.error = Some(e),
                        }
                    }
                }
                Ok(_) => {
                    self.error = Some(
                        "Save or revert this draft before opening another app’s preferences."
                            .into(),
                    );
                }
                Err(e) => self.error = Some(e),
            }
        }
    }

    fn revert(&mut self) {
        match Self::open(self.snapshot.clone(), self.session.clone()) {
            Ok(mut fresh) => {
                if fresh.raw.is_none() {
                    fresh.navigate(self.page);
                }
                *self = fresh;
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn bottom(&mut self, ctx: &egui::Context, quick: bool) {
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .fill(design::footer(ctx))
                    .inner_margin(egui::Margin::symmetric(21, 14)),
            )
            .show(ctx, |ui| {
                if let Some(error) = &self.error {
                    let mut close = false;
                    ui.horizontal_top(|ui| {
                        close = ui.small_button("Dismiss").clicked();
                        egui::ScrollArea::vertical()
                            .max_height(94.)
                            .id_salt("errors")
                            .show(ui, |ui| {
                                ui.colored_label(ui.visuals().error_fg_color, error);
                            });
                    });
                    if close {
                        self.error = None;
                    }
                }
                let dirty = self.dirty();
                ui.horizontal(|ui| {
                    if !quick {
                        let path = self.source.file.display().to_string();
                        let (rect, _) =
                            ui.allocate_exact_size(vec2(15., 32.), egui::Sense::hover());
                        design::icon(ui, "File", rect.center(), design::muted(ui));
                        let short =
                            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                                .and_then(|home| self.source.file.strip_prefix(home).ok())
                                .map_or_else(
                                    || path.clone(),
                                    |name| format!("~/{}", name.display()),
                                );
                        ui.allocate_ui(vec2(ui.available_width() * 0.31, 32.), |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(short).color(design::muted(ui)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&path);
                        });
                    }
                    if dirty {
                        ui.colored_label(design::accent(ui), "Unsaved changes");
                    } else if !self.message.is_empty() {
                        ui.colored_label(design::muted(ui), &self.message);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !quick || dirty {
                            let caption = if self.session.is_some() {
                                "Save & Reload"
                            } else {
                                "Save"
                            };
                            let save =
                                egui::Button::new(design::bold(caption, 13.).color(if dirty {
                                    egui::Color32::WHITE
                                } else {
                                    ui.visuals().text_color()
                                }))
                                .min_size(vec2(119., 34.))
                                .corner_radius(8)
                                .fill(if dirty {
                                    egui::Color32::from_rgb(188, 67, 4)
                                } else {
                                    design::border(ui)
                                })
                                .stroke(egui::Stroke::NONE);
                            if ui.add_enabled(dirty, save).clicked() {
                                self.try_save(false);
                            }
                            if ui
                                .add_enabled(
                                    dirty,
                                    egui::Button::new(design::bold("Revert", 13.)).frame(false),
                                )
                                .clicked()
                            {
                                self.revert();
                            }
                        }
                    });
                });
            });
    }
    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("navigation")
            .exact_width(if ctx.screen_rect().width() < 860. {
                194.
            } else {
                224.
            })
            .resizable(false)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .fill(design::rail(ctx))
                    .inner_margin(15),
            )
            .show(ctx, |ui| {
                ui.add_space(12.);
                ui.horizontal(|ui| {
                    ui.add_space(4.);
                    let (rect, _) = ui.allocate_exact_size(vec2(34., 34.), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 7, egui::Color32::from_rgb(37, 32, 29));
                    for (x, y, w, h, color) in [
                        (5., 5., 13., 24., egui::Color32::from_rgb(247, 112, 24)),
                        (20., 5., 9., 11., egui::Color32::from_gray(94)),
                        (20., 18., 9., 11., egui::Color32::from_gray(79)),
                    ] {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(rect.min + vec2(x, y), vec2(w, h)),
                            2,
                            color,
                        );
                    }
                    ui.label(design::bold("AeroGrid", 18.));
                });
                ui.add_space(11.);
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .margin(egui::Margin {
                            left: 30,
                            right: 7,
                            top: 9,
                            bottom: 9,
                        })
                        .hint_text(egui::RichText::new("Search settings").color(design::muted(ui)))
                        .desired_width(f32::INFINITY),
                );
                design::icon(
                    ui,
                    "Search",
                    search.rect.left_center() - vec2(15., 0.),
                    design::muted(ui),
                );
                if search.changed() {
                    self.navigate("All settings");
                }
                ui.add_space(11.);
                ui.spacing_mut().item_spacing.y = 3.;
                egui::ScrollArea::vertical()
                    .id_salt("categories")
                    .show(ui, |ui| {
                        let count = rules::count(&self.doc);
                        for (i, &page) in PAGES.iter().enumerate() {
                            if i == 4 || i == 7 {
                                ui.add_space(8.);
                                ui.separator();
                                ui.add_space(8.);
                            }
                            if design::navigation(ui, page, self.page == page, count).clicked() {
                                self.navigate(page);
                            }
                        }
                    });
            });
    }
    fn panel(&mut self, ctx: &egui::Context, quick: bool) {
        let frame =
            egui::Frame::central_panel(&ctx.style()).inner_margin(if quick { 15 } else { 30 });
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            if !quick {
                ui.heading(design::bold(self.page, 23.));
                ui.add_space(15.);
            }
            let scope = &[];
            let profile = self.snapshot.profile;
            let scroll = egui::ScrollArea::vertical()
                .id_salt((self.page, quick))
                .auto_shrink([false, false]);
            scroll.show(ui, |ui| {
                if quick || self.page == "App rules" {
                    self.rules.ui(
                        ui,
                        &mut self.doc,
                        &self.snapshot,
                        scope,
                        self.snapshot.quick.as_deref(),
                    );
                    if self.rules.quick_changed {
                        self.try_save(false);
                    }
                    if self.rules.manage {
                        self.snapshot.quick = None;
                        self.navigate("App rules");
                        self.resize(ctx);
                    }
                } else if let Some(raw) = &mut self.raw {
                    ui.label("Edit the full configuration, including custom callbacks.");
                    ui.add(
                        egui::TextEdit::multiline(raw)
                            .code_editor()
                            .desired_width(f32::INFINITY)
                            .desired_rows(25),
                    );
                } else if self.page == "Shortcuts" {
                    let before = self.doc.clone();
                    self.shortcuts.ui(ui, &mut self.doc, scope, profile);
                    if before.to_string() != self.doc.to_string() {
                        shared::reconcile(&before, &mut self.doc);
                    }
                } else {
                    // Display what the current desktop actually uses. Copy only
                    // explicit edits back so navigation never flattens overrides.
                    let before = shared::active(&self.doc, profile);
                    let mut edited = before.clone();
                    self.preferences
                        .ui(ui, &mut edited, scope, self.page, &self.search, profile);
                    if before.to_string() != edited.to_string() {
                        shared::commit(&before, &edited, &mut self.doc);
                    }
                    if self.preferences.upgrade_requested {
                        self.preferences.upgrade_requested = false;
                        self.upgrade_v1();
                    }
                    if let Some(page) = self.preferences.requested_page.take() {
                        self.navigate(page);
                    }
                }
            });
        });
    }
}

#[cfg(test)]
mod tests;

impl eframe::App for Settings {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_session(ctx);
        if !self.closing && ctx.input(|i| i.viewport().close_requested()) && self.dirty() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
        let quick = self.snapshot.quick.is_some();
        if !quick || self.error.is_some() || self.dirty() || !self.message.is_empty() {
            self.bottom(ctx, quick);
        }
        if !quick {
            self.sidebar(ctx);
        }
        self.panel(ctx, quick);
        if self.confirm_close || self.confirm_copy {
            egui::Modal::new("settings-confirm".into()).show(ctx,|ui|{
                ui.set_max_width(if quick{275.}else{410.});
                if self.confirm_close{
                    ui.strong("Discard unsaved changes?");
                    ui.horizontal(|ui|{
                        if ui.button("Keep editing").clicked(){self.confirm_close=false;}
                        if ui.button("Discard").clicked(){self.closing=true;ctx.send_viewport_cmd(ViewportCommand::Close)}
                    });
                }else{
                    ui.strong("Create an AeroGrid configuration?");
                    ui.label("Save a new .aerogrid.toml in your home folder and keep your AeroSpace file intact.");
                    ui.horizontal(|ui|{
                        if ui.button("Cancel").clicked(){self.confirm_copy=false;}
                        if ui.button("Create copy").clicked(){self.confirm_copy=false;self.try_save(true)}
                    });
                }
            });
        }
    }
}
