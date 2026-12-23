//! Wayland desktop settings dialogs. Never wait on the compositor or daemon runtime.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use aero_config::{ParseOptions, SynthesizedConfig, TargetProfile, parse_config_str};
use aero_daemon::{FifoPlatformEventSink, load_config_source_blocking};
use aero_platform::{PlatformEvent, SimInstant, TrayAction};
use toml_edit::{DocumentMut, Item, Value};

use super::config_file::{Document, Result, io};

pub(super) struct Editor {
    desktop: Desktop,
    explicit: Option<PathBuf>,
    busy: Arc<AtomicBool>,
    origin: Instant,
}

impl Editor {
    pub(super) fn new(explicit: Option<PathBuf>, origin: Instant, profile: TargetProfile) -> Self {
        Self {
            desktop: Desktop(profile),
            explicit,
            busy: Arc::default(),
            origin,
        }
    }

    pub(super) fn open(&self, external: bool, sink: Arc<FifoPlatformEventSink>) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let busy = Arc::clone(&self.busy);
        let explicit = self.explicit.clone();
        let origin = self.origin;
        let desktop = self.desktop;
        // A detached worker permits immediate shutdown even with a modal dialog open.
        if let Err(error) = std::thread::Builder::new()
            .name("config-editor".into())
            .spawn(move || {
                match desktop.edit(explicit.as_deref(), external) {
                    Ok(true) => sink.push(PlatformEvent::TrayAction {
                        action: TrayAction::ReloadConfig,
                        at: SimInstant(
                            u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX),
                        ),
                    }),
                    Ok(false) => {}
                    Err(message) => {
                        eprintln!("AeroGrid settings: {message}");
                        let plain = message
                            .replace('&', "&amp;")
                            .replace('<', "&lt;")
                            .replace('>', "&gt;");
                        if desktop.dialog(&["--error", &plain]).is_err() {
                            let _ = Command::new("/usr/bin/notify-send")
                                .args([
                                    "AeroGrid settings",
                                    "The settings dialog is unavailable. Check the daemon log.",
                                ])
                                .status();
                        }
                    }
                }
                busy.store(false, Ordering::Release);
            })
        {
            self.busy.store(false, Ordering::Release);
            eprintln!("Cannot start AeroGrid settings: {error}");
        }
    }
}

#[derive(Clone, Copy)]
struct Desktop(TargetProfile);

impl Desktop {
    fn dialog_command(self, args: &[&str]) -> Result<Command> {
        let title = "AeroGrid settings";
        if self.0 == TargetProfile::LinuxKde {
            let mut cmd = Command::new("/usr/bin/kdialog");
            cmd.args(["--title", title]).args(args);
            return Ok(cmd);
        }
        let mut cmd = Command::new("/usr/bin/zenity");
        cmd.args(["--title", title]);
        match args {
            ["--menu", prompt, rows @ ..] => {
                cmd.args([
                    "--list",
                    "--text",
                    prompt,
                    "--column=Key",
                    "--column=Setting",
                    "--hide-column=1",
                    "--print-column=1",
                    "--hide-header",
                    "--width=420",
                    "--height=380",
                ])
                .args(rows);
            }
            ["--inputbox", prompt, value] => {
                cmd.args(["--entry", "--text", prompt, "--entry-text", value]);
            }
            ["--error", message] => {
                cmd.args(["--error", "--text", message]);
            }
            ["--yesno", prompt] => {
                cmd.args(["--question", "--text", prompt]);
            }
            _ => return Err("Unknown settings dialog".into()),
        }
        Ok(cmd)
    }

