//! Isolated macOS config editor. Runs before the daemon takes any locks or starts recovery.
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use aero_backend_macos::native::config_ui::{self, Choice, Preferences};
use aero_config::{
    DefaultRootLayoutConfig, DefaultRootOrientationConfig, ParseOptions, TargetProfile,
    parse_config_str,
};
use aero_daemon::{LoadedConfigSource, load_config_source_blocking};
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Value};

type Result<T> = std::result::Result<T, String>;

struct Document {
    file: PathBuf,
    target: PathBuf,
    original: LoadedConfigSource,
    explicit: bool,
    tabs: bool,
}

fn io<T>(result: std::io::Result<T>) -> Result<T> {
    result.map_err(|e| e.to_string())
}

impl Document {
    fn open(path: Option<&Path>, explicit: bool, tabs: bool) -> Result<Self> {
        let original = load_config_source_blocking(if explicit { path } else { None })?;
        if original.active_path.as_deref() != path || explicit && path.is_none() {
            return Err("The active config path changed. Reload Config and try again.".into());
        }
        let (file, target) = if let Some(path) = path {
            (path.to_owned(), io(fs::canonicalize(path))?)
        } else {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .ok_or("No home directory")?;
            let file = home.join(".aerospace.toml");
            (file.clone(), file)
        };
        Ok(Self {
            file,
            target,
            original,
            explicit,
            tabs,
        })
    }

    fn check_source(&self) -> Result<()> {
        let current = Self::open(
            self.original.active_path.as_deref(),
            self.explicit,
            self.tabs,
        )?;
        if current.target != self.target
            || current.original.content_hash != self.original.content_hash
        {
            return Err("The config changed on disk. Reopen it before saving.".into());
        }
        Ok(())
    }

