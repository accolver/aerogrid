//! Rotating file logger for Windows Start Menu / Startup daemon launches.
//!
//! Strictly `#![forbid(unsafe_code)]` (inherits crate attribute) and compiles on all OSes so
//! path-resolution, rotation-decision, formatting, and append/rotation helpers are unit-tested
//! without Windows APIs. All runtime logging errors are silently ignored so logging never crashes
//! or stalls the daemon.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Subdirectory under `%LOCALAPPDATA%` storing `AeroGrid`'s Windows runtime files.
pub const LOG_DIR_NAME: &str = "AeroGrid";
/// Active log filename.
pub const LOG_FILE_NAME: &str = "aerogrid.log";
/// Size threshold triggering rotation (`2 MiB`).
pub const MAX_LOG_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
struct LogState {
    path: PathBuf,
    started_at: Instant,
}

static GLOBAL_LOG: OnceLock<Mutex<LogState>> = OnceLock::new();

/// Resolves `%LOCALAPPDATA%\AeroGrid\aerogrid.log` from an injected `LOCALAPPDATA` value.
///
/// Rejects `None`, empty values, and relative paths to prevent working-directory hijacking.
#[must_use]
pub fn resolve_log_path(local_app_data: Option<&Path>) -> Option<PathBuf> {
    let base = local_app_data.filter(|p| !p.as_os_str().is_empty() && p.is_absolute())?;
    Some(base.join(LOG_DIR_NAME).join(LOG_FILE_NAME))
}

/// Resolves the default Windows log path from the `LOCALAPPDATA` environment variable.
#[must_use]
pub fn default_windows_log_path() -> Option<PathBuf> {
    let raw = std::env::var_os("LOCALAPPDATA")?;
    resolve_log_path(Some(Path::new(&raw)))
}

/// Computes the rotated sibling path (`<log_path>.1`) for `log_path`.
#[must_use]
pub fn rotated_log_path(log_path: &Path) -> PathBuf {
    let mut name: OsString = log_path
        .file_name()
        .map_or_else(|| OsString::from(LOG_FILE_NAME), OsString::from);
    name.push(".1");
    log_path.with_file_name(name)
}

/// Returns `true` when an existing log file of `current_len_bytes` should be rotated.
#[must_use]
pub const fn should_rotate(current_len_bytes: u64, max_bytes: u64) -> bool {
    current_len_bytes >= max_bytes
}

/// Formats a single timestamped log line (`[uptime_ms] [LEVEL] msg\n`).
///
/// Embedded CR/LF bytes in `level` and `msg` are replaced with spaces so each event occupies
/// exactly one line.
#[must_use]
pub fn format_log_line(uptime_ms: u128, level: &str, msg: &str) -> String {
    let trimmed_level = level.trim().replace(['\r', '\n'], " ");
    let trimmed = msg.trim_end_matches(['\r', '\n']);
    let sanitized = trimmed.replace(['\r', '\n'], " ");
    format!(
        "[{uptime_ms}] [{}] {sanitized}\n",
        trimmed_level.to_ascii_uppercase()
    )
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Appends `line` to `path`, rotating `path` -> `<path>.1` first if its size is `>= max_bytes`.
///
/// Refuses symlinks/reparse points for the parent directory, active log file, and rotated backup
/// file.
pub fn append_log_line_with_limit(path: &Path, line: &str, max_bytes: u64) -> io::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log path has no parent directory",
        ));
    };

    match fs::symlink_metadata(parent) {
        Ok(meta) if is_reparse_or_symlink(&meta) || !meta.file_type().is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "log parent directory must be a real non-symlink directory",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir_all(parent)?,
        Err(err) => return Err(err),
    }

    let current_len = match fs::symlink_metadata(path) {
        Ok(meta) if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "log file must be a regular non-symlink file",
            ));
        }
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
        Err(err) => return Err(err),
    };

    if should_rotate(current_len, max_bytes) {
        let rotated = rotated_log_path(path);
        let rotated_exists = match fs::symlink_metadata(&rotated) {
            Ok(meta) if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "rotated log backup must be a regular non-symlink file",
                ));
            }
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(err),
        };
        if let Err(err) = fs::rename(path, &rotated)
            && err.kind() == io::ErrorKind::AlreadyExists
            && rotated_exists
        {
            // Stage backup replacement safely via a sibling temp name so `.1` is never lost
            // if the second rename fails (e.g., Windows sharing violation).
            let mut staged_name = rotated.file_name().unwrap_or_default().to_os_string();
            staged_name.push(".old");
            let staged = rotated.with_file_name(staged_name);
            if fs::rename(&rotated, &staged).is_ok() {
                match fs::rename(path, &rotated) {
                    Ok(()) => {
                        let _ = fs::remove_file(&staged);
                    }
                    Err(_) => {
                        let _ = fs::rename(&staged, &rotated);
                    }
                }
            }
        }
        // If cross-process sharing blocked rotation on Windows, continue appending rather
        // than losing this event or deleting `.1`.
    }

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Initializes (or updates) the global rotating log file destination in a thread-safe manner.
pub fn init_log_file(path: PathBuf) {
    let mut pending = Some(path);
    let state = GLOBAL_LOG.get_or_init(|| {
        Mutex::new(LogState {
            path: pending.take().unwrap_or_default(),
            started_at: Instant::now(),
        })
    });
    if let Some(updated_path) = pending
        && let Ok(mut guard) = state.lock()
    {
        guard.path = updated_path;
    }
}

