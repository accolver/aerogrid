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
    "Edit TOML",
];

const AUTOSAVE_GUI_DEBOUNCE: Duration = Duration::from_millis(350);
const AUTOSAVE_RAW_DEBOUNCE: Duration = Duration::from_millis(800);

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

fn daemon_config() -> Result<Option<aero_ipc::client::IpcClientConfig>> {
    use aero_ipc::client::IpcClientConfig;
    #[cfg(unix)]
    let (endpoint, has_token) = {
        let path = io(aero_ipc::unix_sec::resolve_default_socket_path())?;
        if !path.exists() {
            return Ok(None);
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
    Ok(Some(cfg))
}

fn activate_running_daemon() -> Result<bool> {
    use aero_ipc::client::{IpcClient, IpcClientError};
    let Some(cfg) = daemon_config()? else {
        return Ok(false);
    };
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

const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/aerogrid-icon.png");

fn app_icon() -> Option<egui::IconData> {
    eframe::icon_data::from_png_bytes(APP_ICON_PNG).ok()
}

#[cfg(target_os = "linux")]
fn linux_xdg_data_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            return Some(path);
        }
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".local/share"))
}

#[cfg(target_os = "linux")]
fn desktop_exec_escape(exe: &str) -> String {
    let needs_quotes = exe
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '`' | '$' | '\'' | ';' | '&' | '|'));
    if !needs_quotes {
        return exe.to_owned();
    }
    let mut out = String::with_capacity(exe.len() + 2);
    out.push('"');
    for ch in exe.chars() {
        if matches!(ch, '"' | '\\' | '`' | '$') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

#[cfg(target_os = "linux")]
fn write_file_if_absent(path: &Path, bytes: &[u8]) -> bool {
    if fs::symlink_metadata(path).is_ok() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    else {
        return false;
    };
    if std::io::Write::write_all(&mut file, bytes).is_err() {
        let _ = fs::remove_file(path);
        return false;
    }
    true
}

#[cfg(target_os = "linux")]
fn ensure_linux_desktop_integration_in(data_home: &Path, exe: Option<&Path>) -> bool {
    let mut changed = false;
    let icon_path = data_home.join("icons/hicolor/256x256/apps/aerogrid.png");
    if write_file_if_absent(&icon_path, APP_ICON_PNG) {
        changed = true;
    }

    let desktop_path = data_home.join("applications/org.aerogrid.Settings.desktop");
    let system_installed = std::env::var_os("XDG_DATA_DIRS")
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/local/share:/usr/share"))
        .to_str()
        .is_some_and(|dirs| {
            dirs.split(':').filter(|d| !d.is_empty()).any(|dir| {
                Path::new(dir)
                    .join("applications/org.aerogrid.Settings.desktop")
                    .is_file()
            })
        });
    if !system_installed && fs::symlink_metadata(&desktop_path).is_err() {
        let exec = exe
            .and_then(Path::to_str)
            .filter(|s| !s.is_empty() && !s.contains('\n') && !s.contains('\r'))
            .map_or_else(|| "aerogrid-settings".to_owned(), desktop_exec_escape);
        let icon_value = icon_path
            .to_str()
            .filter(|s| !s.is_empty() && !s.contains('\n') && !s.contains('\r'))
            .unwrap_or("aerogrid");
        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=AeroGrid Settings\n\
             Comment=Configure AeroGrid layouts, shortcuts and window rules\n\
             Exec={exec}\n\
             Icon={icon_value}\n\
             StartupWMClass=org.aerogrid.Settings\n\
             Terminal=false\n\
             Categories=Settings;DesktopSettings;\n\
             Keywords=tiling;workspaces;window manager;\n"
        );
        if write_file_if_absent(&desktop_path, entry.as_bytes()) {
            changed = true;
        }
    }
    changed
}

