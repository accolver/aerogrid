//! 2-Phase Page-Cache Atomic Write-Ahead Log (`recovery.json`, `TDD.md §10.2` Layer 1).
//!
//! Stores strictly crash-recovery metadata (`handle`, `pid`, `process_start_time`,
//! `restore_rect`, `parked_corner_pos`, `hide_method`, `taskbar_removed`, and monitor
//! `visible_rect`s) — ZERO window titles or private content.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use aero_platform::{RecoveryEntry, Rect};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(all(target_os = "linux", debug_assertions))]
mod scheduler;

/// Current WAL JSON schema version.
pub const WAL_SCHEMA_VERSION: u32 = 1;
/// Hard cap on on-disk `recovery.json` file size (`16 MiB`, prevents OOM on corrupted files).
pub const MAX_WAL_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Persisted display `visible_rect` used during crash recovery to clamp restored windows safely
/// onto onscreen work areas (`TDD.md §10.2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalMonitorEntry {
    pub display_id: String,
    pub visible_rect: Rect,
}

/// Checksummed WAL payload (all fields except `blake3_hex`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalPayload {
    pub schema_version: u32,
    pub daemon_pid: u32,
    pub os_boot_id: String,
    pub wal_seq: u64,
    pub updated_at_ms: u64,
    pub monitors: Vec<WalMonitorEntry>,
    pub entries: Vec<RecoveryEntry>,
}

/// On-disk WAL document with BLAKE3 torn-write integrity checksum (`TDD.md §10.1–§10.2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalDocument {
    #[serde(flatten)]
    pub payload: WalPayload,
    pub blake3_hex: String,
}

#[derive(Debug, Error)]
pub enum WalError {
    #[error("WAL I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("WAL JSON serialization/parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported WAL schema version {0} (expected {WAL_SCHEMA_VERSION})")]
    UnsupportedSchema(u32),
    #[error("WAL BLAKE3 checksum mismatch (possible torn write or corruption)")]
    ChecksumMismatch,
}

impl WalDocument {
    /// Builds a signed [`WalDocument`] by computing the canonical BLAKE3 digest over `payload`.
    pub fn seal(payload: WalPayload) -> Result<Self, WalError> {
        let blake3_hex = compute_payload_blake3_hex(&payload)?;
        Ok(Self {
            payload,
            blake3_hex,
        })
    }

    /// Verifies schema version and BLAKE3 integrity digest against the payload.
    pub fn verify(&self) -> Result<(), WalError> {
        if self.payload.schema_version != WAL_SCHEMA_VERSION {
            return Err(WalError::UnsupportedSchema(self.payload.schema_version));
        }
        let expected = compute_payload_blake3_hex(&self.payload)?;
        if !aero_ipc::constant_time_eq(expected.as_bytes(), self.blake3_hex.as_bytes()) {
            return Err(WalError::ChecksumMismatch);
        }
        Ok(())
    }
}

/// Computes the lowercase hexadecimal BLAKE3 digest over the canonical JSON encoding of `payload`.
pub fn compute_payload_blake3_hex(payload: &WalPayload) -> Result<String, WalError> {
    let bytes = serde_json::to_vec(payload)?;
    let hash = blake3::hash(&bytes);
    Ok(hash.to_hex().to_string())
}

/// Resolves the platform-canonical WAL path (`TDD.md §10.2`, never `$TMPDIR` or `/tmp`).
///
/// Rejects empty or relative `HOME` / `XDG_STATE_HOME` values and falls back to `getpwuid_r` on
/// Unix when `HOME` is unset/empty/relative (`M2`).
pub fn resolve_default_wal_path() -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = resolve_unix_wal_home()?;
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("io.aerospace-rs")
            .join("recovery.json"))
    }
    #[cfg(target_os = "windows")]
    {
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty() && Path::new(v).is_absolute())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "LOCALAPPDATA is unset or relative; cannot resolve Windows WAL path",
                )
            })?;
        Ok(PathBuf::from(local_app_data)
            .join("AeroSpaceRS")
            .join("recovery.json"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let state_base = match std::env::var_os("XDG_STATE_HOME") {
            Some(v) if !v.is_empty() && Path::new(&v).is_absolute() => PathBuf::from(v),
            _ => resolve_unix_wal_home()?.join(".local").join("state"),
        };
        Ok(state_base.join("aerospace-rs").join("recovery.json"))
    }
}

