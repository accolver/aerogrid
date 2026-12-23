#![forbid(unsafe_code)]

//! Shared crash-recovery status report schema and macOS `.app` bundle resolution helpers
//! (`TDD.md §10.2` Layers 2 & 4).
//!
//! Hosted in `aero-ipc` so `aero-cli`, `aero-watchdog`, and `aero-daemon` share a single
//! canonical schema and bundle resolver without violating the workspace crate DAG.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Hard size cap when reading `--status-file` JSON (`64 KiB`).
pub const MAX_RECOVERY_STATUS_BYTES: usize = 64 * 1024;

/// Structured crash-recovery outcome written atomically (`0600`) to `--status-file` by
/// `aerogrid-daemon --recover-only` and consumed by `aerogrid recover-windows` (`TDD.md §10.2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStatusReport {
    pub ok: bool,
    pub exit_code: i32,
    pub wal_seq: Option<u64>,
    pub restored: usize,
    pub skipped_visible: usize,
    pub skipped_stale_pid: usize,
    pub failed: usize,
    pub message: String,
}

impl RecoveryStatusReport {
    #[must_use]
    pub fn ok(
        wal_seq: Option<u64>,
        restored: usize,
        skipped_visible: usize,
        skipped_stale_pid: usize,
        message: impl Into<String>,
    ) -> Self {
        Self {
            ok: true,
            exit_code: 0,
            wal_seq,
            restored,
            skipped_visible,
            skipped_stale_pid,
            failed: 0,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn error(
        wal_seq: Option<u64>,
        restored: usize,
        skipped_visible: usize,
        skipped_stale_pid: usize,
        failed: usize,
        message: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            exit_code: 2,
            wal_seq,
            restored,
            skipped_visible,
            skipped_stale_pid,
            failed,
            message: message.into(),
        }
    }

    /// Serializes this report to compact JSON bytes for atomic `0600` `--status-file` persistence.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self)
            .map_err(|err| format!("failed to serialize recovery status: {err}"))
    }

    /// Deserializes a bounded `--status-file` JSON payload.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes)
            .map_err(|err| format!("failed to parse recovery status JSON: {err}"))
    }
}

/// Target executable or macOS `.app` bundle selected to execute `--recover-only`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryLaunchTarget {
    /// Launch via `/usr/bin/open -g -n -W <bundle> --args --recover-only ...` so `LaunchServices`
    /// spawns a self-responsible `AeroGrid.app` satisfying `TCC.db` (`TDD.md §10.2`).
    MacOsAppBundle(PathBuf),
    /// Direct binary execution (`aerogrid-daemon --recover-only ...`) on Linux/Windows or unbundled dev.
    DaemonBinary(PathBuf),
}

/// Resolves the canonical enclosing macOS `.app` bundle from an executable path
/// (`<bundle>.app/Contents/MacOS/<binary>`), following Homebrew/user symlinks first (`L2`).
///
/// Validates:
/// - Canonical path is absolute (`starts_with('/')` on Unix — never interpretable as an `open` flag)
/// - Enclosing directory ends with case-insensitive `.app` with a non-empty stem (rejects `".app"`)
/// - `<bundle>/Contents/Info.plist` exists and is a regular file.
#[must_use]
pub fn resolve_enclosing_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    resolve_enclosing_app_bundle_with(&canonical, |plist| {
        fs::metadata(plist).is_ok_and(|meta| meta.is_file())
    })
}

