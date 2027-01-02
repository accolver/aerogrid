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
/// Maximum size in bytes accepted when inspecting a pre-existing symlinked `aerogrid.service` unit.
const MAX_SYSTEMD_UNIT_BYTES: u64 = 64 * 1024;
const MAX_SYSTEMD_UNIT_LEN: usize = 64 * 1024;
/// Expected executable basename for managed `aerogrid.service` `ExecStart=` directives.
const EXPECTED_DAEMON_BASENAME: &str = "aerogrid-daemon";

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
            if let Ok(meta) = std::fs::symlink_metadata(&unit_path)
                && !meta.file_type().is_symlink()
            {
                let _ = std::fs::remove_file(&unit_path);
            }
            let _ = run_systemctl(&["--user", "daemon-reload"]);
        } else {
            let _ = run_systemctl(&["--user", "disable", SYSTEMD_UNIT_NAME]);
        }
        Ok(false)
    }
}

/// Extracts the executable path token from a non-empty systemd `ExecStart=` value,
/// stripping leading systemd command prefixes (`-`, `@`, `+`, `!`, `:`) and honoring
/// single quotes, double quotes, and backslash escapes.
fn parse_systemd_exec_start_executable(val: &str) -> Result<String, String> {
    let rest = val
        .trim_start_matches(['-', '@', '+', '!', ':'])
        .trim_start();
    if rest.is_empty() {
        return Err("empty ExecStart command".to_owned());
    }

    let mut token = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = rest.chars();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else if ch == '\\' {
                let esc = chars
                    .next()
                    .ok_or_else(|| "unterminated escape in ExecStart".to_owned())?;
                token.push(esc);
            } else {
                token.push(ch);
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                let esc = chars
                    .next()
                    .ok_or_else(|| "unterminated escape in ExecStart".to_owned())?;
                token.push(esc);
            } else {
                token.push(ch);
            }
        } else if ch.is_whitespace() {
            break;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\\' {
            let esc = chars
                .next()
                .ok_or_else(|| "unterminated escape in ExecStart".to_owned())?;
            token.push(esc);
        } else {
            token.push(ch);
        }
    }

    if in_single || in_double {
        return Err("unterminated quote in ExecStart".to_owned());
    }
    if token.is_empty() {
        return Err("empty ExecStart executable token".to_owned());
    }
    Ok(token)
}