#[cfg(unix)]
fn resolve_unix_wal_home() -> io::Result<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(&home);
        if !home.is_empty() && path.is_absolute() {
            return Ok(path);
        }
    }
    aero_ipc::unix_sec::resolve_current_user_home_dir()
}

/// Best-effort OS boot identifier stored in `recovery.json` so stale journals from prior boots
/// are never replayed against recycled PIDs/handles (`TDD.md §10.1`).
///
/// Must be stable across process invocations within the same OS boot (never PID-derived!).
pub fn current_os_boot_id() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = fs::read_to_string("/proc/sys/kernel/random/boot_id") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.boottime"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    "os-boot-unknown".to_owned()
}

/// Reads and verifies an on-disk `recovery.json` file. Returns `Ok(None)` if absent.
///
/// Refuses symlinks, non-regular files, and files exceeding [`MAX_WAL_FILE_BYTES`].
pub fn read_and_verify_wal(path: &Path) -> Result<Option<WalDocument>, WalError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(WalError::Io(err)),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(WalError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "WAL recovery.json must be a regular non-symlink file",
        )));
    }
    if meta.len() > MAX_WAL_FILE_BYTES {
        return Err(WalError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("WAL recovery.json exceeds {MAX_WAL_FILE_BYTES} byte cap"),
        )));
    }
    let bytes = fs::read(path)?;
    let doc: WalDocument = serde_json::from_slice(&bytes)?;
    doc.verify()?;
    Ok(Some(doc))
}

/// Safely removes `recovery.json` after clean shutdown or verified recovery (refuses symlinks,
/// ignores `NotFound`, `TDD.md §10.2`).
pub fn remove_wal_if_present(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to remove non-regular or symlink WAL file",
        ));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Checks whether a Linux PID is currently alive (neither vanished nor a zombie `'Z'`/`'X'`)