/// Pure, filesystem-injectable enclosing bundle resolver for deterministic cross-OS tests.
#[must_use]
pub fn resolve_enclosing_app_bundle_with(
    canonical_exe_path: &Path,
    has_info_plist: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if !is_posix_absolute(canonical_exe_path) {
        return None;
    }
    let macos_dir = canonical_exe_path.parent()?;
    if !os_str_eq_ascii_ci(macos_dir.file_name()?, "MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if !os_str_eq_ascii_ci(contents_dir.file_name()?, "Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    if !is_valid_app_bundle_name(bundle_dir.file_name()?) {
        return None;
    }
    let plist = contents_dir.join("Info.plist");
    if !has_info_plist(&plist) {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

/// Resolves the macOS recovery launch target (`TDD.md §10.2` Layer 4):
/// 1. Enclosing `.app` bundle of `canonicalize(exe_path)` (handles Homebrew Cask symlinks)
/// 2. `/Applications/AeroGrid.app`
/// 3. `<home>/Applications/AeroGrid.app`
/// 4. Sibling `aerogrid-daemon` binary (unbundled dev builds)
/// 5. Fallback `aerogrid-daemon` on `PATH`
#[must_use]
pub fn resolve_macos_recovery_launch_with(
    canonical_exe_path: Option<&Path>,
    home_dir: Option<&Path>,
    is_regular_file: impl Fn(&Path) -> bool,
) -> RecoveryLaunchTarget {
    if let Some(exe) = canonical_exe_path {
        if let Some(bundle) = resolve_enclosing_app_bundle_with(exe, &is_regular_file) {
            return RecoveryLaunchTarget::MacOsAppBundle(bundle);
        }
    }

    let system_app = PathBuf::from("/Applications/AeroGrid.app");
    if is_regular_file(&system_app.join("Contents").join("Info.plist")) {
        return RecoveryLaunchTarget::MacOsAppBundle(system_app);
    }

    if let Some(home) = home_dir.filter(|p| is_posix_absolute(p)) {
        let user_app = home.join("Applications").join("AeroGrid.app");
        if is_regular_file(&user_app.join("Contents").join("Info.plist")) {
            return RecoveryLaunchTarget::MacOsAppBundle(user_app);
        }
    }

    if let Some(exe) = canonical_exe_path {
        let sibling = exe.with_file_name("aerogrid-daemon");
        if is_regular_file(&sibling) {
            return RecoveryLaunchTarget::DaemonBinary(sibling);
        }
    }

    RecoveryLaunchTarget::DaemonBinary(PathBuf::from("aerogrid-daemon"))
}

/// Resolves the live recovery launch target for the current OS (`TDD.md §10.2`).
#[must_use]
pub fn resolve_cli_recovery_launch(
    exe_path: Option<&Path>,
    home_dir: Option<&Path>,
) -> RecoveryLaunchTarget {
    let canonical_exe = exe_path.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));

    #[cfg(target_os = "macos")]
    {
        resolve_macos_recovery_launch_with(canonical_exe.as_deref(), home_dir, |p| {
            fs::metadata(p).is_ok_and(|meta| meta.is_file())
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = home_dir;
        let bin_name = if cfg!(windows) {
            "aerogrid-daemon.exe"
        } else {
            "aerogrid-daemon"
        };
        if let Some(exe) = canonical_exe.as_deref() {
            let sibling = exe.with_file_name(bin_name);
            if fs::metadata(&sibling).is_ok_and(|meta| meta.is_file()) {
                return RecoveryLaunchTarget::DaemonBinary(sibling);
            }
        }
        RecoveryLaunchTarget::DaemonBinary(PathBuf::from(bin_name))
    }
}

fn is_posix_absolute(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(std::path::Component::RootDir)
    )
}

fn os_str_eq_ascii_ci(actual: &OsStr, expected: &str) -> bool {
    actual
        .to_str()
        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
}

fn is_valid_app_bundle_name(name: &OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    let Some(stem) = s.get(..s.len().saturating_sub(4)) else {
        return false;
    };
    let Some(ext) = s.get(s.len().saturating_sub(4)..) else {
        return false;
    };
    !stem.is_empty() && ext.eq_ignore_ascii_case(".app")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_status_report_roundtrips_json() {
        let rep = RecoveryStatusReport::ok(Some(12), 3, 1, 0, "restored 3 windows");
        let Ok(json) = serde_json::to_string(&rep) else {
            panic!("serialize failed");
        };
        let Ok(parsed) = serde_json::from_str::<RecoveryStatusReport>(&json) else {
            panic!("deserialize failed");
        };
        assert_eq!(parsed, rep);
        assert_eq!(parsed.exit_code, 0);

        let err_rep = RecoveryStatusReport::error(Some(12), 1, 0, 0, 2, "2 windows failed");
        assert!(!err_rep.ok);
        assert_eq!(err_rep.exit_code, 2);
    }

    #[test]
    fn enclosing_app_bundle_validates_case_insensitive_apfs_stem_and_info_plist() {
        let valid = Path::new("/Applications/AeroGrid.app/Contents/MacOS/aerogrid-watchdog");
        assert_eq!(
            resolve_enclosing_app_bundle_with(valid, |p| {
                p == Path::new("/Applications/AeroGrid.app/Contents/Info.plist")
            }),
            Some(PathBuf::from("/Applications/AeroGrid.app"))
        );

        // Case-insensitive APFS `.APP` extension succeeds when Info.plist exists.
        let apfs_ci = Path::new("/Users/dev/AeroGrid.APP/Contents/MacOS/aerogrid");
        assert_eq!(
            resolve_enclosing_app_bundle_with(apfs_ci, |_| true),
            Some(PathBuf::from("/Users/dev/AeroGrid.APP"))
        );

        // Degenerate `.app` empty stem, missing Info.plist, and relative paths MUST be rejected!
        assert_eq!(
            resolve_enclosing_app_bundle_with(
                Path::new("/tmp/.app/Contents/MacOS/aerogrid"),
                |_| true
            ),
            None
        );
        assert_eq!(resolve_enclosing_app_bundle_with(valid, |_| false), None);
        assert_eq!(
            resolve_enclosing_app_bundle_with(
                Path::new("AeroGrid.app/Contents/MacOS/aerogrid"),
                |_| true
            ),
            None
        );
    }

    #[test]
    fn macos_recovery_launch_follows_exact_precedence_chain() {
        let dev_exe = Path::new("/Users/dev/target/debug/aerogrid");
        let home = Path::new("/Users/dev");

        // 1. Enclosing bundle beats /Applications and ~/Applications.
        let bundled_exe = Path::new("/opt/Custom.app/Contents/MacOS/aerogrid");
        assert_eq!(
            resolve_macos_recovery_launch_with(Some(bundled_exe), Some(home), |_| true),
            RecoveryLaunchTarget::MacOsAppBundle(PathBuf::from("/opt/Custom.app"))
        );

        // 2. /Applications/AeroGrid.app beats ~/Applications and sibling.
        assert_eq!(
            resolve_macos_recovery_launch_with(Some(dev_exe), Some(home), |p| {
                p == Path::new("/Applications/AeroGrid.app/Contents/Info.plist")
                    || p == Path::new("/Users/dev/target/debug/aerogrid-daemon")
            }),
            RecoveryLaunchTarget::MacOsAppBundle(PathBuf::from("/Applications/AeroGrid.app"))
        );

        // 3. ~/Applications/AeroGrid.app beats sibling.
        assert_eq!(
            resolve_macos_recovery_launch_with(Some(dev_exe), Some(home), |p| {
                p == Path::new("/Users/dev/Applications/AeroGrid.app/Contents/Info.plist")
                    || p == Path::new("/Users/dev/target/debug/aerogrid-daemon")
            }),
            RecoveryLaunchTarget::MacOsAppBundle(PathBuf::from(
                "/Users/dev/Applications/AeroGrid.app"
            ))
        );

        // 4. Sibling aerogrid-daemon in unbundled dev build.
        assert_eq!(
            resolve_macos_recovery_launch_with(Some(dev_exe), Some(home), |p| {
                p == Path::new("/Users/dev/target/debug/aerogrid-daemon")
            }),
            RecoveryLaunchTarget::DaemonBinary(PathBuf::from(
                "/Users/dev/target/debug/aerogrid-daemon"
            ))
        );

        // 5. Fallback to PATH aerogrid-daemon.
        assert_eq!(
            resolve_macos_recovery_launch_with(Some(dev_exe), Some(home), |_| false),
            RecoveryLaunchTarget::DaemonBinary(PathBuf::from("aerogrid-daemon"))
        );
    }
}
