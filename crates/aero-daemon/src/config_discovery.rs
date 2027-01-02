//! Startup and reload configuration file discovery matching upstream `ConfigFile.swift` (`TDD.md §4.1`).
//!
//! Precedence:
//! 1. Explicit `--config-path <path>` (always selected; caller fails fatally if unreadable).
//! 2. Probe `AeroGrid` locations first, falling back to the legacy `AeroSpace` pair:
//!    - Unix (macOS & Linux):
//!      - `$HOME/.aerogrid.toml` (falling back to `getpwuid_r` when `HOME` is missing or not absolute)
//!      - `${XDG_CONFIG_HOME:-$HOME/.config}/aerogrid/aerogrid.toml` (relative `XDG_CONFIG_HOME` ignored per XDG spec)
//!    - Windows:
//!      - `%USERPROFILE%\.aerogrid.toml`
//!      - `%APPDATA%\aerogrid\aerogrid.toml`
//!    - 0 existing regular files (following valid symlinks) -> [`ConfigDiscovery::DefaultEmbedded`]
//!    - 1 existing file -> [`ConfigDiscovery::File`]
//!    - >= 2 existing files -> [`ConfigDiscovery::Ambiguous`] (fatal error listing all candidates)

use std::fs;
use std::path::{Path, PathBuf};

/// Outcome of configuration discovery (`TDD.md §4.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigDiscovery {
    /// Load this configuration file and record its path for `config --config-path`,
    /// `reload-config`, and `auto-reload-config`.
    File(PathBuf),
    /// No user configuration file exists; synthesize the embedded `default-config.toml`.
    DefaultEmbedded,
    /// Multiple standard configuration files exist simultaneously (fatal upstream error).
    Ambiguous(Vec<PathBuf>),
}

impl ConfigDiscovery {
    /// Formats an upstream-compatible ambiguity diagnostic listing every conflicting config path
    /// (`parseConfig.swift:33-36`).
    #[must_use]
    pub fn format_ambiguous_error(candidates: &[PathBuf]) -> String {
        let mut msg = String::from("Ambiguous config error. Several configs found:");
        for path in candidates {
            msg.push('\n');
            msg.push_str(&path.display().to_string());
        }
        msg
    }
}

/// Result of off-Brain configuration discovery and file read (`TDD.md §4.1, §6.2.2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfigSource {
    /// Raw TOML text (either read from disk or embedded `DEFAULT_CONFIG_TOML`).
    pub raw_toml: String,
    /// Resolved absolute path to the active config file, or `None` when using embedded default.
    pub active_path: Option<PathBuf>,
    /// BLAKE3 digest of `raw_toml` used to detect saves that raced with watcher registration.
    pub content_hash: [u8; 32],
    /// Whether `raw_toml` should layer on top of embedded `DEFAULT_CONFIG_TOML` (`true` for
    /// native `.aerogrid.toml` / `aerogrid.toml`, `false` for embedded default or legacy
    /// `.aerospace.toml` / symlinks targeting one). Computed off-Brain to avoid Brain-thread I/O.
    pub merge_defaults: bool,
}

/// Returns `true` when the on-disk config path should merge on top of embedded
/// `DEFAULT_CONFIG_TOML`. Resolves symlinks via `fs::canonicalize` so a symlink like
/// `~/.aerogrid.toml -> ~/dotfiles/aerospace.toml` stays legacy-standalone, matching
/// `Document::is_legacy()`.
#[must_use]
pub fn should_merge_defaults_for_disk_path(path: Option<&Path>) -> bool {
    let canonical = path.and_then(|p| fs::canonicalize(p).ok());
    aero_config::should_merge_defaults_for_paths(path, canonical.as_deref())
}

/// Runs configuration discovery and reads the resolved TOML file (or embedded default) off-Brain.
pub fn load_config_source_blocking(explicit: Option<&Path>) -> Result<LoadedConfigSource, String> {
    load_source(explicit, None)
}