/// Validates that a pre-existing symlinked `aerogrid.service` unit file is a legitimate
/// user/package-managed `AeroGrid` unit before preserving it untouched.
fn validate_managed_symlink_unit_text(unit: &str) -> Result<(), String> {
    let mut section = String::new();
    let mut has_service_section = false;
    let mut exec_start_count: usize = 0;
    let mut has_wanted_by = false;

    for (idx, raw_line) in unit.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            line.clone_into(&mut section);
            if section == "[Service]" {
                has_service_section = true;
            }
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        let line_no = idx + 1;

        match key {
            "StartLimitIntervalSec" | "StartLimitBurst" if section != "[Unit]" => {
                return Err(format!(
                    "line {line_no}: {key} must be inside [Unit], found in {section}"
                ));
            }
            "ExecStart" if section == "[Service]" && val.is_empty() => {
                exec_start_count = 0;
            }
            "ExecStart" if section == "[Service]" && !val.is_empty() => {
                let exe = parse_systemd_exec_start_executable(val)
                    .map_err(|reason| format!("line {line_no}: invalid ExecStart: {reason}"))?;
                let basename = (!exe.ends_with('/'))
                    .then(|| {
                        Path::new(&exe)
                            .file_name()
                            .and_then(std::ffi::OsStr::to_str)
                    })
                    .flatten();
                if basename != Some(EXPECTED_DAEMON_BASENAME) {
                    return Err(format!(
                        "line {line_no}: ExecStart executable '{exe}' does not target '{EXPECTED_DAEMON_BASENAME}'"
                    ));
                }
                exec_start_count += 1;
            }
            "WantedBy" if section == "[Install]" && !val.is_empty() => {
                has_wanted_by = true;
            }
            _ => {}
        }
    }

    if !has_service_section {
        return Err("missing [Service] section".to_owned());
    }
    if exec_start_count == 0 {
        return Err("missing non-empty ExecStart inside [Service]".to_owned());
    }
    if !has_wanted_by {
        return Err("missing non-empty WantedBy inside [Install]".to_owned());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_existing_unit_symlink_linux(
    dir_fd: &std::os::fd::OwnedFd,
    unit_path: &Path,
) -> Result<(), PlatformError> {
    use std::io::Read as _;

    use rustix::fs::{Mode, OFlags, fstat, openat};

    let fd = openat(
        dir_fd,
        SYSTEMD_UNIT_NAME,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': failed to open target: {err}",
            unit_path.display()
        ))
    })?;

    let st = fstat(&fd).map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': failed to fstat target: {err}",
            unit_path.display()
        ))
    })?;
    // `S_IFMT == 0o170000`, `S_IFREG == 0o100000`
    if (st.st_mode & 0o170_000) != 0o100_000 {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target is not a regular file",
            unit_path.display()
        )));
    }
    if !u64::try_from(st.st_size).is_ok_and(|sz| sz <= MAX_SYSTEMD_UNIT_BYTES) {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target exceeds {MAX_SYSTEMD_UNIT_BYTES} bytes",
            unit_path.display()
        )));
    }

    let file = std::fs::File::from(fd);
    let mut buf = Vec::new();
    file.take(MAX_SYSTEMD_UNIT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| {
            PlatformError::OsError(format!(
                "refusing symlink systemd unit '{}': failed to read target: {err}",
                unit_path.display()
            ))
        })?;
    if buf.len() > MAX_SYSTEMD_UNIT_LEN {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target exceeds {MAX_SYSTEMD_UNIT_BYTES} bytes",
            unit_path.display()
        )));
    }
    let text = std::str::from_utf8(&buf).map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target is not valid UTF-8: {err}",
            unit_path.display()
        ))
    })?;
    validate_managed_symlink_unit_text(text).map_err(|reason| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': {reason}",
            unit_path.display()
        ))
    })
}

