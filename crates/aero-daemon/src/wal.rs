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
    wal_path_for(false)
}

fn wal_path_for(legacy: bool) -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = resolve_unix_wal_home()?;
        Ok(home
            .join("Library")
            .join("Application Support")
            .join(if legacy {
                "io.aerospace-rs"
            } else {
                "io.aerogrid"
            })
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
            .join(if legacy { "AeroSpaceRS" } else { "AeroGrid" })
            .join("recovery.json"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let state_base = match std::env::var_os("XDG_STATE_HOME") {
            Some(v) if !v.is_empty() && Path::new(&v).is_absolute() => PathBuf::from(v),
            _ => resolve_unix_wal_home()?.join(".local").join("state"),
        };
        Ok(state_base
            .join(if legacy { "aerospace-rs" } else { "aerogrid" })
            .join("recovery.json"))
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
    #[cfg(target_os = "windows")]
    {
        aero_backend_windows::win32_util::windows_boot_id()
    }
    #[cfg(not(target_os = "windows"))]
    "os-boot-unknown".to_owned()
}

/// Reads and verifies an on-disk `recovery.json` file in a **single** read, returning both the
/// verification result and the BLAKE3 digest of the exact bytes read (preventing double-read
/// TOCTOU races when archiving corrupt journals).
pub fn read_and_verify_wal_with_hash(
    path: &Path,
) -> (Result<Option<WalDocument>, WalError>, Option<[u8; 32]>) {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (Ok(None), None),
        Err(err) => return (Err(WalError::Io(err)), None),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return (
            Err(WalError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "WAL recovery.json must be a regular non-symlink file",
            ))),
            None,
        );
    }
    if meta.len() > MAX_WAL_FILE_BYTES {
        return (
            Err(WalError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("WAL recovery.json exceeds {MAX_WAL_FILE_BYTES} byte cap"),
            ))),
            None,
        );
    }
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) => return (Err(WalError::Io(err)), None),
    };
    let digest = *blake3::hash(&bytes).as_bytes();
    let doc: WalDocument = match serde_json::from_slice(&bytes) {
        Ok(d) => d,
        Err(err) => return (Err(WalError::Json(err)), Some(digest)),
    };
    match doc.verify() {
        Ok(()) => (Ok(Some(doc)), Some(digest)),
        Err(err) => (Err(err), Some(digest)),
    }
}

/// Reads and verifies an on-disk `recovery.json` file. Returns `Ok(None)` if absent.
///
/// Refuses symlinks, non-regular files, and files exceeding [`MAX_WAL_FILE_BYTES`].
pub fn read_and_verify_wal(path: &Path) -> Result<Option<WalDocument>, WalError> {
    read_and_verify_wal_with_hash(path).0
}

/// The old version owns its own lock. Detect unfinished recovery without modifying its state.
pub fn check_legacy_recovery() -> Result<(), WalError> {
    let path = wal_path_for(true)?;
    check_legacy_journal(&path, current_os_boot_id)
}

fn check_legacy_journal(
    path: &Path,
    live_boot_fn: impl FnOnce() -> String,
) -> Result<(), WalError> {
    let Some(doc) = read_and_verify_wal(path)? else {
        return Ok(());
    };
    if doc.payload.entries.is_empty() {
        return Ok(());
    }
    let wal_boot = doc.payload.os_boot_id.as_str();
    if !wal_boot.is_empty() && wal_boot != "os-boot-unknown" {
        let live_boot = live_boot_fn();
        if !live_boot.is_empty() && live_boot != "os-boot-unknown" && wal_boot != live_boot {
            return Ok(());
        }
    }
    Err(io::Error::other(format!("pending window recovery at {}", path.display())).into())
}

/// Computes the BLAKE3 digest of an on-disk regular non-symlink WAL file (bounded by
/// [`MAX_WAL_FILE_BYTES`]), returning `Ok(None)` if the file does not exist.
pub fn hash_wal_file_if_present(path: &Path) -> io::Result<Option<[u8; 32]>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "WAL recovery.json must be a regular non-symlink file",
        ));
    }
    if meta.len() > MAX_WAL_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("WAL recovery.json exceeds {MAX_WAL_FILE_BYTES} byte cap"),
        ));
    }
    let bytes = fs::read(path)?;
    Ok(Some(*blake3::hash(&bytes).as_bytes()))
}

