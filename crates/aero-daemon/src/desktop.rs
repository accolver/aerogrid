//! Local settings helper. The actor hands off owned snapshots and topology changes.
//! No path, app metadata, write request or command crosses the tray bridge.
use aero_config::TargetProfile;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorSnap {
    #[serde(default)]
    pub output_id: Option<String>,
    pub index: usize,
    pub name: String,
    pub is_primary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub profile: TargetProfile,
    pub path: Option<PathBuf>,
    pub explicit: bool,
    pub native_tabs: bool,
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub monitors: Vec<MonitorSnap>,
    pub apps: Vec<AppInfo>,
    #[serde(default, alias = "quick")]
    pub focus_app: Option<String>,
    #[serde(default)]
    pub open_app_rules: bool,
}

/// Official application icon payload returned for the Settings UI (`aero-settings`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppIcon {
    /// 32-bit premultiplied RGBA8888 pixel buffer (`width * height * 4` bytes).
    PremultipliedRgba {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// Validated PNG bytes (IHDR dimensions capped to `1..=1024`).
    Png(Vec<u8>),
}

/// Maximum PNG side length accepted for Settings app icons to block decompression bombs.
pub const MAX_APP_ICON_PNG_SIDE: u32 = 1024;

/// Validates a PNG signature and IHDR dimensions (`1..=max_side` per axis) without decoding.
#[must_use]
pub fn validate_png_dimensions(bytes: &[u8], max_side: u32) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 || width > max_side || height > max_side {
        return None;
    }
    let max_pixels = max_side.checked_mul(max_side)?;
    let pixels = width.checked_mul(height)?;
    (pixels <= max_pixels).then_some((width, height))
}

/// Best-effort lookup of an installed application's official icon (target `size` px square).
///
/// Blocking / UI-main-thread helper strictly for `aero-settings` — NEVER call from the Brain actor.
#[must_use]
pub fn resolve_app_icon(app_id: &str, size: u32) -> Option<AppIcon> {
    #[cfg(target_os = "macos")]
    {
        aero_backend_macos::native::resolve_bundle_icon_rgba(app_id, size).map(
            |(width, height, pixels)| AppIcon::PremultipliedRgba {
                width,
                height,
                pixels,
            },
        )
    }
    #[cfg(target_os = "linux")]
    {
        let _ = size;
        linux_icons::resolve_linux_app_icon(app_id).map(AppIcon::Png)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (app_id, size);
        None
    }
}

#[cfg(target_os = "linux")]
pub fn desktop_app_name(id: &str) -> Option<String> {
    linux_icons::desktop_field(id, &linux_icons::xdg_data_dirs(), "Name")
}

#[cfg(any(target_os = "linux", test))]
mod linux_icons {
    use super::{MAX_APP_ICON_PNG_SIDE, validate_png_dimensions};
    use std::fs;
    use std::io::Read;
    use std::path::{Component, Path, PathBuf};

    const MAX_DESKTOP_BYTES: u64 = 64 * 1024;
    const MAX_PNG_BYTES: u64 = 2 * 1024 * 1024;

    pub(super) fn valid_app_id(app_id: &str) -> bool {
        !app_id.is_empty()
            && app_id.len() <= 256
            && !app_id.contains(['/', '\\', '\0'])
            && !app_id.contains("..")
            && !app_id.chars().any(char::is_control)
    }

    #[cfg(test)]
    pub(super) fn parse_desktop_icon(contents: &str) -> Option<String> {
        parse_field(contents, "Icon")
    }

    fn parse_field(contents: &str, field: &str) -> Option<String> {
        let mut in_entry = false;
        for raw_line in contents
            .strip_prefix('\u{feff}')
            .unwrap_or(contents)
            .lines()
        {
            let line = raw_line.trim_end_matches('\r').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                if in_entry {
                    break;
                }
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_entry {
                continue;
            }
            if let Some((key, value)) = line.split_once('=')
                && key.trim() == field
            {
                let icon = value.trim();
                if !icon.is_empty() && !icon.chars().any(char::is_control) {
                    return Some(icon.to_owned());
                }
            }
        }
        None
    }