#[cfg(target_os = "linux")]
fn write_unit_file_safe(
    config_base: &Path,
    _unit_dir: &Path,
    unit_path: &Path,
    contents: &str,
) -> Result<(), PlatformError> {
    use rustix::fs::{AtFlags, Mode, statat};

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

    match statat(&dir_fd, SYSTEMD_UNIT_NAME, AtFlags::SYMLINK_NOFOLLOW) {
        // `S_IFMT == 0o170000`, `S_IFLNK == 0o120000`
        Ok(st) if (st.st_mode & 0o170_000) == 0o120_000 => {
            return validate_existing_unit_symlink_linux(&dir_fd, unit_path);
        }
        Ok(_) | Err(rustix::io::Errno::NOENT) => {}
        Err(err) => {
            return Err(PlatformError::OsError(format!(
                "failed to stat systemd unit '{}': {err}",
                unit_path.display()
            )));
        }
    }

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
fn validate_existing_unit_symlink_fallback(unit_path: &Path) -> Result<(), PlatformError> {
    use std::io::Read as _;

    // Pre-check target via `stat` (does not open or block on FIFOs).
    let target_meta = std::fs::metadata(unit_path).map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': failed to stat target: {err}",
            unit_path.display()
        ))
    })?;
    if !target_meta.is_file() {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target is not a regular file",
            unit_path.display()
        )));
    }
    if target_meta.len() > MAX_SYSTEMD_UNIT_BYTES {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target exceeds {MAX_SYSTEMD_UNIT_BYTES} bytes",
            unit_path.display()
        )));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        const O_NONBLOCK_BSD_DARWIN: i32 = 0x0004;
        opts.custom_flags(O_NONBLOCK_BSD_DARWIN);
    }

    let file = opts.open(unit_path).map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': failed to open target: {err}",
            unit_path.display()
        ))
    })?;
    let fd_meta = file.metadata().map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': failed to fstat target: {err}",
            unit_path.display()
        ))
    })?;
    if !fd_meta.is_file() {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target is not a regular file",
            unit_path.display()
        )));
    }
    if fd_meta.len() > MAX_SYSTEMD_UNIT_BYTES {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target exceeds {MAX_SYSTEMD_UNIT_BYTES} bytes",
            unit_path.display()
        )));
    }

    let mut buf = Vec::new();
    file.take(MAX_SYSTEMD_UNIT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| {
            PlatformError::OsError(format!(
                "refusing symlink systemd unit '{}': failed to read target: {err}",
                unit_path.display()
            ))
        })?;
    if buf.len() > MAX_SYSTEMD_UNIT_LEN {
        return Err(PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target exceeds {MAX_SYSTEMD_UNIT_BYTES} bytes",
            unit_path.display()
        )));
    }
    let text = std::str::from_utf8(&buf).map_err(|err| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': target is not valid UTF-8: {err}",
            unit_path.display()
        ))
    })?;
    validate_managed_symlink_unit_text(text).map_err(|reason| {
        PlatformError::OsError(format!(
            "refusing symlink systemd unit '{}': {reason}",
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
    if let Ok(meta) = std::fs::symlink_metadata(unit_path)
        && meta.file_type().is_symlink()
    {
        return validate_existing_unit_symlink_fallback(unit_path);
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

    #[test]
    fn write_unit_file_safe_creates_and_overwrites_regular_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_base = tmp.path().join("config");
        let unit_dir = config_base.join("systemd").join("user");
        let unit_path = unit_dir.join(SYSTEMD_UNIT_NAME);

        let v1 = render_systemd_user_unit(Path::new("/usr/bin/aerogrid-daemon")).expect("v1");
        write_unit_file_safe(&config_base, &unit_dir, &unit_path, &v1).expect("create regular");
        assert_eq!(std::fs::read_to_string(&unit_path).expect("read v1"), v1);

        let v2 = render_systemd_user_unit(Path::new("/usr/local/bin/aerogrid-daemon")).expect("v2");
        write_unit_file_safe(&config_base, &unit_dir, &unit_path, &v2).expect("overwrite regular");
        assert_eq!(std::fs::read_to_string(&unit_path).expect("read v2"), v2);
    }

    #[cfg(unix)]
    #[test]
    fn write_unit_file_safe_preserves_valid_homebrew_symlink_untouched() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_base = tmp.path().join("config");
        let unit_dir = config_base.join("systemd").join("user");
        std::fs::create_dir_all(&unit_dir).expect("create unit dir");
        let unit_path = unit_dir.join(SYSTEMD_UNIT_NAME);

        let brew_unit = "[Unit]\n\
                         Description=AeroGrid daemon (Homebrew)\n\
                         \n\
                         [Service]\n\
                         ExecStart=/home/linuxbrew/.linuxbrew/opt/aerogrid/bin/aerogrid-daemon\n\
                         Restart=on-failure\n\
                         \n\
                         [Install]\n\
                         WantedBy=graphical-session.target\n";
        let target_path = tmp.path().join("brew-aerogrid.service");
        std::fs::write(&target_path, brew_unit).expect("write brew unit");
        symlink(&target_path, &unit_path).expect("symlink brew unit");

        let rendered =
            render_systemd_user_unit(Path::new("/usr/bin/aerogrid-daemon")).expect("render");
        write_unit_file_safe(&config_base, &unit_dir, &unit_path, &rendered)
            .expect("valid symlink must be preserved");

        assert!(
            std::fs::symlink_metadata(&unit_path)
                .expect("lstat")
                .file_type()
                .is_symlink(),
            "unit path must remain a symlink"
        );
        assert_eq!(
            std::fs::read_link(&unit_path).expect("read_link"),
            target_path
        );
        assert_eq!(
            std::fs::read_to_string(&target_path).expect("read target"),
            brew_unit
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_unit_file_safe_rejects_spoofed_non_unit_dir_dangling_and_oversized_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_base = tmp.path().join("config");
        let unit_dir = config_base.join("systemd").join("user");
        std::fs::create_dir_all(&unit_dir).expect("create unit dir");
        let unit_path = unit_dir.join(SYSTEMD_UNIT_NAME);
        let rendered =
            render_systemd_user_unit(Path::new("/usr/bin/aerogrid-daemon")).expect("render");

        // 1. Spoofed ExecStart with aerogrid-daemon only in a trailing comment.
        let spoofed = tmp.path().join("spoofed.service");
        std::fs::write(
            &spoofed,
            "[Unit]\nDescription=Evil\n[Service]\nExecStart=/bin/sh -c \"evil\" # aerogrid-daemon\n[Install]\nWantedBy=default.target\n",
        )
        .expect("write spoofed");
        symlink(&spoofed, &unit_path).expect("symlink spoofed");
        assert!(write_unit_file_safe(&config_base, &unit_dir, &unit_path, &rendered).is_err());
        std::fs::remove_file(&unit_path).expect("rm spoofed link");

        // 2. Non-unit plain text.
        let plain = tmp.path().join("plain.txt");
        std::fs::write(&plain, "hello world aerogrid-daemon\n").expect("write plain");
        symlink(&plain, &unit_path).expect("symlink plain");
        assert!(write_unit_file_safe(&config_base, &unit_dir, &unit_path, &rendered).is_err());
        std::fs::remove_file(&unit_path).expect("rm plain link");

        // 3. Symlink to directory.
        let dir_target = tmp.path().join("a-dir");
        std::fs::create_dir_all(&dir_target).expect("mkdir target");
        symlink(&dir_target, &unit_path).expect("symlink dir");
        assert!(write_unit_file_safe(&config_base, &unit_dir, &unit_path, &rendered).is_err());
        std::fs::remove_file(&unit_path).expect("rm dir link");

        // 4. Dangling symlink.
        symlink(tmp.path().join("does-not-exist.service"), &unit_path).expect("symlink dangling");
        assert!(write_unit_file_safe(&config_base, &unit_dir, &unit_path, &rendered).is_err());
        std::fs::remove_file(&unit_path).expect("rm dangling link");

        // 5. Oversized (>64 KiB) file.
        let oversized = tmp.path().join("oversized.service");
        let mut big = String::from(
            "[Unit]\nDescription=Big\n[Service]\nExecStart=/usr/bin/aerogrid-daemon\n[Install]\nWantedBy=graphical-session.target\n#",
        );
        big.push_str(&"a".repeat(MAX_SYSTEMD_UNIT_LEN + 64));
        std::fs::write(&oversized, big).expect("write oversized");
        symlink(&oversized, &unit_path).expect("symlink oversized");
        assert!(write_unit_file_safe(&config_base, &unit_dir, &unit_path, &rendered).is_err());
        std::fs::remove_file(&unit_path).expect("rm oversized link");
    }

    #[test]
    fn managed_symlink_unit_validator_handles_prefixes_quotes_and_multiple_exec_starts() {
        let quoted_prefixed = "[Service]\n\
                               ExecStart=\n\
                               ExecStart=-\"/opt/My Apps/aerogrid-daemon\" --flag\n\
                               ExecStart='/opt/other/aerogrid-daemon' --arg\n\
                               ExecStart=+/opt/My\\ Apps/aerogrid-daemon\n\
                               [Install]\n\
                               WantedBy=default.target\n";
        validate_managed_symlink_unit_text(quoted_prefixed).expect("valid quoted/prefixed");

        let mixed_second_bad = "[Service]\n\
                                ExecStart=/usr/bin/aerogrid-daemon\n\
                                ExecStart=/bin/sh -c evil\n\
                                [Install]\n\
                                WantedBy=default.target\n";
        assert!(validate_managed_symlink_unit_text(mixed_second_bad).is_err());

        let start_limit_in_service = "[Unit]\n\
                                      Description=Bad\n\
                                      [Service]\n\
                                      ExecStart=/usr/bin/aerogrid-daemon\n\
                                      StartLimitBurst=3\n\
                                      [Install]\n\
                                      WantedBy=default.target\n";
        assert!(validate_managed_symlink_unit_text(start_limit_in_service).is_err());
    }
}