pub(crate) fn load_source(
    explicit: Option<&Path>,
    limit: Option<u64>,
) -> Result<LoadedConfigSource, String> {
    match discover_config_file_from_env(explicit) {
        ConfigDiscovery::DefaultEmbedded => {
            let raw_toml = aero_config::DEFAULT_CONFIG_TOML.to_owned();
            let content_hash = *blake3::hash(raw_toml.as_bytes()).as_bytes();
            Ok(LoadedConfigSource {
                raw_toml,
                active_path: None,
                content_hash,
                merge_defaults: false,
            })
        }
        ConfigDiscovery::Ambiguous(candidates) => {
            Err(ConfigDiscovery::format_ambiguous_error(&candidates))
        }
        ConfigDiscovery::File(path) => {
            let abs = std::path::absolute(&path).unwrap_or(path);
            let raw_toml = if let Some(max) = limit {
                use std::io::Read;
                let file = open_regular(&abs).map_err(|e| e.to_string())?;
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                if !metadata.is_file() || metadata.len() > max {
                    return Err(format!(
                        "Expected a regular config file of at most {max} bytes (no symlinks)"
                    ));
                }
                let mut raw = String::new();
                file.take(max + 1)
                    .read_to_string(&mut raw)
                    .map_err(|e| e.to_string())?;
                if raw.len() as u64 > max {
                    return Err("Config exceeds size limit".into());
                }
                raw
            } else {
                fs::read_to_string(&abs).map_err(|err| {
                    format!("Failed to read config file '{}': {err}", abs.display())
                })?
            };
            let content_hash = *blake3::hash(raw_toml.as_bytes()).as_bytes();
            let merge_defaults = should_merge_defaults_for_disk_path(Some(&abs));
            Ok(LoadedConfigSource {
                raw_toml,
                active_path: Some(abs),
                content_hash,
                merge_defaults,
            })
        }
    }
}

fn open_regular(path: &Path) -> std::io::Result<fs::File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(std::io::Error::other(
            "Expected a regular config file (no symlinks)",
        ));
    }
    // Check the handle too: a concurrent rename can replace the checked file.
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open};
        let flags =
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
        Ok(open(path, flags, Mode::empty())?.into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }
}

/// Discovers the Unix configuration file from explicit CLI flag plus injected `HOME` and
/// `XDG_CONFIG_HOME` directories (pure path inputs for deterministic unit testing).
///
/// Per the XDG Base Directory Specification, a relative `XDG_CONFIG_HOME` is ignored and falls
/// back to `$HOME/.config` to prevent working-directory hijacking.
#[must_use]
pub fn discover_config_file(
    explicit: Option<&Path>,
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
) -> ConfigDiscovery {
    if let Some(path) = explicit {
        return ConfigDiscovery::File(path.to_path_buf());
    }

    let home = home.filter(|p| !p.as_os_str().is_empty());
    let base = xdg_config_home
        .filter(|p| p.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".config")));
    discover_standard(home, base.as_deref())
}

/// Discovers the Windows configuration file from explicit CLI flag plus injected `USERPROFILE`
/// and `APPDATA` directories (`TDD.md §4.1`).
///
/// Relative `APPDATA` paths are ignored to prevent working-directory hijacking.
#[must_use]
pub fn discover_config_file_windows(
    explicit: Option<&Path>,
    userprofile: Option<&Path>,
    appdata: Option<&Path>,
) -> ConfigDiscovery {
    if let Some(path) = explicit {
        return ConfigDiscovery::File(path.to_path_buf());
    }

    discover_standard(
        userprofile.filter(|p| !p.as_os_str().is_empty()),
        appdata.filter(|p| p.is_absolute()),
    )
}

fn discover_standard(home: Option<&Path>, base: Option<&Path>) -> ConfigDiscovery {
    for name in ["aerogrid", "aerospace"] {
        let candidates = [
            home.map(|p| p.join(format!(".{name}.toml"))),
            base.map(|p| p.join(name).join(format!("{name}.toml"))),
        ];
        let existing: Vec<_> = candidates
            .into_iter()
            .flatten()
            .filter(|path| {
                match fs::metadata(path) {
                    Ok(meta) => meta.is_file(),
                    // Surface permission failures when reading the selected file, while ignoring
                    // absent paths and non-directory intermediates (e.g. a regular file at `~/.config`).
                    Err(e) => !matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ),
                }
            })
            .collect();
        if !existing.is_empty() {
            return select_existing_candidates(existing);
        }
    }
    ConfigDiscovery::DefaultEmbedded
}

fn select_existing_candidates(existing: Vec<PathBuf>) -> ConfigDiscovery {
    match existing.len() {
        0 => ConfigDiscovery::DefaultEmbedded,
        1 => ConfigDiscovery::File(existing.into_iter().next().unwrap_or_default()),
        _ => ConfigDiscovery::Ambiguous(existing),
    }
}

