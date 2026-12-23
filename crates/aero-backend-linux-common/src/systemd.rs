//! `systemd --user` unit generation, escaping, structural validation, and `start-at-login`
//! synchronization (`TDD.md §8.3, §11`, `R2-H9`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use aero_platform::PlatformError;

use crate::volume::run_bounded_command;

/// Canonical `systemd --user` service unit name (`TDD.md §11`).
pub const SYSTEMD_UNIT_NAME: &str = "aerogrid.service";
/// Bounded timeout for `systemctl --user` commands (`3.0 s`, `TDD.md §8.3`).
pub const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(3);

/// Escapes an `ExecStart` argument for `systemd` (`%` -> `%%`, `$` -> `$$`, `\` -> `\\`, `"` -> `\"`)
/// and wraps it in double quotes so paths containing spaces, `$`, or `%` never misparse (`R2-H9`).
pub fn escape_systemd_exec_arg(arg: &str) -> Result<String, String> {
    if arg.is_empty() {
        return Err("systemd ExecStart path cannot be empty".to_owned());
    }
    if arg.chars().any(char::is_control) {
        return Err("systemd ExecStart path contains forbidden control characters".to_owned());
    }
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

/// Renders the canonical `aerogrid.service` `systemd --user` unit file (`TDD.md §11`).
///
/// Strictly places `StartLimitIntervalSec=60s` and `StartLimitBurst=3` inside `[Unit]` (systemd
/// silently ignores those directives inside `[Service]`, `R2-H9`).
pub fn render_systemd_user_unit(daemon_exe: &Path) -> Result<String, String> {
    let raw = daemon_exe
        .to_str()
        .ok_or_else(|| "daemon executable path is not valid UTF-8".to_owned())?;
    // Strictly validate POSIX `/`-rooted path rather than host `Path::is_absolute()`, so this
    // pure renderer behaves identically on Linux, macOS, and Windows CI (`R2-C2`).
    if !raw.starts_with('/') {
        return Err(format!(
            "systemd ExecStart path must be an absolute POSIX path starting with '/', got '{raw}'"
        ));
    }
    let escaped = escape_systemd_exec_arg(raw)?;
    Ok(format!(
        "[Unit]\n\
         Description=AeroGrid tiling window manager daemon\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         StartLimitIntervalSec=60s\n\
         StartLimitBurst=3\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={escaped}\n\
         Restart=on-failure\n\
         RestartSec=5s\n\
         TimeoutStopSec=5s\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n"
    ))
}

/// Validates that a `systemd --user` unit file places `StartLimitIntervalSec` and
/// `StartLimitBurst` strictly inside `[Unit]` (never `[Service]`) and defines `[Service]` and
/// `[Install]` with `WantedBy=graphical-session.target` (`R2-H9`).
pub fn validate_systemd_unit_text(unit: &str) -> Result<(), String> {
    let mut section = String::new();
    let mut has_unit_interval = false;
    let mut has_unit_burst = false;
    let mut has_exec_start = false;
    let mut has_wanted_by = false;

    for (idx, raw_line) in unit.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            line.clone_into(&mut section);
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        let line_no = idx + 1;

        match key {
            "StartLimitIntervalSec" => {
                if section != "[Unit]" {
                    return Err(format!(
                        "line {line_no}: StartLimitIntervalSec must be inside [Unit], found in {section}"
                    ));
                }
                has_unit_interval = !val.is_empty();
            }
            "StartLimitBurst" => {
                if section != "[Unit]" {
                    return Err(format!(
                        "line {line_no}: StartLimitBurst must be inside [Unit], found in {section}"
                    ));
                }
                has_unit_burst = !val.is_empty();
            }
            "ExecStart" if section == "[Service]" => {
                has_exec_start = !val.is_empty();
            }
            "WantedBy" if section == "[Install]" && val == "graphical-session.target" => {
                has_wanted_by = true;
            }
            _ => {}
        }
    }

    if !has_unit_interval {
        return Err("missing StartLimitIntervalSec inside [Unit]".to_owned());
    }
    if !has_unit_burst {
        return Err("missing StartLimitBurst inside [Unit]".to_owned());
    }
    if !has_exec_start {
        return Err("missing ExecStart inside [Service]".to_owned());
    }
    if !has_wanted_by {
        return Err("missing WantedBy=graphical-session.target inside [Install]".to_owned());
    }
    Ok(())
}

/// Resolves `(config_base, systemd_user_dir)` (`~/.config` + `systemd/user`, honoring
/// `XDG_CONFIG_HOME` when absolute).
fn resolve_systemd_config_base() -> Result<PathBuf, PlatformError> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Ok(p);
        }
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            PlatformError::OsError("HOME is unset or non-absolute for systemd user dir".to_owned())
        })?;
    Ok(home.join(".config"))
}

/// Resolves `~/.config/systemd/user` (honoring `XDG_CONFIG_HOME` when absolute).
pub fn resolve_systemd_user_dir() -> Result<PathBuf, PlatformError> {
    Ok(resolve_systemd_config_base()?.join("systemd").join("user"))
}