/// Safely archives an unrecoverable or corrupt `recovery.json` regular file without overwriting
/// any prior archive (refuses symlinks, non-regular files, and symlinked parent directories).
///
/// When `expected_blake3` is `Some`, verifies the file's current BLAKE3 digest matches before
/// archiving so a newer WAL written while a modal dialog was open is never silently archived.
/// Returns `Ok(None)` if `path` no longer exists (e.g., already resolved by CLI recovery).
pub fn archive_wal_file(
    path: &Path,
    expected_blake3: Option<[u8; 32]>,
) -> io::Result<Option<PathBuf>> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAL path has no parent directory",
        ));
    };
    let parent_meta = fs::symlink_metadata(parent)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to archive WAL inside non-directory or symlinked parent",
        ));
    }
    if let Some(expected) = expected_blake3 {
        let Some(actual) = hash_wal_file_if_present(path)? else {
            return Ok(None);
        };
        if actual != expected {
            return Err(io::Error::other(
                "recovery.json changed while waiting for confirmation; re-run startup recovery",
            ));
        }
    } else {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to archive non-regular or symlink WAL file",
            ));
        }
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("recovery.json");
    let pid = std::process::id();
    for seq in 0u32..64 {
        let candidate = parent.join(format!("{file_name}.archived-{pid}-{seq}"));
        match fs::hard_link(path, &candidate) {
            Ok(()) => {
                if let Err(err) = fs::remove_file(path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    let _ = fs::remove_file(&candidate);
                    return Err(err);
                }
                return Ok(Some(candidate));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique archive filename for recovery.json",
    ))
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
    pub(crate) reused: OnceLock<bool>,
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
    #[cfg(all(target_os = "linux", debug_assertions))]
    pub opening: OnceLock<Instant>,
    #[cfg(all(target_os = "linux", debug_assertions))]
    pub open_scheduler: OnceLock<OnceLock<scheduler::Report>>,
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

    /// Fresh phase-one authorization for an X11 retry. Writers without
    /// serialized readback support must publish normally.
    fn write_x11_retry(&self, doc: &WalDocument, trace: Option<&WalPublication>) -> io::Result<()> {
        if let Some(t) = trace {
            let _ = t.reused.set(false);
            self.write_observed(doc, t)
        } else {
            self.write_wal(doc)
        }
    }

    /// Phase-2 non-blocking follow-up prune AFTER Stage A shows succeed.
    fn prune_wal(&self, doc: &WalDocument) -> io::Result<()>;
}

#[derive(Debug)]
struct PublicationState {
    // A retry can advance the ordering fence without changing the shutdown image.
    logical_seq: u64,
    physical_seq: u64,
    #[cfg(unix)]
    physical_stamp: Option<(u64, String)>,
}

