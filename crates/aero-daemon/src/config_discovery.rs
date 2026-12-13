//! Startup and reload configuration file discovery matching upstream `ConfigFile.swift` (`TDD.md §4.1`).
//!
//! Precedence:
//! 1. Explicit `--config-path <path>` (always selected; caller fails fatally if unreadable).
//! 2. Standard candidate probe:
//!    - Unix (macOS & Linux):
//!      - `$HOME/.aerospace.toml` (falling back to `getpwuid_r` when `HOME` is unset/empty)
//!      - `${XDG_CONFIG_HOME:-$HOME/.config}/aerospace/aerospace.toml` (relative `XDG_CONFIG_HOME` ignored per XDG spec)
//!    - Windows:
//!      - `%USERPROFILE%\.aerospace.toml`
//!      - `%APPDATA%\aerospace\aerospace.toml`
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
}

/// Runs configuration discovery and reads the resolved TOML file (or embedded default) off-Brain.
pub fn load_config_source_blocking(explicit: Option<&Path>) -> Result<LoadedConfigSource, String> {
    match discover_config_file_from_env(explicit) {
        ConfigDiscovery::DefaultEmbedded => {
            let raw_toml = aero_config::DEFAULT_CONFIG_TOML.to_owned();
            let content_hash = *blake3::hash(raw_toml.as_bytes()).as_bytes();
            Ok(LoadedConfigSource {
                raw_toml,
                active_path: None,
                content_hash,
            })
        }
        ConfigDiscovery::Ambiguous(candidates) => {
            Err(ConfigDiscovery::format_ambiguous_error(&candidates))
        }
        ConfigDiscovery::File(path) => {
            let abs = std::path::absolute(&path).unwrap_or(path);
            let raw_toml = fs::read_to_string(&abs)
                .map_err(|err| format!("Failed to read config file '{}': {err}", abs.display()))?;
            let content_hash = *blake3::hash(raw_toml.as_bytes()).as_bytes();
            Ok(LoadedConfigSource {
                raw_toml,
                active_path: Some(abs),
                content_hash,
            })
        }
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

    let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
    let non_empty_home = home.filter(|p| !p.as_os_str().is_empty());
    let valid_xdg = xdg_config_home.filter(|p| !p.as_os_str().is_empty() && p.is_absolute());

    if let Some(h) = non_empty_home {
        candidates.push(h.join(".aerospace.toml"));
    }
    let xdg_base = valid_xdg
        .map(Path::to_path_buf)
        .or_else(|| non_empty_home.map(|h| h.join(".config")));
    if let Some(base) = xdg_base {
        let xdg_cfg = base.join("aerospace").join("aerospace.toml");
        if !candidates.contains(&xdg_cfg) {
            candidates.push(xdg_cfg);
        }
    }

    select_existing_candidates(candidates)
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

    let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
    let non_empty_profile = userprofile.filter(|p| !p.as_os_str().is_empty());
    let valid_appdata = appdata.filter(|p| !p.as_os_str().is_empty() && p.is_absolute());

    if let Some(up) = non_empty_profile {
        candidates.push(up.join(".aerospace.toml"));
    }
    if let Some(ad) = valid_appdata {
        let appdata_cfg = ad.join("aerospace").join("aerospace.toml");
        if !candidates.contains(&appdata_cfg) {
            candidates.push(appdata_cfg);
        }
    }

    select_existing_candidates(candidates)
}

fn select_existing_candidates(candidates: Vec<PathBuf>) -> ConfigDiscovery {
    let existing: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_file()))
        .collect();

    match existing.len() {
        0 => ConfigDiscovery::DefaultEmbedded,
        1 => ConfigDiscovery::File(existing.into_iter().next().unwrap_or_default()),
        _ => ConfigDiscovery::Ambiguous(existing),
    }
}

/// Discovers the configuration file using the live process environment (and POSIX `getpwuid_r`
/// fallback on Unix when `HOME` is scrubbed by `launchd` / `systemd`).
#[must_use]
pub fn discover_config_file_from_env(explicit: Option<&Path>) -> ConfigDiscovery {
    if let Some(path) = explicit {
        return ConfigDiscovery::File(path.to_path_buf());
    }

    #[cfg(windows)]
    {
        let userprofile = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let appdata = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        discover_config_file_windows(None, userprofile.as_deref(), appdata.as_deref())
    }

    #[cfg(unix)]
    {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| aero_ipc::unix_sec::resolve_current_user_home_dir().ok());
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        discover_config_file(None, home.as_deref(), xdg.as_deref())
    }

    #[cfg(not(any(unix, windows)))]
    {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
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
        let dotfile = home.join(".aerospace.toml");
        let default_xdg_cfg = home
            .join(".config")
            .join("aerospace")
            .join("aerospace.toml");
        let custom_xdg_cfg = xdg.join("aerospace").join("aerospace.toml");
        assert!(fs::create_dir_all(home.join(".config").join("aerospace")).is_ok());
        assert!(fs::create_dir_all(xdg.join("aerospace")).is_ok());

        // 1. Only `~/.aerospace.toml` exists.
        assert!(fs::write(&dotfile, "config-version = 2\n").is_ok());
        assert_eq!(
            discover_config_file(None, Some(&home), None),
            ConfigDiscovery::File(dotfile.clone())
        );

        // 2. Both `~/.aerospace.toml` and `~/.config/aerospace/aerospace.toml` exist -> Ambiguous!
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
        let default_xdg_cfg = home
            .join(".config")
            .join("aerospace")
            .join("aerospace.toml");
        assert!(fs::create_dir_all(home.join(".config").join("aerospace")).is_ok());
        assert!(fs::write(&default_xdg_cfg, "config-version = 2\n").is_ok());

        // Relative XDG_CONFIG_HOME must be ignored per XDG spec, falling back to `$HOME/.config`.
        assert_eq!(
            discover_config_file(None, Some(&home), Some(Path::new("relative/xdg"))),
            ConfigDiscovery::File(default_xdg_cfg)
        );

        // A directory placed at `~/.aerospace.toml` must NOT count as a config file.
        let home2 = tmp.path().join("home2");
        assert!(fs::create_dir_all(home2.join(".aerospace.toml")).is_ok());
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
        let dotfile = profile.join(".aerospace.toml");
        let appdata_cfg = appdata.join("aerospace").join("aerospace.toml");
        assert!(fs::create_dir_all(&profile).is_ok());
        assert!(fs::create_dir_all(appdata.join("aerospace")).is_ok());

        assert_eq!(
            discover_config_file_windows(None, Some(&profile), Some(&appdata)),
            ConfigDiscovery::DefaultEmbedded
        );

        // `%APPDATA%\aerospace\aerospace.toml` alone.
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

        // Both `%USERPROFILE%\.aerospace.toml` and `%APPDATA%\aerospace\aerospace.toml` -> Ambiguous!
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

        let target = dotfiles.join("aerospace.toml");
        assert!(fs::write(&target, "config-version = 2\n").is_ok());
        let link = home.join(".aerospace.toml");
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