/// Synchronizes `start-at-login` via `systemd --user` (`TDD.md §8.3`, `R2-H9`).
///
/// Strictly NEVER passes `--now` to `systemctl --user enable|disable` (passing `--now` from inside
/// the running daemon would deadlock or kill the caller!).
pub fn set_login_item_systemd_blocking(
    enabled: bool,
    daemon_exe: &Path,
) -> Result<bool, PlatformError> {
    let config_base = resolve_systemd_config_base()?;
    let unit_dir = config_base.join("systemd").join("user");
    let unit_path = unit_dir.join(SYSTEMD_UNIT_NAME);

    if enabled {
        let unit_text = render_systemd_user_unit(daemon_exe).map_err(PlatformError::OsError)?;
        write_unit_file_safe(&config_base, &unit_dir, &unit_path, &unit_text)?;
        run_systemctl(&["--user", "daemon-reload"])?;
        run_systemctl(&["--user", "enable", SYSTEMD_UNIT_NAME])?;
        Ok(true)
    } else {
        if unit_path.exists() {
            // Best-effort disable before removing unit symlink/file.
            let _ = run_systemctl(&["--user", "disable", SYSTEMD_UNIT_NAME]);
            if let Ok(meta) = std::fs::symlink_metadata(&unit_path) {
                if !meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&unit_path);
                }
            }
            let _ = run_systemctl(&["--user", "daemon-reload"]);
        } else {
            let _ = run_systemctl(&["--user", "disable", SYSTEMD_UNIT_NAME]);
        }
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn write_unit_file_safe(
    config_base: &Path,
    _unit_dir: &Path,
    unit_path: &Path,
    contents: &str,
) -> Result<(), PlatformError> {
    use rustix::fs::Mode;

    let dir_mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
    let file_mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH;
    let dir_fd =
        crate::fs_sec::linux::open_dir_chain_nofollow(config_base, &["systemd", "user"], dir_mode)
            .map_err(|err| {
                PlatformError::OsError(format!(
                    "failed to securely open systemd user dir under '{}': {err}",
                    config_base.display()
                ))
            })?;
    crate::fs_sec::linux::write_atomic_file_in_dirfd(
        &dir_fd,
        SYSTEMD_UNIT_NAME,
        file_mode,
        contents.as_bytes(),
    )
    .map_err(|err| {
        PlatformError::OsError(format!(
            "failed to install systemd unit '{}': {err}",
            unit_path.display()
        ))
    })
}

#[cfg(not(target_os = "linux"))]
fn write_unit_file_safe(
    _config_base: &Path,
    unit_dir: &Path,
    unit_path: &Path,
    contents: &str,
) -> Result<(), PlatformError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NON_LINUX_SEQ: AtomicU64 = AtomicU64::new(1);

    std::fs::create_dir_all(unit_dir).map_err(|err| {
        PlatformError::OsError(format!(
            "failed to create systemd user dir '{}': {err}",
            unit_dir.display()
        ))
    })?;
    if let Ok(meta) = std::fs::symlink_metadata(unit_path) {
        if meta.file_type().is_symlink() {
            return Err(PlatformError::OsError(format!(
                "refusing to overwrite symlink systemd unit '{}'",
                unit_path.display()
            )));
        }
    }
    let seq = NON_LINUX_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = unit_dir.join(format!(
        ".{SYSTEMD_UNIT_NAME}.tmp.{}.{seq}",
        std::process::id()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, contents.as_bytes()))
        .map_err(|err| {
            PlatformError::OsError(format!(
                "failed to write temp systemd unit '{}': {err}",
                tmp_path.display()
            ))
        })?;
    if let Err(err) = std::fs::rename(&tmp_path, unit_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(PlatformError::OsError(format!(
            "failed to install systemd unit '{}': {err}",
            unit_path.display()
        )));
    }
    Ok(())
}

fn run_systemctl(args: &[&str]) -> Result<(), PlatformError> {
    let out = run_bounded_command("systemctl", args, SYSTEMCTL_TIMEOUT)
        .map_err(|err| PlatformError::OsError(format!("systemctl {args:?} failed: {err}")))?;
    if out.success {
        Ok(())
    } else {
        Err(PlatformError::OsError(format!(
            "systemctl {} failed (exit {:?}): {}",
            args.join(" "),
            out.exit_code,
            out.stderr.trim()
        )))
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_rendering_escapes_percent_and_spaces_and_passes_validation() {
        let rendered = render_systemd_user_unit(Path::new("/opt/My Apps/100%/aerogrid-daemon"))
            .expect("valid absolute path");
        assert!(rendered.contains("ExecStart=\"/opt/My Apps/100%%/aerogrid-daemon\""));
        validate_systemd_unit_text(&rendered).expect("rendered unit must pass validation");
    }

    #[test]
    fn systemd_unit_validator_rejects_start_limit_in_service_section() {
        let bad = "[Unit]\n\
                   Description=Bad\n\
                   [Service]\n\
                   ExecStart=/usr/bin/aerogrid-daemon\n\
                   StartLimitIntervalSec=60s\n\
                   StartLimitBurst=3\n\
                   [Install]\n\
                   WantedBy=graphical-session.target\n";
        let err = validate_systemd_unit_text(bad).expect_err("must reject StartLimit in [Service]");
        assert!(err.contains("[Unit]"));
    }

    #[test]
    fn escape_systemd_rejects_control_chars_and_relative_paths() {
        assert!(escape_systemd_exec_arg("/bin/foo\nbar").is_err());
        assert!(escape_systemd_exec_arg("/bin/foo\tbar").is_err());
        assert!(escape_systemd_exec_arg("/bin/foo\x1bbar").is_err());
        assert_eq!(
            escape_systemd_exec_arg("/opt/$HOME/100%/aerogrid-daemon").expect("escape"),
            "\"/opt/$$HOME/100%%/aerogrid-daemon\""
        );
        assert!(render_systemd_user_unit(Path::new("relative/aerogrid-daemon")).is_err());
        assert!(
            render_systemd_user_unit(Path::new("C:\\Program Files\\aerogrid-daemon.exe")).is_err()
        );
    }
}