    fn read_regular_file_capped(path: &Path, limit: u64) -> Option<Vec<u8>> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "x86",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        ))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            const LINUX_O_NONBLOCK: i32 = 0o4000;
            opts.custom_flags(LINUX_O_NONBLOCK);
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            const MACOS_O_NONBLOCK: i32 = 0x0004;
            opts.custom_flags(MACOS_O_NONBLOCK);
        }
        let file = opts.open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > limit {
            return None;
        }
        let mut buf = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .ok()?;
        (u64::try_from(buf.len()).ok()? <= limit).then_some(buf)
    }

    fn load_valid_png(path: &Path) -> Option<Vec<u8>> {
        let bytes = read_regular_file_capped(path, MAX_PNG_BYTES)?;
        validate_png_dimensions(&bytes, MAX_APP_ICON_PNG_SIDE)?;
        Some(bytes)
    }

    pub(super) fn xdg_data_dirs_from(
        xdg_data_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
        xdg_data_dirs: Option<std::ffi::OsString>,
    ) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let home_abs = home.map(PathBuf::from).filter(|p| p.is_absolute());
        if let Some(home_data) = xdg_data_home.map(PathBuf::from).filter(|p| p.is_absolute()) {
            dirs.push(home_data);
        } else if let Some(ref home_dir) = home_abs {
            dirs.push(home_dir.join(".local/share"));
        }
        if let Some(ref home_dir) = home_abs {
            dirs.push(home_dir.join(".local/share/flatpak/exports/share"));
        }
        let mut added_system_dirs = false;
        if let Some(raw) = xdg_data_dirs {
            for entry in std::env::split_paths(&raw) {
                if entry.is_absolute() {
                    dirs.push(entry);
                    added_system_dirs = true;
                }
            }
        }
        if !added_system_dirs {
            dirs.push(PathBuf::from("/usr/local/share"));
            dirs.push(PathBuf::from("/usr/share"));
        }
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share"));
        dirs
    }

    #[cfg(target_os = "linux")]
    pub(super) fn xdg_data_dirs() -> Vec<PathBuf> {
        xdg_data_dirs_from(
            std::env::var_os("XDG_DATA_HOME"),
            std::env::var_os("HOME"),
            std::env::var_os("XDG_DATA_DIRS"),
        )
    }

    pub(super) fn desktop_field(
        app_id: &str,
        data_dirs: &[PathBuf],
        field: &str,
    ) -> Option<String> {
        if !valid_app_id(app_id) {
            return None;
        }
        let stem = app_id.strip_suffix(".desktop").unwrap_or(app_id);
        let lower = stem.to_ascii_lowercase();
        let mut candidates = vec![format!("{stem}.desktop")];
        if lower != stem {
            candidates.push(format!("{lower}.desktop"));
        }

        for dir in data_dirs {
            let apps_dir = dir.join("applications");
            for file_name in &candidates {
                let path = apps_dir.join(file_name);
                if let Some(raw) = read_regular_file_capped(&path, MAX_DESKTOP_BYTES)
                    && let Ok(text) = String::from_utf8(raw)
                    && let Some(found) = parse_field(&text, field)
                {
                    return Some(found);
                }
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn render_svg(path: &Path) -> Option<Vec<u8>> {
        use resvg::{tiny_skia, usvg};
        let bytes = read_regular_file_capped(path, MAX_PNG_BYTES)?;
        // Parse plain XML only, with no external files or embedded images.
        let mut options = usvg::Options::default();
        options.image_href_resolver.resolve_data = Box::new(|_, _, _| None);
        options.image_href_resolver.resolve_string = Box::new(|_, _| None);
        let tree = usvg::Tree::from_str(std::str::from_utf8(&bytes).ok()?, &options).ok()?;
        let size = tree.size();
        let scale = 64.0 / size.width().max(size.height());
        let mut pixmap = tiny_skia::Pixmap::new(64, 64)?;
        let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(
            (64.0 - size.width() * scale) / 2.0,
            (64.0 - size.height() * scale) / 2.0,
        );
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        pixmap.encode_png().ok()
    }

    pub(super) fn resolve_icon_in_dirs(app_id: &str, data_dirs: &[PathBuf]) -> Option<Vec<u8>> {
        const SIZES: &[&str] = &[
            "64x64",
            "128x128",
            "48x48",
            "256x256",
            "32x32",
            "512x512",
            "1024x1024",
            "24x24",
            "16x16",
        ];
        if !valid_app_id(app_id) {
            return None;
        }
        let stem = app_id.strip_suffix(".desktop").unwrap_or(app_id);
        let icon = desktop_field(app_id, data_dirs, "Icon").unwrap_or_else(|| stem.to_owned());
        let icon_path = Path::new(&icon);
        if icon_path.is_absolute() {
            let has_parent_dir = icon_path
                .components()
                .any(|c| matches!(c, Component::ParentDir));
            let is_png = icon_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("png"));
            return (!has_parent_dir && is_png)
                .then(|| load_valid_png(icon_path))
                .flatten();
        }
        if !valid_app_id(&icon) {
            return None;
        }
        let base = icon
            .strip_suffix(".png")
            .or_else(|| icon.strip_suffix(".svg"))
            .unwrap_or(&icon);
        let file_name = format!("{base}.png");
        for dir in data_dirs {
            for sz in SIZES {
                let path = dir
                    .join("icons/hicolor")
                    .join(sz)
                    .join("apps")
                    .join(&file_name);
                if let Some(png) = load_valid_png(&path) {
                    return Some(png);
                }
            }
            #[cfg(target_os = "linux")]
            for folder in [
                "hicolor/scalable/apps",
                "breeze/apps/64",
                "breeze/apps/48",
                "Adwaita/scalable/apps",
            ] {
                if let Some(png) =
                    render_svg(&dir.join("icons").join(folder).join(format!("{base}.svg")))
                {
                    return Some(png);
                }
            }
            let pixmap = dir.join("pixmaps").join(&file_name);
            if let Some(png) = load_valid_png(&pixmap) {
                return Some(png);
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    pub(super) fn resolve_linux_app_icon(app_id: &str) -> Option<Vec<u8>> {
        resolve_icon_in_dirs(app_id, &xdg_data_dirs())
    }
}

// Only the Brain issues requests. Each queued activation and the running session
// retain a reservation, including startup before the child PID becomes available.
type SettingsRequest = (Snapshot, Arc<()>);

pub(crate) struct Editor {
    monitors: tokio::sync::watch::Sender<Arc<Vec<MonitorSnap>>>,
    open: SyncSender<SettingsRequest>,
    reservation: Arc<()>,
    pid: Arc<AtomicU32>,
    accepted: SyncSender<[u8; 32]>,
}

impl Editor {
    pub fn pid_slot(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.pid)
    }

    #[cfg(test)]
    pub fn capture() -> (Self, Receiver<SettingsRequest>) {
        let (open, requests) = mpsc::sync_channel(4);
        let (accepted, _) = mpsc::sync_channel(1);
        (
            Self {
                monitors: tokio::sync::watch::channel(Arc::default()).0,
                open,
                reservation: Arc::default(),
                pid: Arc::default(),
                accepted,
            },
            requests,
        )
    }

    pub fn pid(&self) -> u32 {
        self.pid.load(Ordering::Acquire)
    }

    pub fn owns(&self, pid: u32) -> bool {
        pid != 0 && self.pid.load(Ordering::Acquire) == pid
    }

    pub fn show(&self, snapshot: Snapshot) -> bool {
        self.update_monitors(snapshot.monitors.clone());
        self.open
            .try_send((snapshot, Arc::clone(&self.reservation)))
            .is_ok()
    }

    pub fn is_open(&self) -> bool {
        Arc::strong_count(&self.reservation) > 1
    }

    pub fn update_monitors(&self, monitors: Vec<MonitorSnap>) {
        self.monitors.send_replace(Arc::new(monitors));
    }

    pub fn accepted(&self, hash: [u8; 32]) {
        let _ = self.accepted.try_send(hash);
    }

    pub fn start(
        reload: impl Fn() + Send + 'static,
        suspend_hotkeys: impl Fn(bool) + Send + 'static,
        closed: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (open, requests) = mpsc::sync_channel(4);
        let (accepted, hashes) = mpsc::sync_channel(8);
        let (monitors, mut outputs) = tokio::sync::watch::channel(Arc::default());
        let pid = Arc::new(AtomicU32::new(0));
        let child_pid = Arc::clone(&pid);
        std::thread::Builder::new()
            .name("settings-host".into())
            .spawn(move || {
                while let Ok((snapshot, reservation)) = requests.recv() {
                    if let Err(err) = session(
                        &snapshot,
                        &requests,
                        &hashes,
                        &mut outputs,
                        &child_pid,
                        &reload,
                        &suspend_hotkeys,
                    ) {
                        eprintln!("Could not open AeroGrid Settings: {err}");
                    }
                    child_pid.store(0, Ordering::Release);
                    drop(reservation);
                    closed();
                }
            })?;
        Ok(Self {
            monitors,
            open,
            reservation: Arc::default(),
            pid,
            accepted,
        })
    }
}

fn publish(path: &Path, snapshot: &Snapshot) -> io::Result<()> {
    publish_data(path, "selection", snapshot)
}

fn publish_data(path: &Path, file: &str, data: &impl Serialize) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path)?;
    serde_json::to_writer(tmp.as_file_mut(), data)?;
    tmp.flush()?;
    tmp.persist(path.join(file))?;
    Ok(())
}

fn write_accepted(path: &Path, hash: &[u8; 32]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path)?;
    tmp.write_all(hash)?;
    tmp.flush()?;
    tmp.persist(path.join("accepted"))?;
    Ok(())
}