/// Discovery and editor writes must agree even in a scrubbed Settings process.
pub(crate) fn config_home_dir() -> Option<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    #[cfg(unix)]
    let home = home.or_else(|| {
        aero_ipc::unix_sec::resolve_current_user_home_dir()
            .ok()
            .filter(|p| p.is_absolute())
    });
    home
}

/// Discovers the configuration file using the live process environment (and POSIX `getpwuid_r`
/// fallback on Unix when `HOME` is scrubbed by `launchd` / `systemd`).
#[must_use]
pub fn discover_config_file_from_env(explicit: Option<&Path>) -> ConfigDiscovery {
    if let Some(path) = explicit {
        return ConfigDiscovery::File(path.to_path_buf());
    }

    let home = config_home_dir();
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        discover_config_file_windows(None, home.as_deref(), appdata.as_deref())
    }

    #[cfg(not(windows))]
    {
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        discover_config_file(None, home.as_deref(), xdg.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aerogrid_config_wins_without_modifying_existing_dotfiles() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        let legacy = home.join(".aerospace.toml");
        fs::write(&legacy, "legacy")?;
        for discover in [discover_config_file, discover_config_file_windows] {
            let root = tempfile::tempdir()?;
            let native = root.path().join("aerogrid/aerogrid.toml");
            let dot = home.join(".aerogrid.toml");
            let probe = || discover(None, Some(home), Some(root.path()));
            assert_eq!(probe(), ConfigDiscovery::File(legacy.clone()));
            fs::create_dir(root.path().join("aerogrid"))?;
            fs::write(&native, "new")?;
            assert_eq!(probe(), ConfigDiscovery::File(native.clone()));
            fs::write(&dot, "")?;
            assert_eq!(
                probe(),
                ConfigDiscovery::Ambiguous(vec![dot.clone(), native])
            );
            assert_eq!(
                discover(Some(&legacy), Some(home), Some(root.path())),
                ConfigDiscovery::File(legacy.clone())
            );
            fs::remove_file(dot)?;
        }
        assert_eq!(fs::read_to_string(legacy)?, "legacy");
        Ok(())
    }

    #[test]
    fn discovery_returns_default_when_no_config_or_missing_env() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        assert_eq!(
            discover_config_file(None, Some(tmp.path()), None),
            ConfigDiscovery::DefaultEmbedded
        );
        assert_eq!(
            discover_config_file(None, None, None),
            ConfigDiscovery::DefaultEmbedded
        );
        // A regular file at `.config` (NotADirectory) must not block fallback discovery.
        let dot_config = tmp.path().join(".config");
        assert!(fs::write(&dot_config, "not-a-dir").is_ok());
        assert_eq!(
            discover_config_file(None, Some(tmp.path()), None),
            ConfigDiscovery::DefaultEmbedded
        );
        let legacy = tmp.path().join(".aerospace.toml");
        assert!(fs::write(&legacy, "# legacy").is_ok());
        assert_eq!(
            discover_config_file(None, Some(tmp.path()), None),
            ConfigDiscovery::File(legacy)
        );
        assert_eq!(
            discover_config_file(None, Some(Path::new("")), Some(Path::new(""))),
            ConfigDiscovery::DefaultEmbedded
        );
    }

    #[test]
    fn discovery_finds_dotfile_or_xdg_or_flags_ambiguity_and_explicit_override() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let dotfile = home.join(".aerogrid.toml");
        let default_xdg_cfg = home.join(".config").join("aerogrid").join("aerogrid.toml");
        let custom_xdg_cfg = xdg.join("aerogrid").join("aerogrid.toml");
        assert!(fs::create_dir_all(home.join(".config").join("aerogrid")).is_ok());
        assert!(fs::create_dir_all(xdg.join("aerogrid")).is_ok());

        // 1. Only `~/.aerogrid.toml` exists.
        assert!(fs::write(&dotfile, "config-version = 2\n").is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home), None),
            ConfigDiscovery::File(dotfile.clone())
        );

        // 2. Both `~/.aerogrid.toml` and `~/.config/aerogrid/aerogrid.toml` exist -> Ambiguous!
        assert!(fs::write(&default_xdg_cfg, "config-version = 2\n").is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home), None),
            ConfigDiscovery::Ambiguous(vec![dotfile.clone(), default_xdg_cfg.clone()])
        );
        let msg =
            ConfigDiscovery::format_ambiguous_error(&[dotfile.clone(), default_xdg_cfg.clone()]);
        assert_eq!(
            msg,
            format!(
                "Ambiguous config error. Several configs found:\n{}\n{}",
                dotfile.display(),
                default_xdg_cfg.display()
            )
        );

        // 3. Explicit `--config-path` wins even when standard locations are ambiguous.
        let explicit = tmp.path().join("explicit.toml");
        assert_eq!(
            discover_config_file(Some(&explicit), Some(&home), None),
            ConfigDiscovery::File(explicit)
        );

        // 4. Custom absolute `XDG_CONFIG_HOME` overrides `$HOME/.config` fallback.
        assert!(fs::remove_file(&dotfile).is_ok());
        assert!(fs::write(&custom_xdg_cfg, "config-version = 2\n").is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home), Some(&xdg)),
            ConfigDiscovery::File(custom_xdg_cfg)
        );
    }

    #[test]
    fn discovery_ignores_relative_xdg_config_home_and_directories() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let home = tmp.path().join("home");
        let default_xdg_cfg = home.join(".config").join("aerogrid").join("aerogrid.toml");
        assert!(fs::create_dir_all(home.join(".config").join("aerogrid")).is_ok());
        assert!(fs::write(&default_xdg_cfg, "config-version = 2\n").is_ok());

        // Relative XDG_CONFIG_HOME must be ignored per XDG spec, falling back to `$HOME/.config`.
        assert_eq!(
            discover_config_file(None, Some(&home), Some(Path::new("relative/xdg"))),
            ConfigDiscovery::File(default_xdg_cfg)
        );

        // A directory placed at `~/.aerogrid.toml` must NOT count as a config file.
        let home2 = tmp.path().join("home2");
        assert!(fs::create_dir_all(home2.join(".aerogrid.toml")).is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home2), None),
            ConfigDiscovery::DefaultEmbedded
        );
    }

    #[test]
    fn windows_discovery_probes_userprofile_and_appdata_with_ambiguity_and_relative_guard() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let profile = tmp.path().join("Users").join("dev");
        let appdata = tmp.path().join("AppData").join("Roaming");
        let dotfile = profile.join(".aerogrid.toml");
        let appdata_cfg = appdata.join("aerogrid").join("aerogrid.toml");
        assert!(fs::create_dir_all(&profile).is_ok());
        assert!(fs::create_dir_all(appdata.join("aerogrid")).is_ok());

        assert_eq!(
            discover_config_file_windows(None, Some(&profile), Some(&appdata)),
            ConfigDiscovery::DefaultEmbedded
        );

        // `%APPDATA%\aerogrid\aerogrid.toml` alone.
        assert!(fs::write(&appdata_cfg, "config-version = 2\n").is_ok());
        assert_eq!(
            discover_config_file_windows(None, Some(&profile), Some(&appdata)),
            ConfigDiscovery::File(appdata_cfg.clone())
        );

        // Relative `APPDATA` ignored.
        assert_eq!(
            discover_config_file_windows(None, Some(&profile), Some(Path::new("relative/appdata"))),
            ConfigDiscovery::DefaultEmbedded
        );

        // Both `%USERPROFILE%\.aerogrid.toml` and `%APPDATA%\aerogrid\aerogrid.toml` -> Ambiguous!
        assert!(fs::write(&dotfile, "config-version = 2\n").is_ok());
        assert_eq!(
            discover_config_file_windows(None, Some(&profile), Some(&appdata)),
            ConfigDiscovery::Ambiguous(vec![dotfile, appdata_cfg])
        );

        // Explicit `--config-path` wins.
        let explicit = tmp.path().join("override.toml");
        assert_eq!(
            discover_config_file_windows(Some(&explicit), Some(&profile), Some(&appdata)),
            ConfigDiscovery::File(explicit)
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_follows_valid_symlink_and_ignores_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let home = tmp.path().join("home");
        let dotfiles = tmp.path().join("dotfiles");
        assert!(fs::create_dir_all(&home).is_ok());
        assert!(fs::create_dir_all(&dotfiles).is_ok());

        let target = dotfiles.join("aerogrid.toml");
        assert!(fs::write(&target, "config-version = 2\n").is_ok());
        let link = home.join(".aerogrid.toml");
        assert!(symlink(&target, &link).is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home), None),
            ConfigDiscovery::File(link)
        );

        // Remove target -> dangling symlink must NOT match as a file.
        assert!(fs::remove_file(&target).is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home), None),
            ConfigDiscovery::DefaultEmbedded
        );
    }
}