/// using pure-safe `/proc/<pid>/stat` inspection (`TDD.md §10.1–§10.2`).
#[must_use]
pub fn is_linux_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        match fs::read_to_string(&stat_path) {
            Ok(raw) => {
                let Some(rparen) = raw.rfind(')') else {
                    return true;
                };
                let state = raw[rparen + 1..].trim_start().chars().next();
                !matches!(state, Some('Z' | 'X' | 'x'))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(_) => Path::new(&format!("/proc/{pid}")).exists(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Passive phase-one disk milestones. A skipped write has no rename timestamps.
#[derive(Debug, Default)]
pub struct WalPublication {
    pub(crate) locked: OnceLock<Instant>,
    pub(crate) gnome: Option<GnomePreparation>,
    pub(crate) rename: OnceLock<Instant>,
    pub(crate) result: OnceLock<(Instant, bool)>,
    #[cfg(all(target_os = "linux", debug_assertions))]
    pub(crate) scheduler: OnceLock<OnceLock<scheduler::Report>>,
}

#[derive(Debug, Default)]
pub(crate) struct GnomePreparation {
    pub dir_ready: OnceLock<Instant>,
    pub encoded: OnceLock<Instant>,
    pub opened: OnceLock<Instant>,
    pub write_done: OnceLock<Instant>,
    pub closed: OnceLock<Instant>,
}

/// Abstraction over the 2-phase WAL writer so L4 tests can inject deterministic write/timeout faults
/// without mocking internal daemon logic (`TDD.md §10.2`, `AGENTS.md §2.4`).
pub trait WalWriter: Send + Sync {
    /// Phase-1 WAL commit BEFORE Stage B window hides.
    fn write_wal(&self, doc: &WalDocument) -> io::Result<()>;

    fn write_observed(&self, doc: &WalDocument, _trace: &WalPublication) -> io::Result<()> {
        self.write_wal(doc)
    }

    /// Phase-2 non-blocking follow-up prune AFTER Stage A shows succeed.
    fn prune_wal(&self, doc: &WalDocument) -> io::Result<()>;
}

/// Real page-cache atomic WAL writer (`O_CREAT | O_EXCL` `0600` temp file + atomic `rename`,
/// zero blocking `fsync` on the hot path for `< 0.2 ms` p99, `TDD.md §10.2`).
///
/// Serializes disk writes and enforces monotonic `wal_seq` so a delayed background thread can
/// never overwrite a newer `recovery.json` with an older sequence number.
#[derive(Debug)]
pub struct DiskWalWriter {
    path: PathBuf,
    temp_seq: AtomicU64,
    last_written_seq: Mutex<Option<u64>>,
    #[cfg(all(target_os = "linux", debug_assertions))]
    sample_scheduler: bool,
}

impl DiskWalWriter {
    #[must_use]
    pub const fn new(path: PathBuf) -> Self {
        Self {
            path,
            temp_seq: AtomicU64::new(1),
            last_written_seq: Mutex::new(Some(0)),
            #[cfg(all(target_os = "linux", debug_assertions))]
            sample_scheduler: false,
        }
    }

    /// Only the diagnostic X11 fixture opts in. Plain writes and prunes
    /// never have a publication trace, even on this writer.
    #[cfg(all(target_os = "linux", debug_assertions))]
    #[must_use]
    pub fn with_x11_scheduler(mut self) -> Self {
        self.sample_scheduler = true;
        self
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Off-actor shutdown barrier: reject queued writes and join any rename
    /// already inside the writer lock before releasing the session lock.
    pub fn finish(&self) -> io::Result<()> {
        let mut guard = self
            .last_written_seq
            .lock()
            .map_err(|_| io::Error::other("WAL write lock poisoned"))?;
        *guard = None;
        Ok(())
    }

    /// Fence late renames before deciding whether this daemon's native
    /// restoration receipts can authorize removal of the on-disk journal.
    #[must_use]
    pub fn finish_matching(&self, entries: &[RecoveryEntry]) -> bool {
        let Ok(mut guard) = self.last_written_seq.lock() else {
            return false;
        };
        let Some(seq) = guard.take() else {
            return false;
        };
        seq != 0
            && read_and_verify_wal(&self.path).is_ok_and(|doc| {
                doc.is_some_and(|doc| {
                    doc.payload.daemon_pid == std::process::id()
                        && doc.payload.wal_seq == seq
                        && doc.payload.entries == entries
                })
            })
    }

    fn write_atomic(&self, doc: &WalDocument) -> io::Result<()> {
        self.publish(doc, None)
    }

    fn publish(&self, doc: &WalDocument, trace: Option<&WalPublication>) -> io::Result<()> {
        let mut seq_guard = self
            .last_written_seq
            .lock()
            .map_err(|_| io::Error::other("WAL write lock poisoned"))?;
        if let Some(t) = trace {
            let _ = t.locked.set(Instant::now());
        }
        let last = seq_guard
            .as_mut()
            .ok_or_else(|| io::Error::other("WAL writer closed"))?;
        if doc.payload.wal_seq < *last {
            // A successful phase 1 authorizes hiding; a successful phase 2
            // releases recovery. Neither is true for a skipped publication.
            return Err(io::Error::other("superseded WAL sequence"));
        }

        let Some(parent) = self.path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WAL path has no parent directory",
            ));
        };
        ensure_private_dir(parent)?;
        let preparation = trace.and_then(|t| t.gnome.as_ref());
        if let Some(p) = preparation {
            let _ = p.dir_ready.set(Instant::now());
        }

        let bytes = serde_json::to_vec(doc)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if let Some(p) = preparation {
            let _ = p.encoded.set(Instant::now());
        }
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("recovery.json");
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        // Only clean up a temporary file we successfully created.
        let mut file = opts.open(&tmp_path)?;
        if let Some(p) = preparation {
            let _ = p.opened.set(Instant::now());
        }
        let write_result = file.write_all(&bytes).and_then(|()| file.flush());
        if let Some(p) = preparation {
            let _ = p.write_done.set(Instant::now());
        }
        drop(file);
        if let Some(p) = preparation {
            let _ = p.closed.set(Instant::now());
        }

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        #[cfg(all(target_os = "linux", debug_assertions))]
        let probe = trace.filter(|_| self.sample_scheduler).map(|t| {
            let slot = t.scheduler.get_or_init(OnceLock::new);
            (slot, scheduler::Sample::begin())
        });
        if let Some(t) = trace {
            let _ = t.rename.set(Instant::now());
        }
        let renamed = fs::rename(&tmp_path, &self.path);
        if let Some(t) = trace {
            let end = Instant::now();
            let _ = t.result.set((end, renamed.is_ok()));
            #[cfg(all(target_os = "linux", debug_assertions))]
            if let (Some((slot, sample)), Some(start)) = (probe, t.rename.get()) {
                let _ = slot.set(sample.finish(*start, end));
            }
        }
        if let Err(err) = renamed {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        *last = doc.payload.wal_seq;
        Ok(())
    }
}

impl WalWriter for DiskWalWriter {
    fn write_wal(&self, doc: &WalDocument) -> io::Result<()> {
        self.write_atomic(doc)
    }

    fn write_observed(&self, doc: &WalDocument, trace: &WalPublication) -> io::Result<()> {
        self.publish(doc, Some(trace))
    }

    fn prune_wal(&self, doc: &WalDocument) -> io::Result<()> {
        self.write_atomic(doc)
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(grandparent) = dir.parent() {
        if !grandparent.as_os_str().is_empty() {
            fs::create_dir_all(grandparent)?;
        }
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = fs::DirBuilder::new();
        b.mode(0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }

    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("WAL directory '{}' must not be a symlink", dir.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != aero_ipc::unix_sec::current_euid() || (meta.mode() & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "WAL directory '{}' must be owned by current user with 0700 permissions",
                    dir.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Fault-injecting in-memory WAL writer for deterministic L4 tests (`TDD.md §12.1 L4`).
#[derive(Debug, Default)]
pub struct FaultWalWriter {
    state: Mutex<FaultWalState>,
}

#[derive(Debug, Default)]
struct FaultWalState {
    fail_next_writes: usize,
    fail_next_prunes: usize,
    fail_reason: String,
    writes: Vec<WalDocument>,
    prunes: Vec<WalDocument>,
    latest: Option<WalDocument>,
}

impl FaultWalWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the next `count` Phase-1 WAL writes to fail with `reason`.
    pub fn fail_next_writes(&self, count: usize, reason: impl Into<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_next_writes = count;
            guard.fail_reason = reason.into();
        }
    }

    /// Configures the next `count` Phase-2 WAL prunes to fail with `reason`.
    pub fn fail_next_prunes(&self, count: usize, reason: impl Into<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_next_prunes = count;
            guard.fail_reason = reason.into();
        }
    }

    #[must_use]
    pub fn recorded_writes(&self) -> Vec<WalDocument> {
        self.state
            .lock()
            .map(|g| g.writes.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn recorded_prunes(&self) -> Vec<WalDocument> {
        self.state
            .lock()
            .map(|g| g.prunes.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn latest(&self) -> Option<WalDocument> {
        self.state.lock().ok().and_then(|g| g.latest.clone())
    }
}

impl WalWriter for FaultWalWriter {
    fn write_wal(&self, doc: &WalDocument) -> io::Result<()> {
        let Ok(mut guard) = self.state.lock() else {
            return Err(io::Error::other("WAL fault-writer mutex poisoned"));
        };
        if guard.fail_next_writes > 0 {
            guard.fail_next_writes -= 1;
            let msg = if guard.fail_reason.is_empty() {
                "injected WAL write failure".to_owned()
            } else {
                guard.fail_reason.clone()
            };
            return Err(io::Error::other(msg));
        }
        guard.writes.push(doc.clone());
        guard.latest = Some(doc.clone());
        Ok(())
    }

    fn prune_wal(&self, doc: &WalDocument) -> io::Result<()> {
        let Ok(mut guard) = self.state.lock() else {
            return Err(io::Error::other("WAL fault-writer mutex poisoned"));
        };
        if guard.fail_next_prunes > 0 {
            guard.fail_next_prunes -= 1;
            let msg = if guard.fail_reason.is_empty() {
                "injected WAL prune failure".to_owned()
            } else {
                guard.fail_reason.clone()
            };
            return Err(io::Error::other(msg));
        }
        guard.prunes.push(doc.clone());
        guard.latest = Some(doc.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use aero_platform::{HideMethod, PlatformWindowHandle, Point};

    use super::*;

    fn sample_payload(seq: u64) -> WalPayload {
        WalPayload {
            schema_version: WAL_SCHEMA_VERSION,
            daemon_pid: 4242,
            os_boot_id: "boot-abc".to_owned(),
            wal_seq: seq,
            updated_at_ms: 1_700_000_000,
            monitors: vec![WalMonitorEntry {
                display_id: "m1".to_owned(),
                visible_rect: Rect::new(0, 0, 1920, 1080),
            }],
            entries: vec![RecoveryEntry {
                handle: PlatformWindowHandle(7),
                pid: 9001,
                process_start_time: 123_456,
                restore_rect: Rect::new(100, 100, 800, 600),
                parked_corner_pos: Some(Point::new(1919, 1079)),
                hide_method: HideMethod::CornerPark,
                parked_size: None,
                taskbar_removed: false,
            }],
        }
    }

    #[test]
    fn legacy_wal_bytes_survive_and_fitted_size_is_authenticated() -> Result<(), WalError> {
        let legacy = r#"{"schema_version":1,"daemon_pid":4242,"os_boot_id":"boot-abc","wal_seq":1,"updated_at_ms":1700000000,"monitors":[{"display_id":"m1","visible_rect":{"x":0,"y":0,"width":1920,"height":1080}}],"entries":[{"handle":7,"pid":9001,"process_start_time":123456,"restore_rect":{"x":100,"y":100,"width":800,"height":600},"parked_corner_pos":{"x":1919,"y":1079},"hide_method":"CornerPark","taskbar_removed":false}]}"#;
        let mut payload: WalPayload = serde_json::from_str(legacy)?;
        assert_eq!(
            compute_payload_blake3_hex(&payload)?,
            blake3::hash(legacy.as_bytes()).to_hex().to_string()
        );
        payload.entries[0].parked_size = Some(aero_platform::Size::new(640, 480));
        let mut doc = WalDocument::seal(payload)?;
        doc.verify()?;
        doc.payload.entries[0].parked_size = None;
        assert!(matches!(doc.verify(), Err(WalError::ChecksumMismatch)));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn disk_wal_exhaustion_and_retry() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let Some(volume) = std::env::var_os("AEROGRID_TEST_VOLUME") else {
            return Ok(());
        };
        let root = fs::canonicalize(volume)?;
        assert_ne!(root.metadata()?.dev(), root.join("..").metadata()?.dev());
        let tmp = tempfile::tempdir_in(root)?;
        let path = tmp.path().join("state/recovery.json");
        let writer = DiskWalWriter::new(path.clone());
        let seal = |p| WalDocument::seal(p).unwrap_or_else(|e| panic!("{e}"));
        let original = seal(sample_payload(1));
        writer.write_wal(&original)?;
        let bytes = fs::read(&path)?;
        let mut large = sample_payload(2);
        large.monitors[0].display_id = "x".repeat(8 * 1024 * 1024);
        let result = writer.write_wal(&seal(large));
        assert!(result.is_err_and(|e| e.kind() == io::ErrorKind::StorageFull));
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(read_and_verify_wal(&path).ok().flatten(), Some(original));
        assert_eq!(fs::read_dir(tmp.path().join("state"))?.count(), 1);
        let next = seal(sample_payload(3));
        writer.write_wal(&next)?;
        assert_eq!(read_and_verify_wal(&path).ok().flatten(), Some(next));
        println!("verified ENOSPC, journal preservation and retry");
        Ok(())
    }

    #[test]
    fn shutdown_never_uses_current_receipts_for_prior_or_unmatched_disk_entries() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = tmp.path().join("state/recovery.json");
        let mut payload = sample_payload(2);
        payload.daemon_pid = std::process::id();
        let doc = WalDocument::seal(payload).unwrap_or_else(|e| panic!("{e}"));
        let writer = DiskWalWriter::new(path.clone());
        assert!(writer.write_wal(&doc).is_ok());
        assert!(!DiskWalWriter::new(path.clone()).finish_matching(&doc.payload.entries));
        assert!(!writer.finish_matching(&[]));
        assert!(writer.write_wal(&doc).is_err());
        let current = DiskWalWriter::new(path);
        assert!(current.write_wal(&doc).is_ok());
        assert!(current.finish_matching(&doc.payload.entries));
    }

    #[test]
    fn shutdown_fences_late_rename_after_successor_takes_lock() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = tmp.path().join("state/recovery.json");
        let outgoing = DiskWalWriter::new(path.clone());
        let old = WalDocument::seal(sample_payload(99)).unwrap_or_else(|e| panic!("{e}"));
        assert!(outgoing.write_wal(&old).is_ok());
        assert!(outgoing.finish().is_ok());
        assert!(remove_wal_if_present(&path).is_ok());
        let new = WalDocument::seal(sample_payload(1)).unwrap_or_else(|e| panic!("{e}"));
        assert!(DiskWalWriter::new(path.clone()).write_wal(&new).is_ok());
        assert!(outgoing.write_wal(&old).is_err());
        assert!(outgoing.prune_wal(&old).is_err());
        assert_eq!(read_and_verify_wal(&path).ok().flatten(), Some(new));
    }

    #[test]
    fn disk_wal_failed_exclusive_create_preserves_both_files() {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = tmp.path().join("state/recovery.json");
        let writer = DiskWalWriter::new(path.clone());
        let original = WalDocument::seal(sample_payload(1)).unwrap_or_else(|e| panic!("{e}"));
        assert!(writer.write_wal(&original).is_ok());
        let bytes = fs::read(&path).unwrap_or_else(|e| panic!("{e}"));
        let collision = path.with_file_name(format!(".recovery.json.tmp.{}.2", std::process::id()));
        assert!(fs::write(&collision, b"other writer").is_ok());
        let mut payload = sample_payload(2);
        payload.entries.clear();
        let next = WalDocument::seal(payload).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            writer
                .prune_wal(&next)
                .is_err_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&path).ok(), Some(bytes));
        assert_eq!(
            fs::read(&collision).ok().as_deref(),
            Some(&b"other writer"[..])
        );
        assert!(writer.prune_wal(&next).is_ok());
        assert_eq!(read_and_verify_wal(&path).ok().flatten(), Some(next));
        assert_eq!(
            fs::read(&collision).ok().as_deref(),
            Some(&b"other writer"[..])
        );
    }

    #[test]
    fn gnome_wal_collision_stops_before_open() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state/recovery.json");
        let writer = DiskWalWriter::new(path.clone());
        let doc = WalDocument::seal(sample_payload(1)).unwrap_or_else(|e| panic!("{e}"));
        writer.write_wal(&doc)?;
        let collision = path.with_file_name(format!(".recovery.json.tmp.{}.2", std::process::id()));
        fs::write(&collision, b"reserved")?;
        let trace = WalPublication {
            gnome: Some(GnomePreparation::default()),
            ..WalPublication::default()
        };
        let next = WalDocument::seal(sample_payload(2)).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            writer
                .write_observed(&next, &trace)
                .is_err_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
        );
        let p = trace.gnome.as_ref().unwrap_or_else(|| panic!("no trace"));
        assert!(p.dir_ready.get().is_some() && p.encoded.get().is_some());
        assert!(p.opened.get().is_none() && p.write_done.get().is_none());
        assert!(p.closed.get().is_none() && trace.rename.get().is_none());
        assert!(trace.result.get().is_none());
        assert_eq!(fs::read(&collision)?, b"reserved");
        assert_eq!(read_and_verify_wal(&path).ok().flatten(), Some(doc));
        Ok(())
    }

    #[test]
    fn disk_wal_atomic_roundtrip_and_blake3_tamper_detection() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("failed to create tempdir");
        };
        let wal_path = tmp.path().join("state").join("recovery.json");
        let writer = DiskWalWriter::new(wal_path.clone());

        let Ok(doc) = WalDocument::seal(sample_payload(1)) else {
            panic!("seal failed");
        };
        assert!(writer.write_wal(&doc).is_ok());

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;

            // Check the published journal after the atomic rename, not just the temp file.
            for (path, mode) in [(tmp.path().join("state"), 0o700), (wal_path.clone(), 0o600)] {
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    panic!("missing WAL path: {path:?}");
                };
                assert_eq!(meta.uid(), aero_ipc::unix_sec::current_euid(), "{path:?}");
                assert_eq!(meta.mode() & 0o777, mode, "{path:?}");
            }
        }

        // Serialized WAL must contain zero window titles and verify cleanly.
        let Ok(raw) = fs::read_to_string(&wal_path) else {
            panic!("read raw wal failed");
        };
        assert!(!raw.contains("title"));
        let Ok(Some(loaded)) = read_and_verify_wal(&wal_path) else {
            panic!("expected verified WAL doc");
        };
        assert_eq!(loaded, doc);

        // Corrupt a single byte in the payload -> BLAKE3 check MUST catch torn/tampered file!
        let tampered = raw.replace("9001", "9002");
        assert!(fs::write(&wal_path, tampered).is_ok());
        assert!(matches!(
            read_and_verify_wal(&wal_path),
            Err(WalError::ChecksumMismatch)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn disk_wal_rejects_world_readable_dir_and_symlink_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let Ok(tmp) = tempfile::tempdir() else {
            panic!("failed to create tempdir");
        };
        let loose_dir = tmp.path().join("loose");
        assert!(fs::create_dir(&loose_dir).is_ok());
        assert!(fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o755)).is_ok());

        let writer = DiskWalWriter::new(loose_dir.join("recovery.json"));
        let Ok(doc) = WalDocument::seal(sample_payload(1)) else {
            panic!("seal failed");
        };
        let err = writer.write_wal(&doc);
        assert!(err.is_err(), "0755 WAL directory MUST be rejected");

        // Symlinked WAL file MUST be rejected by `read_and_verify_wal`.
        let priv_dir = tmp.path().join("priv");
        let real_wal = priv_dir.join("recovery.json");
        let priv_writer = DiskWalWriter::new(real_wal.clone());
        assert!(priv_writer.write_wal(&doc).is_ok());

        let link_wal = priv_dir.join("link.json");
        assert!(symlink(&real_wal, &link_wal).is_ok());
        assert!(
            read_and_verify_wal(&link_wal).is_err(),
            "symlinked WAL file MUST be rejected"
        );
    }
}