#[cfg(target_os = "linux")]
fn ensure_linux_desktop_integration() {
    use std::process::{Command, Stdio};

    let Some(data_home) = linux_xdg_data_home() else {
        return;
    };
    let exe = std::env::current_exe().ok();
    if ensure_linux_desktop_integration_in(&data_home, exe.as_deref()) {
        let hicolor = data_home.join("icons/hicolor");
        let apps = data_home.join("applications");
        let _ = Command::new("gtk-update-icon-cache")
            .args(["-f", "-t"])
            .arg(&hicolor)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let _ = Command::new("update-desktop-database")
            .arg(&apps)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let _ = Command::new("kbuildsycoca6")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn run(dir: Option<PathBuf>, explicit: Option<&Path>) -> Result<()> {
    if dir.is_none() && explicit.is_none() && activate_running_daemon()? {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    ensure_linux_desktop_integration();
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
            monitors: Vec::new(),
            focus_app: None,
            open_app_rules: false,
        }
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id("org.aerogrid.Settings")
        .with_inner_size(vec2(955., 706.))
        .with_min_inner_size(vec2(780., 510.))
        .with_active(true);
    if let Some(icon) = app_icon() {
        viewport = viewport.with_icon(icon);
    }
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    {
        options.event_loop_builder = Some(Box::new(|builder| {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            builder
                .with_activation_policy(ActivationPolicy::Regular)
                .with_activate_ignoring_other_apps(true);
        }));
    }
    eframe::run_native(
        "AeroGrid Settings",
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
        merge_defaults: aero_daemon::should_merge_defaults_for_disk_path(snapshot.path.as_deref()),
    }
}

fn validate_with_options(raw: &str, opts: &ParseOptions) -> Result<aero_config::ParseConfigResult> {
    let parsed = parse_config_str(raw, opts);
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

fn validate(raw: &str, snapshot: &Snapshot) -> Result<aero_config::ParseConfigResult> {
    validate_with_options(raw, &parse_options(snapshot))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfirmModal {
    Close,
    Copy,
}

#[derive(Default)]
struct AutosaveState {
    last_seen_text: String,
    deadline: Option<Instant>,
    last_failed_text: Option<String>,
    legacy_prompted: bool,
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
    warning: Option<String>,
    pending: Option<([u8; 32], Instant)>,
    poll: Instant,
    external_poll: Instant,
    autosave: AutosaveState,
    recording_active: bool,
    confirm: Option<ConfirmModal>,
    closing: bool,
}

impl Drop for Settings {
    fn drop(&mut self) {
        if self.recording_active
            && let Some(dir) = &self.session
        {
            let _ = fs::remove_file(dir.join("recording"));
        }
    }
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
        let mut rules = rules::Rules::default();
        let page = if raw.is_some() {
            "Edit TOML"
        } else if let Some(app_id) = snapshot.focus_app.clone() {
            rules.focus(app_id);
            "App rules"
        } else if snapshot.open_app_rules {
            "App rules"
        } else {
            "General"
        };
        let last_seen_text = raw.clone().unwrap_or_else(|| doc.to_string());
        let now = Instant::now();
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
            rules,
            shortcuts: shortcuts::Shortcuts::default(),
            message: String::new(),
            error,
            warning: None,
            pending: None,
            poll: now,
            external_poll: now,
            autosave: AutosaveState {
                last_seen_text,
                ..AutosaveState::default()
            },
            recording_active: false,
            confirm: None,
            closing: false,
        })
    }

    fn is_confirm_copy(&self) -> bool {
        self.confirm == Some(ConfirmModal::Copy)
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
        if page != "App rules" {
            self.rules.reset_apps();
        }
        if page != "Shortcuts" {
            self.shortcuts.stop_recording();
        }
        self.search.clear();
        self.page = page;
    }

    fn tick_autosave(&mut self, now: Instant) -> Option<Duration> {
        let text = self.text();
        if !self.dirty() {
            self.autosave.deadline = None;
            self.autosave.last_seen_text = text;
            self.autosave.last_failed_text = None;
            return None;
        }
        if self.is_confirm_copy()
            || self.autosave.legacy_prompted
            || self.autosave.last_failed_text.as_deref() == Some(text.as_str())
        {
            self.autosave.deadline = None;
            return None;
        }
        if text != self.autosave.last_seen_text {
            self.autosave.last_seen_text = text;
            let debounce = if self.raw.is_some() {
                AUTOSAVE_RAW_DEBOUNCE
            } else {
                AUTOSAVE_GUI_DEBOUNCE
            };
            self.autosave.deadline = Some(now + debounce);
        }
        let deadline = self.autosave.deadline?;
        if now >= deadline {
            self.autosave.deadline = None;
            self.try_save(false);
            if self.error.is_some() && self.dirty() {
                self.autosave.last_failed_text = Some(self.text());
            } else if !self.dirty() {
                self.autosave.last_seen_text = self.text();
                self.autosave.last_failed_text = None;
            }
            None
        } else {
            Some(deadline.saturating_duration_since(now))
        }
    }

    fn flush_autosave(&mut self) {
        let text = self.text();
        if self.dirty()
            && !self.source.is_legacy()
            && !self.is_confirm_copy()
            && self.autosave.last_failed_text.as_deref() != Some(text.as_str())
        {
            self.autosave.deadline = None;
            self.try_save(false);
            if self.error.is_some() && self.dirty() {
                self.autosave.last_failed_text = Some(self.text());
            } else if !self.dirty() {
                self.autosave.last_seen_text = self.text();
                self.autosave.last_failed_text = None;
            }
        }
    }

    fn open_external_editor(&mut self) {
        if self.source.original.active_path.is_none() || self.dirty() {
            self.autosave.deadline = None;
            self.autosave.legacy_prompted = false;
            self.autosave.last_failed_text = None;
            self.try_save(false);
            if self.error.is_some() && self.dirty() {
                self.autosave.last_failed_text = Some(self.text());
            }
            if self.is_confirm_copy() || self.dirty() || self.source.original.active_path.is_none()
            {
                return;
            }
        }
        if let Err(e) = aero_daemon::config_file::open_in_external_editor(&self.source.file) {
            self.error = Some(e);
        }
    }

    fn check_external_change(&mut self) {
        if self.dirty() || self.is_confirm_copy() || self.source.original.active_path.is_none() {
            return;
        }
        if self.external_poll.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.external_poll = Instant::now();
        let Ok(bytes) = fs::read(&self.source.file) else {
            return;
        };
        if bytes == self.source.original.raw_toml.as_bytes() {
            return;
        }
        if let Ok(fresh) = Document::open(
            self.snapshot.path.as_deref(),
            self.snapshot.explicit,
            self.snapshot.native_tabs,
        ) {
            match fresh.original.raw_toml.parse::<DocumentMut>() {
                Ok(doc) => {
                    self.doc = doc;
                    if self.raw.is_some() {
                        self.raw = Some(fresh.original.raw_toml.clone());
                    }
                    self.error = None;
                    self.warning = None;
                }
                Err(e) => {
                    self.raw = Some(fresh.original.raw_toml.clone());
                    self.page = "Edit TOML";
                    self.error = Some(e.to_string());
                    self.warning = None;
                }
            }
            self.autosave
                .last_seen_text
                .clone_from(&fresh.original.raw_toml);
            self.source = fresh;
            self.message = "Reloaded from disk".into();
        }
    }

    fn sync_recording_signal(&mut self, focused: bool) {
        if (!focused || self.page != "Shortcuts" || !self.search.trim().is_empty())
            && self.shortcuts.is_recording()
        {
            self.shortcuts.stop_recording();
        }
        let active = self.page == "Shortcuts"
            && self.search.trim().is_empty()
            && self.shortcuts.is_recording()
            && focused;
        if active != self.recording_active {
            self.recording_active = active;
            if let Some(dir) = &self.session {
                let signal = dir.join("recording");
                if active {
                    let _ = fs::write(signal, []);
                } else {
                    let _ = fs::remove_file(signal);
                }
            }
        }
    }

    fn save(&mut self, copy: bool) -> Result<()> {
        let mut text = self.text();
        let mut doc = text.parse::<DocumentMut>().map_err(|e| e.to_string())?;
        let legacy = self.source.is_legacy();
        // When creating a brand-new native `~/.aerogrid.toml` (`active_path.is_none()`),
        // validate against destination merged-defaults semantics from the start.
        let mut opts = parse_options(&self.snapshot);
        if self.source.original.active_path.is_none() {
            opts.merge_defaults = true;
        }
        let mut parsed = validate_with_options(&text, &opts)?;
        // Even ordinary controls can introduce AeroGrid-specific syntax, e.g.
        // a shortcut under os.linux. Never edit a shared legacy file in place.
        if legacy && !copy {
            self.confirm = Some(ConfirmModal::Copy);
            return Ok(());
        }
        if parsed.active_config().version == aero_config::ConfigVersion::V1
            && preferences::migrate_v1_to_v2(&mut doc, &parsed, &opts)
        {
            text = doc.to_string();
            parsed = validate_with_options(&text, &opts)?;
        }
        if legacy && copy {
            let mut dest_opts = opts;
            dest_opts.merge_defaults = true;
            parsed = validate_with_options(&text, &dest_opts)?;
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
        self.autosave
            .last_seen_text
            .clone_from(&written.original.raw_toml);
        self.autosave.last_failed_text = None;
        self.autosave.legacy_prompted = false;
        self.source = written;
        self.error = None;
        self.warning = None;
        self.message = "Saved".into();
        for id in &parsed.active_config().persistent_workspaces {
            if !self.snapshot.workspaces.iter().any(|w| w == id.as_str()) {
                self.snapshot.workspaces.push(id.as_str().to_owned());
            }
        }
        if let Some(dir) = &self.session {
            fs::write(dir.join("reload"), [])
                .map_err(|e| format!("Saved, but could not request reload: {e}"))?;
            self.pending = Some((self.source.original.content_hash, Instant::now()));
            self.message = "Saved · Reloading…".into();
        } else {
            self.message = "Saved · Run aerogrid reload-config".into();
        }
        let active_warnings: Vec<String> = parsed
            .warnings
            .iter()
            .filter(|w| w.profile.is_none() || w.profile == Some(self.snapshot.profile))
            .map(aero_config::ConfigDiagnostic::format_upstream)
            .collect();
        if !active_warnings.is_empty() {
            self.warning = Some(active_warnings.join("\n"));
        }
        Ok(())
    }

    fn try_save(&mut self, copy: bool) {
        if let Err(e) = self.save(copy) {
            self.warning = None;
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
                self.warning = None;
            }
            Err(err) => {
                self.warning = None;
                self.error = Some(err);
            }
        }
    }

    fn poll_session(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.session.clone() else {
            return;
        };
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
                self.rules.reset_apps();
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
                self.error = Some("AeroGrid has not confirmed this revision. If paused, enable it or run `aerogrid reload-config`.".into());
            }
        }
        if dir.join("selection").is_file() {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            self.flush_autosave();
            match read_selection(&dir) {
                Ok(next) if !self.dirty() && !self.is_confirm_copy() => {
                    if next.path == self.snapshot.path {
                        let focus_app = next.focus_app.clone();
                        let open_app_rules = next.open_app_rules;
                        let monitors = std::mem::take(&mut self.snapshot.monitors);
                        self.rules.reset_apps();
                        self.snapshot = next;
                        self.snapshot.monitors = monitors;
                        if let Some(app_id) = focus_app {
                            self.navigate("App rules");
                            self.rules.focus(app_id);
                        } else if open_app_rules {
                            self.navigate("App rules");
                        }
                    } else {
                        match Self::open(next, self.session.clone()) {
                            Ok(mut editor) => {
                                editor.pending = self.pending;
                                *self = editor;
                            }
                            Err(e) => self.error = Some(e),
                        }
                    }
                }
                Ok(_) => {
                    self.error = Some(
                        "Save or revert this draft before switching to another settings view."
                            .into(),
                    );
                }
                Err(e) => self.error = Some(e),
            }
        }
        // A topology refresh must never activate the editor or replace a draft.
        let reading = dir.join("reading-monitors");
        // A newer atomic snapshot supersedes a previously failed read.
        if (fs::rename(dir.join("monitors"), &reading).is_ok() || reading.exists())
            && let Ok(bytes) = fs::read(&reading)
            && let Ok(monitors) = serde_json::from_slice(&bytes)
        {
            self.snapshot.monitors = monitors;
            let _ = fs::remove_file(reading);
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

    fn status_banner(ui: &mut egui::Ui, slot: &mut Option<String>, id: &str, color: egui::Color32) {
        let Some(text) = slot.as_deref() else {
            return;
        };
        let mut close = false;
        ui.horizontal_top(|ui| {
            close = ui.small_button("Dismiss").clicked();
            egui::ScrollArea::vertical()
                .max_height(94.)
                .auto_shrink([false, true])
                .id_salt(id)
                .show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).color(color)).wrap());
                });
        });
        if close {
            *slot = None;
        }
    }

    fn bottom(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .fill(design::footer(ctx))
                    .inner_margin(egui::Margin::symmetric(21, 14)),
            )
            .show(ctx, |ui| {
                let error_color = ui.visuals().error_fg_color;
                let warn_color = ui.visuals().warn_fg_color;
                Self::status_banner(ui, &mut self.error, "errors", error_color);
                Self::status_banner(ui, &mut self.warning, "warnings", warn_color);
                let text = self.text();
                let dirty = text != self.source.original.raw_toml;
                let needs_manual_save =
                    dirty && (self.source.is_legacy() || self.autosave.last_failed_text.is_some());
                let autosave_blocked = self.source.is_legacy()
                    || self.is_confirm_copy()
                    || self.autosave.legacy_prompted
                    || self.autosave.last_failed_text.as_deref() == Some(text.as_str());
                ui.horizontal(|ui| {
                    let path = self.source.file.display().to_string();
                    let (rect, _) = ui.allocate_exact_size(vec2(15., 32.), egui::Sense::hover());
                    design::icon(ui, "File", rect.center(), design::muted(ui));
                    let short =
                        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                            .and_then(|home| self.source.file.strip_prefix(home).ok())
                            .map_or_else(|| path.clone(), |name| format!("~/{}", name.display()));
                    ui.allocate_ui(vec2(ui.available_width() * 0.31, 32.), |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(short).color(design::muted(ui)))
                                .truncate(),
                        )
                        .on_hover_text(&path);
                    });
                    if dirty {
                        if autosave_blocked {
                            ui.colored_label(design::accent(ui), "Unsaved changes");
                        } else {
                            ui.colored_label(design::muted(ui), "Saving…");
                        }
                    } else if !self.message.is_empty() {
                        ui.colored_label(design::muted(ui), &self.message);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if needs_manual_save {
                            let caption = if self.session.is_some() {
                                "Save & Reload"
                            } else {
                                "Save"
                            };
                            let save = egui::Button::new(
                                design::bold(caption, 13.).color(egui::Color32::WHITE),
                            )
                            .min_size(vec2(119., 34.))
                            .corner_radius(8)
                            .fill(egui::Color32::from_rgb(188, 67, 4))
                            .stroke(egui::Stroke::NONE);
                            if ui.add(save).clicked() {
                                self.autosave.legacy_prompted = false;
                                self.autosave.last_failed_text = None;
                                self.autosave.deadline = None;
                                self.try_save(false);
                                if self.error.is_some() && self.dirty() {
                                    self.autosave.last_failed_text = Some(self.text());
                                }
                            }
                        }
                        if dirty
                            && ui
                                .add(egui::Button::new(design::bold("Revert", 13.)).frame(false))
                                .clicked()
                        {
                            self.revert();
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
                    if !self.search.trim().is_empty() {
                        if let Some(raw_text) = &self.raw {
                            match raw_text.parse::<DocumentMut>() {
                                Ok(doc) => {
                                    self.doc = doc;
                                    self.raw = None;
                                    self.error = None;
                                }
                                Err(e) => {
                                    self.error = Some(e.to_string());
                                }
                            }
                        }
                    } else if self.page == "Edit TOML" && self.raw.is_none() {
                        self.raw = Some(self.doc.to_string());
                    }
                }
                ui.add_space(11.);
                ui.spacing_mut().item_spacing.y = 3.;
                let searching = !self.search.trim().is_empty() && self.raw.is_none();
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
                            let selected = !searching && self.page == page;
                            if design::navigation(ui, page, selected, count).clicked() {
                                self.navigate(page);
                            }
                        }
                    });
            });
    }
    fn render_preferences(&mut self, ui: &mut egui::Ui, page: &str, query: &str) {
        let profile = self.snapshot.profile;
        // Display what the current desktop actually uses. Copy only
        // explicit edits back so navigation never flattens overrides.
        let before =
            shared::active_with_defaults(&self.doc, profile, self.source.original.merge_defaults);
        let mut edited = before.clone();
        self.preferences.ui(
            ui,
            &mut edited,
            &self.snapshot.workspaces,
            page,
            query,
            profile,
            &self.snapshot.monitors,
            self.source.original.merge_defaults,
        );
        if before.to_string() != edited.to_string() {
            shared::commit(&before, &edited, &mut self.doc);
        }
        if self.preferences.upgrade_requested {
            self.preferences.upgrade_requested = false;
            self.upgrade_v1();
        }
        if let Some(target) = self.preferences.requested_page.take() {
            self.navigate(target);
        }
    }

    fn panel(&mut self, ctx: &egui::Context) {
        let frame = egui::Frame::central_panel(&ctx.style()).inner_margin(30);
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            let searching = !self.search.trim().is_empty() && self.raw.is_none();
            if searching {
                ui.horizontal(|ui| {
                    ui.heading(design::bold("Search results", 23.));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Clear search").clicked() {
                            self.search.clear();
                            if self.page == "Edit TOML" && self.raw.is_none() {
                                self.raw = Some(self.doc.to_string());
                            }
                        }
                    });
                });
            } else {
                ui.heading(design::bold(self.page, 23.));
            }
            ui.add_space(15.);
            let profile = self.snapshot.profile;
            let scroll = egui::ScrollArea::vertical()
                .id_salt((self.page, searching))
                .auto_shrink([false, false]);
            scroll.show(ui, |ui| {
                if searching {
                    let query = self.search.clone();
                    self.render_preferences(ui, "Search", &query);
                } else if self.page == "App rules" {
                    if self.rules.ui(
                        ui,
                        &mut self.doc,
                        &mut self.snapshot,
                        self.session.is_some(),
                        self.source.original.merge_defaults,
                    ) {
                        self.navigate("Edit TOML");
                    }
                } else if self.raw.is_some() {
                    let mut open_external = false;
                    ui.horizontal(|ui| {
                        ui.label("Edit the full configuration, including custom callbacks.");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Open in External Editor").clicked() {
                                open_external = true;
                            }
                        });
                    });
                    ui.add_space(8.);
                    if let Some(raw) = &mut self.raw {
                        ui.add(
                            egui::TextEdit::multiline(raw)
                                .code_editor()
                                .desired_width(f32::INFINITY)
                                .desired_rows(25),
                        );
                    }
                    if open_external {
                        self.open_external_editor();
                    }
                } else if self.page == "Shortcuts" {
                    let before = self.doc.clone();
                    self.shortcuts.ui(
                        ui,
                        &mut self.doc,
                        &[],
                        profile,
                        self.source.original.merge_defaults,
                    );
                    if before.to_string() != self.doc.to_string() {
                        shared::reconcile(&before, &mut self.doc);
                    }
                } else {
                    self.render_preferences(ui, self.page, "");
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
        self.check_external_change();
        if !self.closing && ctx.input(|i| i.viewport().close_requested()) && self.dirty() {
            self.flush_autosave();
            if self.dirty() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.confirm = Some(ConfirmModal::Close);
            }
        }
        self.bottom(ctx);
        self.sidebar(ctx);
        self.panel(ctx);
        let focused = ctx.input(|i| i.viewport().focused != Some(false));
        self.sync_recording_signal(focused);
        if let Some(remaining) = self.tick_autosave(Instant::now()) {
            ctx.request_repaint_after(remaining);
        }
        if let Some(modal) = self.confirm {
            egui::Modal::new("settings-confirm".into()).show(ctx, |ui| {
                ui.set_max_width(410.);
                match modal {
                    ConfirmModal::Close => {
                        ui.strong("Discard unsaved changes?");
                        ui.horizontal(|ui| {
                            if ui.button("Keep editing").clicked() {
                                self.confirm = None;
                            }
                            if ui.button("Discard").clicked() {
                                self.closing = true;
                                ctx.send_viewport_cmd(ViewportCommand::Close);
                            }
                        });
                    }
                    ConfirmModal::Copy => {
                        ui.strong("Create an AeroGrid configuration?");
                        ui.label("Save a new .aerogrid.toml in your home folder and keep your AeroSpace file intact.");
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                self.confirm = None;
                                self.autosave.legacy_prompted = true;
                                self.autosave.deadline = None;
                            }
                            if ui.button("Create copy").clicked() {
                                self.confirm = None;
                                self.autosave.legacy_prompted = false;
                                self.try_save(true);
                            }
                        });
                    }
                }
            });
        }
    }
}