    fn save(&self, raw: &str) -> Result<()> {
        parse(raw, self.tabs)?;
        self.check_source()?;
        let mut temp = io(NamedTempFile::new_in(
            self.target.parent().ok_or("Missing config directory")?,
        ))?;
        io(temp.write_all(raw.as_bytes()))?;
        if self.original.active_path.is_some() {
            let metadata = io(fs::metadata(&self.target))?;
            if !metadata.is_file() || metadata.permissions().readonly() {
                return Err("Choose a writable configuration file.".into());
            }
            io(temp.as_file().set_permissions(metadata.permissions()))?;
        }
        io(temp.as_file().sync_all())?;
        self.check_source()?;
        if self.original.active_path.is_some() {
            temp.persist(&self.target).map_err(|e| e.to_string())?;
        } else {
            temp.persist_noclobber(&self.target)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn ensure_file(&self) -> Result<bool> {
        self.check_source()?;
        let seeded = self.original.active_path.is_none();
        if seeded {
            self.save(&self.original.raw_toml)?;
        }
        Ok(seeded)
    }

    fn external(&self) -> Result<bool> {
        let seeded = self.ensure_file()?;
        if let Err(err) = self.launch_terminal() {
            config_ui::error(&err);
        }
        // Reload even if Terminal failed after we created the first config.
        Ok(seeded)
    }

    fn launch_terminal(&self) -> Result<()> {
        let dir = prepare_launcher(&self.file, std::env::var_os("EDITOR").unwrap_or_default())?;
        let script = dir.path().join("Open.command");
        let status = io(Command::new("/usr/bin/open").arg(script).status())?;
        if !status.success() {
            return Err("Terminal could not open EDITOR.".into());
        }
        // Terminal reads the private files asynchronously and removes them before exec.
        let _ = dir.keep();
        Ok(())
    }
}

fn prepare_launcher(file: &Path, editor: std::ffi::OsString) -> Result<tempfile::TempDir> {
    let dir = io(tempfile::Builder::new()
        .prefix("aerogrid-editor-")
        .tempdir())?;
    io(fs::set_permissions(
        dir.path(),
        fs::Permissions::from_mode(0o700),
    ))?;
    let script = dir.path().join("Open.command");
    io(fs::write(&script, include_str!("open-editor.command")))?;
    io(fs::set_permissions(
        &script,
        fs::Permissions::from_mode(0o700),
    ))?;
    for (name, value) in [("path", file.as_os_str().to_owned()), ("editor", editor)] {
        let mut data = value.as_encoded_bytes().to_vec();
        data.push(0);
        io(fs::write(dir.path().join(name), data))?;
    }
    Ok(dir)
}

fn parse(raw: &str, tabs: bool) -> Result<Preferences> {
    let parsed = parse_config_str(
        raw,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: std::env::vars().collect(),
            running_experimental_native_tabs: Some(tabs),
        },
    );
    if !parsed.errors.is_empty() {
        return Err(parsed
            .errors
            .iter()
            .map(aero_config::ConfigDiagnostic::format_upstream)
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let cfg = parsed.active_config();
    Ok(Preferences {
        layout: match cfg.default_root_container_layout {
            DefaultRootLayoutConfig::Tiles => "tiles",
            DefaultRootLayoutConfig::Accordion => "accordion",
        }
        .into(),
        orientation: match cfg.default_root_container_orientation {
            DefaultRootOrientationConfig::Horizontal => "horizontal",
            DefaultRootOrientationConfig::Vertical => "vertical",
            DefaultRootOrientationConfig::Auto => "auto",
        }
        .into(),
        padding: cfg.accordion_padding.to_string(),
        login: cfg.start_at_login,
        reload: cfg.auto_reload_config,
    })
}

fn apply(raw: &str, old: &Preferences, new: &Preferences) -> Result<String> {
    if old == new {
        return Ok(raw.to_owned());
    }
    let mut doc = raw.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    let mut put = |key: &str, mut value: Value| {
        let root = doc.as_table_mut();
        let overlay = root
            .get_mut("os")
            .and_then(|o| o.get_mut("macos"))
            .and_then(|o| o.get_mut(key));
        if let Some(existing) = overlay.and_then(toml_edit::Item::as_value_mut) {
            *value.decor_mut() = existing.decor().clone();
            *existing = value;
            return;
        }
        if let Some(existing) = root.get(key).and_then(toml_edit::Item::as_value) {
            *value.decor_mut() = existing.decor().clone();
        }
        root.insert(key, toml_edit::Item::Value(value));
    };
    if old.layout != new.layout {
        put("default-root-container-layout", new.layout.as_str().into());
    }
    if old.orientation != new.orientation {
        put(
            "default-root-container-orientation",
            new.orientation.as_str().into(),
        );
    }
    if old.login != new.login {
        put("start-at-login", new.login.into());
    }
    if old.reload != new.reload {
        put("auto-reload-config", new.reload.into());
    }
    if old.padding != new.padding {
        let padding = new
            .padding
            .trim()
            .parse::<u32>()
            .map_err(|_| "Use a nonnegative integer for accordion padding.")?;
        put("accordion-padding", i64::from(padding).into());
    }
    Ok(doc.to_string())
}

fn edit(doc: &Document, external: bool) -> Result<bool> {
    if external {
        return doc.external();
    }
    let path = doc.file.to_string_lossy();
    let mut raw = doc.original.raw_toml.clone();
    match parse(&raw, doc.tabs) {
        Ok(original) => {
            let mut form = original.clone();
            loop {
                let (next, source) = match config_ui::preferences(&path, &form, &original) {
                    Choice::Cancel => return Ok(false),
                    Choice::External => return doc.external(),
                    Choice::Source(next) => (next, true),
                    Choice::Save(next) => (next, false),
                };
                form = next;
                match apply(&raw, &original, &form) {
                    Ok(updated) => {
                        raw = updated;
                        if !source {
                            doc.save(&raw)?;
                            return Ok(true);
                        }
                        break;
                    }
                    Err(message) => config_ui::error(&message),
                }
            }
        }
        Err(message) => config_ui::error(&message),
    }
    while let Some(updated) = config_ui::source(&path, &raw) {
        raw = updated;
        match doc.save(&raw) {
            Ok(()) => return Ok(true),
            Err(message) => config_ui::error(&message),
        }
    }
    Ok(false)
}

/// Exit zero requests a reload from the parent, one leaves the running config alone.
pub fn run() -> u8 {
    let args = std::env::args_os().skip(2).collect::<Vec<_>>();
    let [mode, origin, tabs, file] = args.as_slice() else {
        return 2;
    };
    let path = (!file.is_empty()).then(|| Path::new(file));
    match Document::open(path, origin == "explicit", tabs == "tabs")
        .and_then(|doc| edit(&doc, mode == "external"))
    {
        Ok(saved) => u8::from(!saved),
        Err(err) => {
            config_ui::error(&err);
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn form_keeps_bindings_comments_and_edits_the_active_overlay() -> Result<()> {
        let raw = "config-version = 2\naccordion-padding = 24\n[mode.main.binding]\nalt-h = 'focus left' # keep\n[os.macos]\naccordion-padding = 30 # mac only\n";
        let old = parse(raw, false)?;
        assert_eq!(old.padding, "30");
        let mut edited = old.clone();
        edited.padding = "42".into();
        edited.login = true;
        edited.layout = "accordion".into();
        let result = apply(raw, &old, &edited)?;
        assert!(result.contains("accordion-padding = 24\n"));
        assert!(result.contains("accordion-padding = 42 # mac only"));
        assert!(result.contains("alt-h = 'focus left' # keep"));
        assert_eq!(parse(&result, false)?, edited);
        edited.padding = "-1".into();
        assert!(apply(raw, &old, &edited).is_err());
        Ok(())
    }

    #[test]
    fn saves_through_symlink_but_never_replaces_invalid_or_stale_config() -> Result<()> {
        let dir = io(tempfile::tempdir())?;
        let file = dir.path().join("active config.toml");
        let link = dir.path().join("linked.toml");
        let raw = "config-version = 2\n";
        io(fs::write(&file, raw))?;
        io(fs::set_permissions(
            &file,
            fs::Permissions::from_mode(0o640),
        ))?;
        io(symlink(&file, &link))?;
        let doc = Document::open(Some(&link), true, false)?;
        assert!(doc.save("invalid = [").is_err());
        assert_eq!(io(fs::read_to_string(&file))?, raw);
        let updated = "config-version = 2\naccordion-padding = 33\n";
        doc.save(updated)?;
        assert_eq!(io(fs::metadata(&file))?.permissions().mode() & 0o777, 0o640);
        assert!(link.is_symlink());
        assert!(doc.save(raw).is_err());
        assert_eq!(io(fs::read_to_string(&file))?, updated);
        let latest = Document::open(Some(&link), true, false)?;
        io(fs::remove_file(&file))?;
        assert!(latest.save(raw).is_err());
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    fn first_editor_open_requests_reload_exactly_once() -> Result<()> {
        // Do not mutate HOME in the multithreaded test runner.
        if std::env::var_os("AEROGRID_PRIVATE_EDITOR_TEST").is_none() {
            let dir = io(tempfile::tempdir())?;
            let status = io(Command::new(io(std::env::current_exe())?)
                .env("HOME", dir.path())
                .env("XDG_CONFIG_HOME", dir.path())
                .env("AEROGRID_PRIVATE_EDITOR_TEST", "1")
                .args([
                    "--exact",
                    "mac_config::tests::first_editor_open_requests_reload_exactly_once",
                ])
                .status())?;
            assert!(status.success());
            assert!(dir.path().join(".aerospace.toml").exists());
            return Ok(());
        }
        let doc = Document::open(None, false, false)?;
        assert!(doc.ensure_file()?);
        assert_eq!(
            io(fs::read_to_string(&doc.file))?,
            aero_config::DEFAULT_CONFIG_TOML
        );
        assert!(doc.ensure_file().is_err());
        let next = Document::open(Some(&doc.file), false, false)?;
        assert!(!next.ensure_file()?);
        Ok(())
    }

    #[test]
    fn terminal_launcher_treats_flags_and_paths_as_data() -> Result<()> {
        let file = "/tmp/file $(echo not-code); 'two words'.toml";
        let dir = prepare_launcher(
            Path::new(file),
            "/usr/bin/printf '%s\\n' 'two words'".into(),
        )?;
        let home = io(tempfile::tempdir())?;
        let result = io(Command::new(dir.path().join("Open.command"))
            .env_clear()
            .env("HOME", home.path())
            .env("ZDOTDIR", home.path())
            .env("PATH", "/usr/bin:/bin")
            .output())?;
        assert!(result.status.success(), "{:?}", result.stderr);
        assert_eq!(result.stdout, format!("two words\n{file}\n").as_bytes());
        assert!(!dir.path().exists());
        Ok(())
    }
}