    fn dialog(self, args: &[&str]) -> Result<Option<String>> {
        let mut cmd = self.dialog_command(args)?;
        let output = cmd
            .output()
            .map_err(|e| format!("Cannot run {}: {e}", cmd.get_program().to_string_lossy()))?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => Err("Could not display settings".into()),
        }
    }

    fn parse(self, raw: &str) -> Result<SynthesizedConfig> {
        let parsed = parse_config_str(
            raw,
            &ParseOptions {
                active_profile: self.0,
                inherited_env: std::env::vars_os()
                    .filter_map(|(key, value)| {
                        Some((key.into_string().ok()?, value.into_string().ok()?))
                    })
                    .collect(),
                ..Default::default()
            },
        );
        if !parsed.errors.is_empty() {
            return Err("Invalid configuration. Use Open in Editor to correct the TOML.".into());
        }
        Ok(parsed.active_config().clone())
    }

    // Edit the highest-priority layer defining this key. Keep other platforms and comments intact.
    fn set(self, raw: &str, key: &str, mut value: Value) -> Result<String> {
        let mut doc = raw.parse::<DocumentMut>().map_err(|_| "Invalid TOML")?;
        let mut layer = doc.as_item_mut();
        if let Some(linux) = layer.get("os").and_then(|t| t.get("linux")) {
            let desktop = if self.0 == TargetProfile::LinuxGnome {
                "gnome"
            } else {
                "kde"
            };
            let sub = [desktop, "wayland"]
                .into_iter()
                .find(|name| linux.get(name).and_then(|t| t.get(key)).is_some());
            if sub.is_some() || linux.get(key).is_some() {
                layer = &mut layer["os"]["linux"];
                if let Some(name) = sub {
                    layer = &mut layer[name];
                }
            }
        }
        if let Some(previous) = layer.get_mut(key).and_then(Item::as_value_mut) {
            *value.decor_mut() = previous.decor().clone();
            *previous = value;
        } else {
            layer[key] = Item::Value(value);
        }
        Ok(doc.to_string())
    }

    fn editor_command(self, editor: &str, draft: &Path) -> Result<Command> {
        let words = shlex::split(editor).ok_or("Unclosed quote in EDITOR")?;
        let (program, args) = words.split_first().ok_or("Empty EDITOR")?;
        if program.is_empty() || program.starts_with('-') {
            return Err("Invalid EDITOR executable".into());
        }
        let mut command = if self.0 == TargetProfile::LinuxGnome {
            let mut cmd = Command::new("/usr/bin/gnome-terminal");
            cmd.args(["--wait", "--"]);
            cmd
        } else {
            let mut cmd = Command::new("/usr/bin/konsole");
            cmd.args(["--separate", "-e"]);
            cmd
        };
        command.arg(program).args(args).arg(draft);
        Ok(command)
    }

    fn external(self, doc: &Document, raw: &str) -> Result<bool> {
        let dir = io(tempfile::Builder::new().prefix("aerogrid-").tempdir())?;
        let draft = dir.path().join("aerogrid.toml");
        io(fs::write(&draft, raw))?;
        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".into());
        let status = self
            .editor_command(&editor, &draft)?
            .status()
            .map_err(|e| format!("Could not launch terminal: {e}"))?;
        if !status.success() {
            return Err(Self::keep_draft(dir, "Terminal closed with an error."));
        }
        // Editors can fork. Only explicit confirmation authorizes replacing the original.
        match self.dialog(&[
            "--yesno",
            "Finish saving the draft in your editor. Apply it and reload AeroGrid? Choosing No discards the draft.",
        ]) {
            Ok(Some(_)) => self.apply_draft(doc, dir),
            Ok(None) => Ok(false),
            Err(error) => Err(Self::keep_draft(dir, &error)),
        }
    }

    fn keep_draft(dir: tempfile::TempDir, message: &str) -> String {
        let draft = dir.keep().join("aerogrid.toml");
        format!("{message}\nYour draft is at {}", draft.display())
    }

    fn apply_draft(self, doc: &Document, dir: tempfile::TempDir) -> Result<bool> {
        let draft = dir.path().join("aerogrid.toml");
        io(fs::read_to_string(draft))
            .and_then(|raw| self.save(doc, &raw))
            .map_err(|error| Self::keep_draft(dir, &error))
    }

    fn save(self, doc: &Document, raw: &str) -> Result<bool> {
        self.parse(raw)?;
        if doc.original.active_path.is_some() && raw == doc.original.raw_toml {
            return Ok(false);
        }
        doc.persist_validated(raw)?;
        Ok(true)
    }

    fn edit(self, explicit: Option<&Path>, start_external: bool) -> Result<bool> {
        let source = load_config_source_blocking(explicit)?;
        let doc = Document::open(source.active_path.as_deref(), explicit.is_some(), false)?;
        let mut raw = doc.original.raw_toml.clone();
        loop {
            let next = if start_external {
                Some("editor".into())
            } else {
                let cfg = self.parse(&raw)?;
                self.dialog(&[
                    "--menu",
                    "Choose a setting, then save and reload",
                    "layout",
                    &format!("Layout     {:?}", cfg.default_root_container_layout),
                    "orientation",
                    &format!(
                        "Orientation     {:?}",
                        cfg.default_root_container_orientation
                    ),
                    "padding",
                    &format!("Accordion padding     {}", cfg.accordion_padding),
                    "reload",
                    if cfg.auto_reload_config {
                        "Automatic reload     On"
                    } else {
                        "Automatic reload     Off"
                    },
                    "editor",
                    "Open in Editor",
                    "save",
                    "Save & Reload",
                ])?
            };
            match next.as_deref() {
                Some("layout") => {
                    if let Some(v) = self.dialog(&[
                        "--menu",
                        "Default layout",
                        "tiles",
                        "Tiles",
                        "accordion",
                        "Accordion",
                    ])? {
                        raw = self.set(&raw, "default-root-container-layout", v.into())?;
                    }
                }
                Some("orientation") => {
                    if let Some(v) = self.dialog(&[
                        "--menu",
                        "Default orientation",
                        "auto",
                        "Auto",
                        "horizontal",
                        "Horizontal",
                        "vertical",
                        "Vertical",
                    ])? {
                        raw = self.set(&raw, "default-root-container-orientation", v.into())?;
                    }
                }
                Some("padding") => {
                    if let Some(v) = self.dialog(&[
                        "--inputbox",
                        "Accordion padding",
                        &self.parse(&raw)?.accordion_padding.to_string(),
                    ])? {
                        if let Ok(padding) = v.parse::<u32>() {
                            raw = self.set(&raw, "accordion-padding", i64::from(padding).into())?;
                        } else {
                            self.dialog(&[
                                "--error",
                                "Use a nonnegative integer for accordion padding.",
                            ])?;
                        }
                    }
                }
                Some("reload") => {
                    raw = self.set(
                        &raw,
                        "auto-reload-config",
                        (!self.parse(&raw)?.auto_reload_config).into(),
                    )?;
                }
                Some("editor") => return self.external(&doc, &raw),
                Some("save") => break,
                _ => return Ok(false),
            }
        }
        self.save(&doc, &raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const KDE: Desktop = Desktop(TargetProfile::LinuxKde);
    #[test]
    fn gnome_menu_uses_stable_keys_and_updates_only_its_profile() -> Result<()> {
        let desktop = Desktop(TargetProfile::LinuxGnome);
        let raw = "config-version = 2\n[os.linux.wayland]\naccordion-padding = 33\n[os.linux.kde]\naccordion-padding = 44\n[os.linux.gnome]\naccordion-padding = 55 # retain\n";
        let updated = desktop.set(raw, "accordion-padding", 66i64.into())?;
        assert_eq!(updated, raw.replace("55", "66"));
        assert_eq!(desktop.parse(&updated)?.accordion_padding, 66);
        assert_eq!(KDE.parse(&updated)?.accordion_padding, 44);
        let cmd = desktop.dialog_command(&["--menu", "Choose", "layout", "Tiles"])?;
        assert_eq!(cmd.get_program(), "/usr/bin/zenity");
        assert!(cmd.get_args().any(|arg| arg == "--print-column=1"));
        let cmd = desktop.editor_command("nvim -c 'set number'", Path::new("/tmp/a b"))?;
        assert_eq!(cmd.get_program(), "/usr/bin/gnome-terminal");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["--wait", "--", "nvim", "-c", "set number", "/tmp/a b"]
        );
        Ok(())
    }

    #[test]
    fn retains_private_draft_on_invalid_toml_and_stale_save() -> Result<()> {
        let home = io(tempfile::tempdir())?;
        let path = home.path().join("active.toml");
        io(fs::write(&path, "config-version = 2\n"))?;
        let doc = Document::open(Some(&path), true, false)?;
        for text in [
            "invalid = [",
            "config-version = 2\naccordion-padding = 46\n",
        ] {
            let dir = io(tempfile::tempdir_in(home.path()))?;
            let draft = dir.path().join("aerogrid.toml");
            io(fs::write(&draft, text))?;
            if text.starts_with("config") {
                io(fs::write(&path, "# concurrent edit\n"))?;
            }
            let Err(error) = KDE.apply_draft(&doc, dir) else {
                return Err("invalid or stale draft was applied".into());
            };
            assert!(draft.is_file(), "lost draft on {error}");
            assert_eq!(io(fs::read_to_string(&draft))?, text);
            assert!(error.contains(&draft.display().to_string()));
        }
        assert_eq!(io(fs::read_to_string(path))?, "# concurrent edit\n");
        Ok(())
    }

    #[test]
    fn saves_only_effective_layer_and_rejects_a_racing_writer() -> Result<()> {
        let dir = io(tempfile::tempdir())?;
        let path = dir.path().join("custom config.toml");
        let link = dir.path().join("symlink.toml");
        let raw = "config-version = 2\naccordion-padding = 11\n[os.linux]\naccordion-padding = 22\n[os.linux.wayland]\naccordion-padding = 33\n[os.linux.kde]\naccordion-padding = 44 # keep\n";
        io(fs::write(&path, raw))?;
        io(std::os::unix::fs::symlink(&path, &link))?;
        let doc = Document::open(Some(&link), true, false)?;
        assert_eq!(KDE.parse(raw)?.accordion_padding, 44);
        let updated = KDE.set(raw, "accordion-padding", 55i64.into())?;
        assert_eq!(updated, raw.replace("44", "55"));
        assert!(!KDE.save(&doc, raw)?);
        assert!(KDE.save(&doc, "unknown-option = true").is_err());
        assert_eq!(io(fs::read_to_string(&path))?, raw);
        assert!(KDE.save(&doc, &updated)?);
        assert!(link.is_symlink());
        assert_eq!(
            KDE.parse(&io(fs::read_to_string(&link))?)?
                .accordion_padding,
            55
        );
        io(fs::write(&path, "# edited elsewhere\n"))?;
        assert!(KDE.save(&doc, &updated).is_err());
        assert_eq!(io(fs::read_to_string(&path))?, "# edited elsewhere\n");
        Ok(())
    }

    #[test]
    fn preserves_bindings_and_passes_editor_arguments_without_shell_interpretation() -> Result<()> {
        let raw = "config-version = 2\n[mode.main.binding]\nalt-h = 'focus left' # keep\n";
        let edited = KDE.set(raw, "auto-reload-config", true.into())?;
        assert!(edited.contains("alt-h = 'focus left' # keep"));
        assert!(KDE.parse(&edited)?.auto_reload_config);
        let file = Path::new("/tmp/a b;$(false).toml");
        let command = KDE.editor_command("nvim -c 'set number'", file)?;
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--separate",
                "-e",
                "nvim",
                "-c",
                "set number",
                "/tmp/a b;$(false).toml"
            ]
        );
        assert!(KDE.editor_command("vim 'invalid", file).is_err());
        assert!(KDE.editor_command("--help", file).is_err());
        Ok(())
    }
}