impl PublicationState {
    #[cfg(unix)]
    fn covers(&self, path: &Path, doc: &WalDocument) -> bool {
        let Some((time, seal)) = &self.physical_stamp else {
            return false;
        };
        // Reconstruct the exact canonical image, varying only sequence and time.
        // Check its seal before reading; a different snapshot needs a real write.
        let mut payload = doc.payload.clone();
        payload.wal_seq = self.physical_seq;
        payload.updated_at_ms = *time;
        let Ok(expected) = WalDocument::seal(payload) else {
            return false;
        };
        if expected.blake3_hex != *seal {
            return false;
        }
        let Ok(bytes) = serde_json::to_vec(&expected) else {
            return false;
        };
        u64::try_from(bytes.len()).is_ok_and(|n| n <= MAX_WAL_FILE_BYTES)
            && aero_ipc::unix_sec::read_private_file_0600_bounded(path, bytes.len())
                .is_ok_and(|actual| actual == bytes)
    }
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
    publication: Mutex<Option<PublicationState>>,
    #[cfg(all(target_os = "linux", debug_assertions))]
    sample_scheduler: bool,
    #[cfg(all(target_os = "linux", debug_assertions))]
    sample_open: bool,
    #[cfg(target_os = "linux")]
    closing: std::sync::atomic::AtomicBool,
    #[cfg(all(test, target_os = "linux"))]
    write_gate: Option<WriteGate>,
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WritePoint {
    BeforeLock,
    Staged,
    Admitted,
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Debug)]
struct WriteGate {
    point: WritePoint,
    entered: tokio::sync::Notify,
    finishing: tokio::sync::Notify,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl DiskWalWriter {
    #[must_use]
    pub const fn new(path: PathBuf) -> Self {
        Self {
            path,
            temp_seq: AtomicU64::new(1),
            publication: Mutex::new(Some(PublicationState {
                logical_seq: 0,
                physical_seq: 0,
                #[cfg(unix)]
                physical_stamp: None,
            })),
            #[cfg(all(target_os = "linux", debug_assertions))]
            sample_scheduler: false,
            #[cfg(all(target_os = "linux", debug_assertions))]
            sample_open: false,
            #[cfg(target_os = "linux")]
            closing: std::sync::atomic::AtomicBool::new(false),
            #[cfg(all(test, target_os = "linux"))]
            write_gate: None,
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

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[must_use]
    pub fn with_gnome_open_scheduler(mut self) -> Self {
        self.sample_open = true;
        self
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Off-actor shutdown barrier: reject queued writes and join any rename
    /// already inside the writer lock before releasing the session lock.
    pub fn finish(&self) -> io::Result<()> {
        self.finish_sequence().map(|_| ())
    }

    fn finish_sequence(&self) -> io::Result<Option<u64>> {
        #[cfg(all(test, target_os = "linux"))]
        if let Some(gate) = &self.write_gate {
            gate.finishing.notify_one();
        }
        let mut guard = self
            .publication
            .lock()
            .map_err(|_| io::Error::other("WAL write lock poisoned"))?;
        Ok(guard.take().map(|state| state.physical_seq))
    }

    /// Stop admitting Wayland publications without waiting for disk I/O.
    /// A rename past the final check still holds the lock; `finish` joins it.
    #[cfg(target_os = "linux")]
    pub fn begin_close(&self) {
        self.closing.store(true, Ordering::Release);
    }

    /// Off-actor under the session lock. `KWin` receipts cover only the exact
    /// snapshot sent for restoration; GNOME reports all live bridge ownership.
    /// `Ok(false)` means shutdown completed without proof of a clean journal.
    #[cfg(target_os = "linux")]
    pub fn finish_wayland(
        &self,
        summary: Option<aero_platform::RestoreSummary>,
        kde_entries: Option<&[RecoveryEntry]>,
    ) -> io::Result<bool> {
        let Some(seq) = self.finish_sequence()? else {
            return Ok(false);
        };
        if !summary.is_some_and(aero_platform::RestoreSummary::all_restored) {
            return Ok(false);
        }
        if let Some(entries) = kde_entries {
            if seq == 0 {
                // This writer has no claim on a previous daemon's file.
                return Ok(entries.is_empty()
                    && fs::symlink_metadata(self.path())
                        .is_err_and(|err| err.kind() == io::ErrorKind::NotFound));
            }
            let Some(doc) = read_and_verify_wal(self.path()).map_err(io::Error::other)? else {
                return Ok(false);
            };
            if doc.payload.daemon_pid != std::process::id()
                || doc.payload.wal_seq != seq
                || doc.payload.entries != entries
            {
                return Ok(false);
            }
        }
        remove_wal_if_present(self.path())?;
        Ok(true)
    }

    #[cfg(all(test, target_os = "linux"))]
    fn pause_write(&self, point: WritePoint) -> io::Result<()> {
        if let Some(gate) = self.write_gate.as_ref().filter(|g| g.point == point) {
            gate.entered.notify_one();
            gate.release
                .lock()
                .map_err(|_| io::Error::other("rename gate poisoned"))?
                .recv_timeout(std::time::Duration::from_secs(10))
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn publish(
        &self,
        doc: &WalDocument,
        trace: Option<&WalPublication>,
        retry: bool,
    ) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if self.closing.load(Ordering::Acquire) {
            return Err(io::Error::other("WAL writer closed"));
        }
        #[cfg(all(test, target_os = "linux"))]
        self.pause_write(WritePoint::BeforeLock)?;
        let mut seq_guard = self
            .publication
            .lock()
            .map_err(|_| io::Error::other("WAL write lock poisoned"))?;
        if let Some(t) = trace {
            let _ = t.locked.set(Instant::now());
        }
        // A writer queued behind another publication may have passed the
        // fast check before shutdown. Don't start new I/O in that case.
        #[cfg(target_os = "linux")]
        if self.closing.load(Ordering::Acquire) {
            return Err(io::Error::other("WAL writer closed"));
        }
        let last = seq_guard
            .as_mut()
            .ok_or_else(|| io::Error::other("WAL writer closed"))?;
        if doc.payload.wal_seq < last.logical_seq {
            // A successful phase 1 authorizes hiding; a successful phase 2
            // releases recovery. Neither is true for a skipped publication.
            return Err(io::Error::other("superseded WAL sequence"));
        }

        if retry {
            doc.verify().map_err(io::Error::other)?;
            #[cfg(unix)]
            if last.covers(&self.path, doc) {
                #[cfg(target_os = "linux")]
                if self.closing.load(Ordering::Acquire) {
                    return Err(io::Error::other("WAL writer closed"));
                }
                last.logical_seq = doc.payload.wal_seq;
                if let Some(t) = trace {
                    let _ = t.reused.set(true);
                }
                return Ok(());
            }
            if let Some(t) = trace {
                let _ = t.reused.set(false);
            }
        }
        self.write_atomic(doc, trace)?;
        last.logical_seq = doc.payload.wal_seq;
        last.physical_seq = doc.payload.wal_seq;
        #[cfg(unix)]
        {
            last.physical_stamp = Some((doc.payload.updated_at_ms, doc.blake3_hex.clone()));
        }
        Ok(())
    }

    fn write_atomic(&self, doc: &WalDocument, trace: Option<&WalPublication>) -> io::Result<()> {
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
        #[cfg(all(target_os = "linux", debug_assertions))]
        let probe = preparation.filter(|_| self.sample_open).map(|p| {
            let slot = p.open_scheduler.get_or_init(OnceLock::new);
            (slot, scheduler::Sample::begin())
        });
        #[cfg(all(target_os = "linux", debug_assertions))]
        if let Some(p) = preparation {
            let _ = p.opening.set(Instant::now());
        }
        let file = opts.open(&tmp_path);
        if let Some(p) = preparation {
            let opened = file.as_ref().ok().map(|_| Instant::now());
            if let Some(end) = opened {
                let _ = p.opened.set(end);
            }
            #[cfg(all(target_os = "linux", debug_assertions))]
            if let (Some((slot, sample)), Some(start)) = (probe, p.opening.get()) {
                let _ = slot.set(sample.finish(*start, opened.unwrap_or_else(Instant::now)));
            }
        }
        // Only clean up a temporary file we successfully created.
        let mut file = file?;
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

        #[cfg(all(test, target_os = "linux"))]
        self.pause_write(WritePoint::Staged)?;
        #[cfg(target_os = "linux")]
        if self.closing.load(Ordering::Acquire) {
            let _ = fs::remove_file(&tmp_path);
            return Err(io::Error::other("WAL writer closed"));
        }
        #[cfg(all(test, target_os = "linux"))]
        self.pause_write(WritePoint::Admitted)?;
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
        Ok(())
    }
}

impl WalWriter for DiskWalWriter {
    fn write_wal(&self, doc: &WalDocument) -> io::Result<()> {
        self.publish(doc, None, false)
    }

    fn write_observed(&self, doc: &WalDocument, trace: &WalPublication) -> io::Result<()> {
        self.publish(doc, Some(trace), false)
    }

    fn write_x11_retry(&self, doc: &WalDocument, trace: Option<&WalPublication>) -> io::Result<()> {
        self.publish(doc, trace, true)
    }

    fn prune_wal(&self, doc: &WalDocument) -> io::Result<()> {
        self.publish(doc, None, false)
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(grandparent) = dir.parent()
        && !grandparent.as_os_str().is_empty()
    {
        fs::create_dir_all(grandparent)?;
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

#[cfg(all(test, target_os = "linux"))]
mod retry_tests;

#[cfg(test)]
pub(crate) mod tests {
    use aero_platform::{HideMethod, PlatformWindowHandle, Point};

    use super::*;

    pub(crate) fn sample_payload(seq: u64) -> WalPayload {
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
    fn upgrade_requires_clean_legacy_journal_and_preserves_bytes() -> Result<(), WalError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recovery.json");
        check_legacy_journal(&path, || "test-boot".to_owned())?;
        let mut payload = sample_payload(1);
        let bytes = serde_json::to_vec(&WalDocument::seal(payload.clone())?)?;
        for input in [b"broken".as_slice(), bytes.as_slice()] {
            fs::write(&path, input)?;
            assert!(check_legacy_journal(&path, || payload.os_boot_id.clone()).is_err());
            assert_eq!(fs::read(&path)?, input);
        }
        payload.entries.clear();
        fs::write(&path, serde_json::to_vec(&WalDocument::seal(payload)?)?)?;
        check_legacy_journal(&path, || "test-boot".to_owned())?;
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(check_legacy_journal(&link, || "test-boot".to_owned()).is_err());
        }
        Ok(())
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

    #[cfg(target_os = "linux")]
    fn wayland_hide(entry: &RecoveryEntry) -> aero_platform::DesiredLayoutPlan {
        aero_platform::DesiredLayoutPlan {
            plan_id: 2,
            wal_seq: 2,
            hides: vec![aero_platform::WindowHideOp {
                handle: entry.handle,
                tx_gen: 2,
                topology_epoch: 0,
                method: entry.hide_method,
                corner_attempt: None,
                resize_park: None,
                park_position: None,
                restore_rect: entry.restore_rect,
            }],
            recovery_entries: vec![entry.clone()],
            ..Default::default()
        }
    }

    #[cfg(target_os = "linux")]
    fn gate_writer(disk: &mut DiskWalWriter, point: WritePoint) -> std::sync::mpsc::SyncSender<()> {
        let (release, rx) = std::sync::mpsc::sync_channel(1);
        disk.write_gate = Some(WriteGate {
            point,
            entered: tokio::sync::Notify::new(),
            finishing: tokio::sync::Notify::new(),
            release: Mutex::new(rx),
        });
        release
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn wayland_shutdown_joins_timed_out_publication() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::sync::Arc;
        use std::time::Duration;

        use aero_config::TargetProfile;
        use aero_platform::mock::MockPlatformBackend;
        use aero_platform::{ApplyOutcome, RestoreSummary, SimClock};

        use crate::{PlanCoordinator, PlanCoordinatorConfig};

        for (point, confirmed, profile) in [
            (WritePoint::Staged, false, TargetProfile::LinuxGnome),
            (WritePoint::Admitted, false, TargetProfile::LinuxGnome),
            (WritePoint::Admitted, true, TargetProfile::LinuxGnome),
            (WritePoint::Admitted, true, TargetProfile::LinuxKde),
        ] {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("state/recovery.json");
            let mut disk = DiskWalWriter::new(path.clone());
            disk.write_wal(&WalDocument::seal(sample_payload(1))?)?;
            let original = fs::read(&path)?;
            let release = gate_writer(&mut disk, point);
            let disk = Arc::new(disk);
            let backend = Arc::new(MockPlatformBackend::new(profile.default_capabilities()));
            let config = PlanCoordinatorConfig::default();
            let timeout = config.wal_timeout + Duration::from_millis(1);
            let coordinator = Arc::new(PlanCoordinator::new(backend.clone(), disk.clone(), config));
            let mut entry = sample_payload(2).entries.remove(0);
            entry.hide_method = HideMethod::WaylandMinimize;
            entry.parked_corner_pos = None;
            let clock = SimClock::new(0);
            let start = clock.advance_ms(123);
            let mut task = tokio::spawn(coordinator.clone().execute_plan_async(
                wayland_hide(&entry),
                vec![],
                start.0 / 1_000,
            ));
            let gate = disk.write_gate.as_ref().ok_or("missing gate")?;
            tokio::select! {
                () = gate.entered.notified() => {}
                result = &mut task => panic!("plan ended before rename: {result:?}"),
            }
            let now = clock.advance_ms(timeout.as_millis().try_into()?);
            tokio::time::advance(Duration::from_micros(
                now.saturating_duration_since_us(start),
            ))
            .await;
            assert!(matches!(task.await?.as_slice(),
                [ApplyOutcome::WalFailed { wal_seq: 2, reason, .. }] if reason.contains("bounded timeout")));
            assert!(!backend.is_hidden(entry.handle));
            disk.begin_close();
            coordinator.wait_in_flight_idle().await;
            assert_eq!(coordinator.current_recovery_entries(), []);
            let staged = fs::read(
                path.with_file_name(format!(".recovery.json.tmp.{}.2", std::process::id())),
            )?;
            let doc: WalDocument = serde_json::from_slice(&staged)?;
            doc.verify()?;
            assert_eq!(doc.payload.updated_at_ms, 123);
            assert_eq!(doc.payload.entries, [entry]);
            let outgoing = disk.clone();
            let summary = RestoreSummary {
                restored: usize::from(profile == TargetProfile::LinuxGnome),
                failed: usize::from(!confirmed),
            };
            let snapshot = coordinator.current_recovery_entries();
            let mut finish = tokio::task::spawn_blocking(move || {
                let kde = (profile == TargetProfile::LinuxKde).then_some(snapshot.as_slice());
                outgoing.finish_wayland(Some(summary), kde)
            });
            tokio::select! {
                () = gate.finishing.notified() => {}
                result = &mut finish => panic!("shutdown skipped finish: {result:?}"),
            }
            assert!(!finish.is_finished());
            assert_eq!(fs::read(&path)?, original);
            release.send(())?;
            let removed = confirmed && profile == TargetProfile::LinuxGnome;
            assert_eq!(finish.await??, removed);
            if removed {
                assert!(!path.try_exists()?);
                DiskWalWriter::new(path.clone())
                    .write_wal(&WalDocument::seal(sample_payload(1))?)?;
            }
            let expected = if point == WritePoint::Admitted && !removed {
                staged
            } else {
                original
            };
            let stale = WalDocument::seal(sample_payload(3))?;
            assert!(disk.write_wal(&stale).is_err());
            assert!(disk.prune_wal(&stale).is_err());
            assert_eq!(fs::read(&path)?, expected);
            assert_eq!(
                fs::read_dir(path.parent().ok_or("missing parent")?)?.count(),
                1
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wayland_close_rejects_queued_prune_before_disk_io()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let mut disk = DiskWalWriter::new(state.join("recovery.json"));
        let release = gate_writer(&mut disk, WritePoint::BeforeLock);
        let disk = std::sync::Arc::new(disk);
        let queued = disk.clone();
        let doc = WalDocument::seal(sample_payload(1))?;
        let mut task = tokio::task::spawn_blocking(move || queued.prune_wal(&doc));
        let gate = disk.write_gate.as_ref().ok_or("missing gate")?;
        tokio::select! {
            () = gate.entered.notified() => {}
            result = &mut task => panic!("prune did not queue: {result:?}"),
        }
        disk.begin_close();
        release.send(())?;
        assert!(task.await?.is_err());
        assert!(!state.try_exists()?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kwin_idle_shutdown_distinguishes_absence_from_unclaimed_journal() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("recovery.json");
        let summary = Some(aero_platform::RestoreSummary::default());
        let finish = || DiskWalWriter::new(path.clone()).finish_wayland(summary, Some(&[]));
        assert!(finish()?);
        fs::write(&path, b"unclaimed")?;
        assert!(!finish()?);
        assert_eq!(fs::read(&path)?, b"unclaimed");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kwin_shutdown_only_removes_matching_publication() -> Result<(), Box<dyn std::error::Error>> {
        for case in [
            "match",
            "pid",
            "seq",
            "entries",
            "prior",
            "read-only",
            "failed",
        ] {
            let tmp = tempfile::tempdir()?;
            let disk = DiskWalWriter::new(tmp.path().join("state/recovery.json"));
            let mut payload = sample_payload(1);
            payload.daemon_pid = std::process::id();
            let snapshot = payload.entries.clone();
            disk.write_wal(&WalDocument::seal(payload.clone())?)?;
            let mut summary = Some(aero_platform::RestoreSummary {
                restored: 1,
                failed: 0,
            });
            match case {
                "pid" => payload.daemon_pid ^= 1,
                "seq" => payload.wal_seq += 1,
                "entries" => payload.entries[0].pid += 1,
                "read-only" => summary = None,
                "failed" => {
                    summary = Some(aero_platform::RestoreSummary {
                        restored: 0,
                        failed: 1,
                    });
                }
                _ => {}
            }
            let other = DiskWalWriter::new(disk.path().to_owned());
            other.write_wal(&WalDocument::seal(payload)?)?;
            let before = fs::read(disk.path())?;
            let fresh = DiskWalWriter::new(disk.path().to_owned());
            let writer = if case == "prior" { &fresh } else { &disk };
            writer.begin_close();
            assert_eq!(
                writer.finish_wayland(summary, Some(&snapshot))?,
                case == "match",
                "{case}"
            );
            if case == "match" {
                assert!(!disk.path().try_exists()?);
            } else {
                assert_eq!(fs::read(disk.path())?, before, "{case}");
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_poisoned_writer_never_authorizes_removal() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = tempfile::tempdir()?;
        let disk = DiskWalWriter::new(tmp.path().join("state/recovery.json"));
        disk.write_wal(&WalDocument::seal(sample_payload(1))?)?;
        let original = fs::read(disk.path())?;
        let _ = std::panic::catch_unwind(|| {
            let _guard = disk.publication.lock();
            panic!("interrupted writer");
        });
        assert!(
            disk.finish_wayland(Some(aero_platform::RestoreSummary::default()), Some(&[]))
                .is_err()
        );
        assert_eq!(fs::read(disk.path())?, original);
        Ok(())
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
    fn gnome_wal_collision_stops_at_exclusive_creation() -> io::Result<()> {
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
        #[cfg(all(target_os = "linux", debug_assertions))]
        let writer = writer.with_gnome_open_scheduler();
        let next = WalDocument::seal(sample_payload(2)).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            writer
                .write_observed(&next, &trace)
                .is_err_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
        );
        let p = trace.gnome.as_ref().unwrap_or_else(|| panic!("no trace"));
        assert!(p.dir_ready.get().is_some() && p.encoded.get().is_some());
        #[cfg(all(target_os = "linux", debug_assertions))]
        {
            assert!(p.opening.get().is_some());
            assert!(p.open_scheduler.get().and_then(OnceLock::get).is_some());
            assert!(trace.scheduler.get().is_none());
        }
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

    #[test]
    fn legacy_recovery_ignores_prior_boot_and_avoids_boot_probe_when_absent()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let legacy = tmp.path().join("legacy/recovery.json");

        // Absent legacy file must not invoke boot probe.
        check_legacy_journal(&legacy, || panic!("must not query boot id when absent"))?;

        // Non-empty legacy file from a prior boot is ignored without modifying it.
        let mut payload = sample_payload(1);
        payload.os_boot_id = "boot-old".to_owned();
        let doc = WalDocument::seal(payload)?;
        DiskWalWriter::new(legacy.clone()).write_wal(&doc)?;
        let raw_before = fs::read(&legacy)?;

        check_legacy_journal(&legacy, || "boot-new".to_owned())?;
        assert_eq!(fs::read(&legacy)?, raw_before);

        // Same boot and unknown boot still block startup.
        assert!(check_legacy_journal(&legacy, || "boot-old".to_owned()).is_err());
        assert!(check_legacy_journal(&legacy, || "os-boot-unknown".to_owned()).is_err());
        Ok(())
    }

    #[test]
    fn archive_wal_file_moves_without_overwriting_and_rejects_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        fs::create_dir(&state)?;
        let wal = state.join("recovery.json");

        assert_eq!(archive_wal_file(&wal, None)?, None);

        fs::write(&wal, b"first")?;
        let first_hash = hash_wal_file_if_present(&wal)?;
        // Mismatched BLAKE3 digest must refuse to archive (prevents cross-modal TOCTOU).
        assert!(archive_wal_file(&wal, Some([0u8; 32])).is_err());
        assert!(wal.exists());

        let Some(first_arch) = archive_wal_file(&wal, first_hash)? else {
            return Err("expected first archive path".into());
        };
        assert!(!wal.exists());
        assert_eq!(fs::read(&first_arch)?, b"first");

        // A second archive must not overwrite the first archive.
        fs::write(&wal, b"second")?;
        let Some(second_arch) = archive_wal_file(&wal, None)? else {
            return Err("expected second archive path".into());
        };
        assert_ne!(first_arch, second_arch);
        assert_eq!(fs::read(&first_arch)?, b"first");
        assert_eq!(fs::read(&second_arch)?, b"second");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = state.join("recovery.json");
            symlink(&second_arch, &link)?;
            assert!(archive_wal_file(&link, None).is_err());
        }
        Ok(())
    }
}