fn settings_command() -> io::Result<Command> {
    let name = format!("aerogrid-settings{}", std::env::consts::EXE_SUFFIX);
    Ok(Command::new(std::env::current_exe()?.with_file_name(name)))
}

#[cfg(windows)]
fn spawn_settings(command: &Command) -> io::Result<aero_backend_windows::proc_spawn::TrackedChild> {
    let args: Vec<_> = command.get_args().map(ToOwned::to_owned).collect();
    aero_backend_windows::proc_spawn::spawn_deescalated_tracked(
        command.get_program(),
        &args,
        &[],
        false,
        None,
    )
}

pub fn run_settings(
    args: impl Iterator<Item = std::ffi::OsString>,
) -> io::Result<std::process::ExitStatus> {
    let mut command = settings_command()?;
    command.args(args);
    #[cfg(windows)]
    return spawn_settings(&command)?.wait();
    #[cfg(not(windows))]
    command.status()
}

struct RecordingGuard<'a, F: Fn(bool)> {
    recording: bool,
    suspend_hotkeys: &'a F,
}

impl<F: Fn(bool)> RecordingGuard<'_, F> {
    fn set(&mut self, next: bool) {
        if self.recording != next {
            self.recording = next;
            (self.suspend_hotkeys)(next);
        }
    }
}