/// Appends a timestamped log line to the configured global log file, silently ignoring I/O errors.
pub fn log_event(level: &str, msg: &str) {
    let Some(state) = GLOBAL_LOG.get() else {
        return;
    };
    let Ok(guard) = state.lock() else {
        return;
    };
    let uptime_ms = guard.started_at.elapsed().as_millis();
    let line = format_log_line(uptime_ms, level, msg);
    let _ = append_log_line_with_limit(&guard.path, &line, MAX_LOG_FILE_BYTES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_log_path_validates_absolute_local_app_data() {
        assert_eq!(resolve_log_path(None), None);
        assert_eq!(resolve_log_path(Some(Path::new(""))), None);
        assert_eq!(resolve_log_path(Some(Path::new("relative/dir"))), None);

        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let expected = dir.path().join("AeroGrid").join("aerogrid.log");
        assert_eq!(resolve_log_path(Some(dir.path())), Some(expected));
    }

    #[test]
    fn should_rotate_triggers_at_or_above_threshold() {
        assert!(!should_rotate(0, MAX_LOG_FILE_BYTES));
        assert!(!should_rotate(MAX_LOG_FILE_BYTES - 1, MAX_LOG_FILE_BYTES));
        assert!(should_rotate(MAX_LOG_FILE_BYTES, MAX_LOG_FILE_BYTES));
        assert!(should_rotate(MAX_LOG_FILE_BYTES + 1, MAX_LOG_FILE_BYTES));
    }

    #[test]
    fn rotated_log_path_appends_dot_one_suffix() {
        let path = Path::new("AeroGrid").join("aerogrid.log");
        assert_eq!(
            rotated_log_path(&path),
            Path::new("AeroGrid").join("aerogrid.log.1")
        );
    }

    #[test]
    fn format_log_line_formats_uptime_level_and_collapses_newlines() {
        assert_eq!(
            format_log_line(1234, "info", "daemon started"),
            "[1234] [INFO] daemon started\n"
        );
        assert_eq!(
            format_log_line(5, "warn", "line one\r\nline two\n"),
            "[5] [WARN] line one  line two\n"
        );
        assert_eq!(
            format_log_line(6, "info\r\n[FAKE]", "ok"),
            "[6] [INFO  [FAKE]] ok\n"
        );
    }

    #[test]
    fn append_log_line_rotates_and_replaces_prior_backup() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let log_path = dir.path().join("AeroGrid").join("aerogrid.log");
        let rotated = rotated_log_path(&log_path);

        let line1 = format_log_line(1, "INFO", "first entry");
        append_log_line_with_limit(&log_path, &line1, 20)?;
        assert_eq!(fs::read_to_string(&log_path)?, line1);
        assert!(!rotated.exists());

        // Exceeds limit (line1.len() >= 20) -> rotates line1 to .1 before appending line2.
        let line2 = format_log_line(2, "WARN", "second entry");
        append_log_line_with_limit(&log_path, &line2, 20)?;
        assert_eq!(fs::read_to_string(&rotated)?, line1);
        assert_eq!(fs::read_to_string(&log_path)?, line2);

        // Next rotation replaces prior .1 with line2 and starts fresh with line3.
        let line3 = format_log_line(3, "ERROR", "third entry");
        append_log_line_with_limit(&log_path, &line3, 20)?;
        assert_eq!(fs::read_to_string(&rotated)?, line2);
        assert_eq!(fs::read_to_string(&log_path)?, line3);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn append_log_line_refuses_symlink_targets() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "keep")?;
        let link = dir.path().join("aerogrid.log");
        symlink(&victim, &link)?;

        let err = append_log_line_with_limit(&link, "[0] [INFO] test\n", MAX_LOG_FILE_BYTES)
            .expect_err("symlink log file must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&victim)?, "keep");
        Ok(())
    }
}