impl<F: Fn(bool)> Drop for RecordingGuard<'_, F> {
    fn drop(&mut self) {
        if self.recording {
            self.recording = false;
            (self.suspend_hotkeys)(false);
        }
    }
}

fn session(
    initial: &Snapshot,
    requests: &Receiver<SettingsRequest>,
    hashes: &Receiver<[u8; 32]>,
    outputs: &mut tokio::sync::watch::Receiver<Arc<Vec<MonitorSnap>>>,
    pid: &AtomicU32,
    reload: &impl Fn(),
    suspend_hotkeys: &impl Fn(bool),
) -> io::Result<()> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("aerogrid-settings-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let session = builder.tempdir()?;
    let dir = session.path();
    let owner = File::create_new(dir.join("owner"))?;
    owner.try_lock().map_err(io::Error::other)?;
    publish(dir, initial)?;
    for _ in hashes.try_iter() {}
    let mut command = settings_command()?;
    command.arg("--settings-session").arg(dir);
    #[cfg(target_os = "macos")]
    let child = {
        // Darwin's exec helper starts with an empty environment. Carry only the
        // discovery inputs, so the editor sees the same file as its parent.
        for key in ["HOME", "XDG_CONFIG_HOME"] {
            if let Some(path) = std::env::var_os(key).filter(|v| Path::new(v).is_absolute()) {
                command.env(key, path);
            }
        }
        let child = aero_backend_macos::native::spawn::spawn_exec(&command)?;
        pid.store(child.id().unwrap_or(0), Ordering::Release);
        child
    };
    #[cfg(windows)]
    let child = {
        let child = spawn_settings(&command)?;
        pid.store(child.id(), Ordering::Release);
        child
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut child = {
        command.stdin(std::process::Stdio::null());
        let child = command.spawn()?;
        pid.store(child.id(), Ordering::Release);
        child
    };
    let mut pending_outputs = None;
    let mut recording_guard = RecordingGuard {
        recording: false,
        suspend_hotkeys,
    };
    loop {
        if outputs.has_changed().unwrap_or(false) {
            // Never hold a watch borrow during serialization or disk I/O.
            pending_outputs = Some(Arc::clone(&outputs.borrow_and_update()));
        }
        if let Some(list) = &pending_outputs
            && publish_data(dir, "monitors", list.as_ref()).is_ok()
        {
            pending_outputs = None;
        }
        recording_guard.set(dir.join("recording").is_file());
        // Check saves before exit: closing immediately after Save must still reload.
        if fs::remove_file(dir.join("reload")).is_ok() {
            reload();
        }
        if let Some(hash) = hashes.try_iter().last()
            && let Err(e) = write_accepted(dir, &hash)
        {
            eprintln!("Could not confirm AeroGrid configuration: {e}");
        }
        if let Some(status) = child.try_wait()? {
            if fs::remove_file(dir.join("reload")).is_ok() {
                reload();
            }
            if !status.success() {
                eprintln!("AeroGrid settings exited: {status}");
            }
            return Ok(());
        }
        match requests.recv_timeout(Duration::from_millis(50)) {
            Ok((next, _reservation)) => {
                if let Err(e) = publish(dir, &next) {
                    eprintln!("Could not activate AeroGrid Settings: {e}");
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let _ = owner.unlock();
                // Darwin's spawn_exec reaper retains ownership after we drop
                // the handle. Other platforms wait here before session cleanup.
                #[cfg(not(target_os = "macos"))]
                child.wait()?;
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod icon_tests {
    use super::linux_icons::{
        parse_desktop_icon, resolve_icon_in_dirs, valid_app_id, xdg_data_dirs_from,
    };
    use super::{MAX_APP_ICON_PNG_SIDE, validate_png_dimensions};
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;

    fn minimal_png_header(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out
    }

    #[test]
    fn png_dimension_guard_rejects_bombs_and_corrupt_headers() {
        assert_eq!(
            validate_png_dimensions(&minimal_png_header(64, 64), 1024),
            Some((64, 64))
        );
        assert_eq!(
            validate_png_dimensions(&minimal_png_header(0, 64), 1024),
            None
        );
        assert_eq!(
            validate_png_dimensions(&minimal_png_header(MAX_APP_ICON_PNG_SIDE + 1, 64), 1024),
            None
        );
        assert_eq!(validate_png_dimensions(b"not a png", 1024), None);
    }

    #[test]
    fn desktop_parser_scopes_to_desktop_entry_and_handles_bom_and_spaces() {
        let doc = "\u{feff}[Desktop Action New]\r\nIcon=wrong\r\n\r\n[Desktop Entry]\r\nIcon[en]=localized\r\nIcon = com.example.App \r\n[Desktop Action Other]\r\nIcon=after\r\n";
        assert_eq!(parse_desktop_icon(doc).as_deref(), Some("com.example.App"));
        assert!(!valid_app_id("../etc/passwd"));
        assert!(!valid_app_id("foo/bar"));
    }

    #[test]
    fn xdg_data_dirs_falls_back_when_empty_or_relative_only() {
        for raw in [
            None,
            Some(OsString::from("")),
            Some(OsString::from("relative/path")),
        ] {
            let dirs = xdg_data_dirs_from(None, Some(OsString::from("/home/u")), raw);
            assert!(dirs.contains(&PathBuf::from("/usr/local/share")));
            assert!(dirs.contains(&PathBuf::from("/usr/share")));
        }
    }

    #[test]
    fn named_icons_only_strip_a_literal_lowercase_png_suffix() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let apps = dir.path().join("applications");
        let pixmaps = dir.path().join("pixmaps");
        fs::create_dir_all(&apps).unwrap_or_else(|e| panic!("mkdir apps: {e}"));
        fs::create_dir_all(&pixmaps).unwrap_or_else(|e| panic!("mkdir pixmaps: {e}"));
        let png = minimal_png_header(64, 64);
        for (icon, file) in [("a.png", "a.png"), ("b.PNG", "b.PNG.png"), (".png", ".png")] {
            fs::write(
                apps.join("demo.desktop"),
                format!("[Desktop Entry]\nIcon={icon}\n"),
            )
            .unwrap_or_else(|e| panic!("write desktop: {e}"));
            fs::write(pixmaps.join(file), &png).unwrap_or_else(|e| panic!("write png: {e}"));
            assert_eq!(
                resolve_icon_in_dirs("demo", &[dir.path().to_path_buf()]),
                Some(png.clone()),
                "{icon}"
            );
        }
    }

    #[test]
    fn xdg_icon_resolver_covers_hicolor_pixmaps_absolute_lowercase_and_rejects_bad_inputs() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let apps = dir.path().join("applications");
        let icons = dir.path().join("icons/hicolor/64x64/apps");
        let pixmaps = dir.path().join("pixmaps");
        fs::create_dir_all(&apps).unwrap_or_else(|e| panic!("mkdir apps: {e}"));
        fs::create_dir_all(&icons).unwrap_or_else(|e| panic!("mkdir icons: {e}"));
        fs::create_dir_all(&pixmaps).unwrap_or_else(|e| panic!("mkdir pixmaps: {e}"));

        // 1. Standard hicolor PNG + traversal rejection.
        fs::write(
            apps.join("com.example.Demo.desktop"),
            "[Desktop Entry]\nName=Demo\nIcon=demo-icon\n",
        )
        .unwrap_or_else(|e| panic!("write desktop: {e}"));
        let png = minimal_png_header(64, 64);
        fs::write(icons.join("demo-icon.png"), &png).unwrap_or_else(|e| panic!("write png: {e}"));
        #[cfg(target_os = "linux")]
        {
            let roots = &[dir.path().to_owned()];
            assert_eq!(
                super::linux_icons::desktop_field("com.example.Demo", roots, "Name").as_deref(),
                Some("Demo")
            );
            for folder in ["hicolor/scalable/apps", "breeze/apps/48"] {
                let folder = dir.path().join("icons").join(folder);
                fs::create_dir_all(&folder).unwrap_or_else(|e| panic!("mkdir theme: {e}"));
                let path = folder.join("terminal.svg");
                fs::write(&path, r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32"/></svg>"#).unwrap_or_else(|e| panic!("write SVG: {e}"));
                let bytes = resolve_icon_in_dirs("terminal", roots)
                    .unwrap_or_else(|| panic!("missing theme SVG"));
                assert_eq!(validate_png_dimensions(&bytes, 64), Some((64, 64)));
                fs::remove_file(path).unwrap_or_else(|e| panic!("remove SVG: {e}"));
            }
            let large = dir.path().join("icons/hicolor/512x512/apps");
            fs::create_dir_all(&large).unwrap_or_else(|e| panic!("mkdir large: {e}"));
            fs::write(large.join("large.png"), &png).unwrap_or_else(|e| panic!("write large: {e}"));
            assert_eq!(resolve_icon_in_dirs("large", roots), Some(png.clone()));
        }
        assert_eq!(
            resolve_icon_in_dirs("com.example.Demo", &[dir.path().to_path_buf()]),
            Some(png.clone())
        );
        assert_eq!(
            resolve_icon_in_dirs("../escape", &[dir.path().to_path_buf()]),
            None
        );

        // 2. Lowercase .desktop fallback + pixmaps fallback.
        fs::write(
            apps.join("myterm.desktop"),
            "[Desktop Entry]\nIcon=myterm-pix\n",
        )
        .unwrap_or_else(|e| panic!("write lowercase desktop: {e}"));
        fs::write(pixmaps.join("myterm-pix.png"), &png)
            .unwrap_or_else(|e| panic!("write pixmap: {e}"));
        assert_eq!(
            resolve_icon_in_dirs("MyTerm", &[dir.path().to_path_buf()]),
            Some(png.clone())
        );

        // 3. Absolute PNG path succeeds; absolute path with `..` or non-PNG is rejected.
        let abs_png = dir.path().join("custom.png");
        let abs_svg = dir.path().join("custom.svg");
        fs::write(&abs_png, &png).unwrap_or_else(|e| panic!("write abs png: {e}"));
        fs::write(&abs_svg, b"<svg/>").unwrap_or_else(|e| panic!("write abs svg: {e}"));
        fs::write(
            apps.join("abs-ok.desktop"),
            format!("[Desktop Entry]\nIcon={}\n", abs_png.display()),
        )
        .unwrap_or_else(|e| panic!("write abs-ok: {e}"));
        fs::write(
            apps.join("abs-svg.desktop"),
            format!("[Desktop Entry]\nIcon={}\n", abs_svg.display()),
        )
        .unwrap_or_else(|e| panic!("write abs-svg: {e}"));
        fs::write(
            apps.join("abs-dotdot.desktop"),
            format!("[Desktop Entry]\nIcon={}/../custom.png\n", apps.display()),
        )
        .unwrap_or_else(|e| panic!("write abs-dotdot: {e}"));
        assert_eq!(
            resolve_icon_in_dirs("abs-ok", &[dir.path().to_path_buf()]),
            Some(png)
        );
        assert_eq!(
            resolve_icon_in_dirs("abs-svg", &[dir.path().to_path_buf()]),
            None
        );
        assert_eq!(
            resolve_icon_in_dirs("abs-dotdot", &[dir.path().to_path_buf()]),
            None
        );

        // 4. Oversized .desktop file (> 64 KiB) is rejected.
        let huge = format!(
            "[Desktop Entry]\nIcon=demo-icon\n# {}\n",
            "a".repeat(70 * 1024)
        );
        fs::write(apps.join("huge.desktop"), huge).unwrap_or_else(|e| panic!("write huge: {e}"));
        assert_eq!(
            resolve_icon_in_dirs("huge", &[dir.path().to_path_buf()]),
            None
        );
    }
}
