#![allow(unsafe_code)]

//! Audited Unix domain socket security primitives (`TDD.md §5.2`, `AGENTS.md §4–§5`).
//!
//! All `unsafe` FFI calls into `libc` are strictly contained in this module, every block carries
//! a `// SAFETY:` justification, all opened descriptors set `O_CLOEXEC`, and zero paths use `/tmp`
//! or `$TMPDIR`.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Returns the current effective user ID (`geteuid(2)`).
#[must_use]
pub fn current_euid() -> u32 {
    // SAFETY: `geteuid` is thread-safe, takes no pointers, and cannot fail.
    unsafe { libc::geteuid() }
}

/// Checks whether a Unix process ID is currently alive (zombie-aware on Linux via `/proc` and on
/// macOS via `proc_pidinfo(PROC_PIDT_SHORTBSDINFO)` checking `pbsi_status != SZOMB` — `TDD.md §10.2`, `C2`).
#[must_use]
pub fn is_unix_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(pid_i32) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 0 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(close_paren) = stat.rfind(')')
        {
            let state = stat[close_paren + 1..]
                .trim_start()
                .chars()
                .next()
                .unwrap_or('?');
            return !matches!(state, 'Z' | 'X');
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
        let expected_size =
            libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).unwrap_or(0);
        // SAFETY: `info` is valid aligned writable storage of `expected_size` bytes for
        // `PROC_PIDT_SHORTBSDINFO`; `proc_pidinfo` writes at most `expected_size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid_i32,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                info.as_mut_ptr().cast::<libc::c_void>(),
                expected_size,
            )
        };
        if n >= expected_size && expected_size > 0 {
            // SAFETY: `proc_pidinfo` returned `>= size_of::<proc_bsdshortinfo>()`, initializing `info`.
            let info = unsafe { info.assume_init() };
            return info.pbsi_status != libc::SZOMB;
        }
    }

    // SAFETY: `kill(pid, 0)` sends no signal and only checks process existence/permission.
    let rc = unsafe { libc::kill(pid_i32, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Sends `SIGTERM` to a specific positive PID (`pid > 0`, never process-group `0` or broadcast `-1`).
pub fn send_sigterm(pid: u32) -> io::Result<()> {
    let pid_t = libc::pid_t::try_from(pid).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "PID out of positive pid_t range",
        )
    })?;
    if pid_t <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PID must be strictly positive",
        ));
    }
    // SAFETY: `pid_t` is strictly positive (`> 0`), targeting a single OS process with `SIGTERM`.
    let rc = unsafe { libc::kill(pid_t, libc::SIGTERM) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Resolves a hardened private per-user state directory (strictly ignoring `AEROGRID_SOCKET`,
/// `/tmp`, and `$TMPDIR` — `TDD.md §5.2, §10.2`, `AGENTS.md §4`).
pub fn resolve_private_state_dir() -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let pw_home = resolve_passwd_home_dir(current_euid())?;
        Ok(pw_home.join(".local").join("state").join("aerogrid"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let euid = current_euid();
        if let Ok(xdg_runtime) = std::env::var("XDG_RUNTIME_DIR") {
            let p = PathBuf::from(&xdg_runtime);
            if !xdg_runtime.is_empty() && p.is_absolute() {
                return Ok(p.join("aerogrid"));
            }
        }
        let run_user = PathBuf::from(format!("/run/user/{euid}"));
        if is_owned_0700_dir(&run_user, euid) {
            return Ok(run_user.join("aerogrid"));
        }
        let state_base = match std::env::var_os("XDG_STATE_HOME") {
            Some(v) if !v.is_empty() && Path::new(&v).is_absolute() => PathBuf::from(v),
            _ => home_dir_path()?.join(".local").join("state"),
        };
        Ok(state_base.join("aerogrid"))
    }
}

/// Appends a bounded diagnostic line to the user's private `0600` startup log file
/// (`~/Library/Logs/AeroGrid/startup.log` on macOS; `<state_dir>/startup.log` on other Unix).
///
/// Uses `getpwuid_r` fallback when `HOME` is scrubbed by `launchd`, enforces `0700` non-symlink
/// directory ownership, opens with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verifies `fstat`
/// ownership and regular-file type, caps each entry at 16 KiB, and truncates before exceeding
/// 256 KiB.
pub fn append_private_startup_log(message: &str) -> io::Result<PathBuf> {
    let log_dir = {
        #[cfg(target_os = "macos")]
        {
            let euid = current_euid();
            resolve_passwd_home_dir(euid)?
                .join("Library")
                .join("Logs")
                .join("AeroGrid")
        }
        #[cfg(not(target_os = "macos"))]
        {
            resolve_private_state_dir()?
        }
    };
    append_private_startup_log_in_dir(&log_dir, message)
}

/// Implementation of [`append_private_startup_log`] scoped to a specific private directory
/// (exposed for deterministic unit testing).
pub fn append_private_startup_log_in_dir(log_dir: &Path, message: &str) -> io::Result<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const MAX_ENTRY_BYTES: usize = 16 * 1024;
    const MAX_LOG_BYTES: u64 = 256 * 1024;

    let euid = current_euid();
    if let Some(parent) = log_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut dir_builder = fs::DirBuilder::new();
    dir_builder.mode(0o700);
    match dir_builder.create(log_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }

    let dir_cstr = path_to_cstring(log_dir)?;
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` opens only a real
    // directory leaf without following symlinks and prevents FD inheritance into child processes.
    let raw_dir_fd = unsafe {
        libc::open(
            dir_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_dir_fd >= 0` is a newly created descriptor transferred to `OwnedFd`.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir_fd) };
    verify_dir_fd_owner_and_mode(dir_fd.as_raw_fd(), euid)?;

    let file_name =
        CString::new("startup.log").map_err(|_| io::Error::other("invalid static log filename"))?;
    // SAFETY: `openat` uses our verified `dir_fd` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` and `0600`.
    let raw_file_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_CREAT
                | libc::O_WRONLY
                | libc::O_APPEND
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_file_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_file_fd >= 0` is a newly created descriptor transferred to `fs::File`.
    let mut file = unsafe { fs::File::from_raw_fd(raw_file_fd) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.uid() != euid || (meta.permissions().mode() & 0o077) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "startup.log must be a private 0600 regular file owned by the current user",
        ));
    }

    let trimmed = if message.len() > MAX_ENTRY_BYTES {
        let mut end = MAX_ENTRY_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        &message[..end]
    } else {
        message
    };
    let line = format!("[pid={}] {}\n", std::process::id(), trimmed.trim_end());
    if meta.len().saturating_add(line.len() as u64) > MAX_LOG_BYTES {
        file.set_len(0)?;
    }
    file.write_all(line.as_bytes())?;
    Ok(log_dir.join("startup.log"))
}

/// Verifies the peer's effective UID over a connected Unix domain socket using `SO_PEERCRED`
/// (Linux) or `getpeereid` (macOS/BSD), enforcing `peer_uid == current_euid()` (`TDD.md §5.2`).
pub fn verify_peer_uid(fd: RawFd) -> io::Result<u32> {
    let expected = current_euid();
    let peer_uid = query_peer_uid(fd)?;
    if peer_uid != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IPC peer UID mismatch: expected {expected}, got {peer_uid}"),
        ));
    }
    Ok(peer_uid)
}

#[cfg(target_os = "linux")]
fn query_peer_uid(fd: RawFd) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = u32::try_from(std::mem::size_of::<libc::ucred>())
        .map_err(|_| io::Error::other("ucred size overflow"))?;
    // SAFETY: `fd` is a valid connected AF_UNIX socket descriptor passed by the caller; `cred`
    // is a properly aligned mutable `libc::ucred` whose exact byte size is passed in `len`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast::<libc::c_void>(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if usize::try_from(len).ok() != Some(std::mem::size_of::<libc::ucred>()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SO_PEERCRED returned truncated ucred payload",
        ));
    }
    Ok(cred.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn query_peer_uid(fd: RawFd) -> io::Result<u32> {
    let mut uid: libc::uid_t = u32::MAX;
    let mut gid: libc::gid_t = u32::MAX;
    // SAFETY: `fd` is a valid connected AF_UNIX socket descriptor; `uid` and `gid` are valid
    // aligned stack output pointers owned exclusively by this frame.
    let rc = unsafe { libc::getpeereid(fd, &raw mut uid, &raw mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
fn query_peer_uid(_fd: RawFd) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peer credential verification is unsupported on this Unix target",
    ))
}

/// Resolves the hardened default Unix domain socket path for the active OS (`TDD.md §5.2`).
///
/// Never uses `/tmp` or macOS `$TMPDIR` (`_CS_DARWIN_USER_TEMP_DIR`).
pub fn resolve_default_socket_path() -> io::Result<PathBuf> {
    if let Ok(override_path) = std::env::var("AEROGRID_SOCKET")
        && !override_path.is_empty()
    {
        return Ok(PathBuf::from(override_path));
    }

    #[cfg(target_os = "macos")]
    {
        resolve_macos_default_socket_path()
    }
    #[cfg(not(target_os = "macos"))]
    {
        resolve_linux_default_socket_path()
    }
}

#[cfg(not(target_os = "macos"))]
fn resolve_linux_default_socket_path() -> io::Result<PathBuf> {
    let euid = current_euid();
    if let Ok(xdg_runtime) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg_runtime.is_empty()
    {
        return Ok(PathBuf::from(xdg_runtime)
            .join("aerogrid")
            .join("aerogrid.sock"));
    }

    let run_user = PathBuf::from(format!("/run/user/{euid}"));
    if is_owned_0700_dir(&run_user, euid) {
        return Ok(run_user.join("aerogrid").join("aerogrid.sock"));
    }

    let state_base = if let Ok(xdg_state) = std::env::var("XDG_STATE_HOME") {
        if xdg_state.is_empty() {
            home_dir_path()?.join(".local").join("state")
        } else {
            PathBuf::from(xdg_state)
        }
    } else {
        home_dir_path()?.join(".local").join("state")
    };
    Ok(state_base.join("aerogrid").join("aerogrid.sock"))
}

#[cfg(target_os = "macos")]
fn resolve_macos_default_socket_path() -> io::Result<PathBuf> {
    const MAX_SUN_PATH_BYTES: usize = 103;
    let pw_home = resolve_passwd_home_dir(current_euid())?;
    let primary = pw_home
        .join(".local")
        .join("state")
        .join("aerogrid")
        .join("s.sock");
    if primary.as_os_str().as_bytes().len() <= MAX_SUN_PATH_BYTES {
        return Ok(primary);
    }
    let cache_dir = darwin_user_cache_dir()?;
    Ok(cache_dir.join("aerogrid").join("s.sock"))
}

/// Resolves the current effective user's home directory directly from the OS passwd database via
/// `getpwuid_r(3)` (safe under scrubbed `launchd`/`systemd` environments where `HOME` is unset).
pub fn resolve_current_user_home_dir() -> io::Result<PathBuf> {
    resolve_passwd_home_dir(current_euid())
}

fn resolve_passwd_home_dir(uid: u32) -> io::Result<PathBuf> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf_size = 4096usize;
    let mut buf = vec![0u8; buf_size];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    loop {
        // SAFETY: `getpwuid_r` is thread-safe; `pwd`, `buf`, and `result` are valid non-overlapping
        // mutable buffers owned by this frame, with exact capacity passed in `buf.len()`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && buf_size < 65_536 {
            buf_size = buf_size.saturating_mul(2);
            buf.resize(buf_size, 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "failed to resolve user home directory via getpwuid_r",
            ));
        }
        break;
    }
    // SAFETY: `rc == 0` and `result` is non-null, so `pwd` is initialized and `pw_dir` points
    // to a NUL-terminated string inside `buf`.
    let dir_cstr = unsafe {
        let initialized = pwd.assume_init_ref();
        if initialized.pw_dir.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "passwd entry has null pw_dir",
            ));
        }
        std::ffi::CStr::from_ptr(initialized.pw_dir)
    };
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(
        dir_cstr.to_bytes(),
    )))
}

#[cfg(target_os = "macos")]
fn darwin_user_cache_dir() -> io::Result<PathBuf> {
    let mut buf = vec![0u8; 1024];
    // SAFETY: `confstr(_CS_DARWIN_USER_CACHE_DIR, ...)` writes at most `buf.len()` bytes
    // (including trailing NUL) into our valid stack-owned vector buffer.
    let n = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_CACHE_DIR,
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if n == 0 || n > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "failed to resolve _CS_DARWIN_USER_CACHE_DIR",
        ));
    }
    let trimmed = &buf[..n.saturating_sub(1)];
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(trimmed)))
}

#[cfg(not(target_os = "macos"))]
fn home_dir_path() -> io::Result<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(&home);
        if !home.is_empty() && p.is_absolute() {
            return Ok(p);
        }
    }
    resolve_current_user_home_dir()
}

#[cfg(not(target_os = "macos"))]
fn is_owned_0700_dir(path: &Path, expected_uid: u32) -> bool {
    let Ok(c_path) = path_to_cstring(path) else {
        return false;
    };
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` only reads kernel
    // metadata on a NUL-terminated path and never follows a leaf symlink.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: `fd >= 0` is a freshly opened owned descriptor transferred immediately to `OwnedFd`.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    verify_dir_fd_owner_and_mode(owned.as_raw_fd(), expected_uid).is_ok()
}

fn verify_dir_fd_owner_and_mode(fd: RawFd, expected_uid: u32) -> io::Result<()> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is an open directory descriptor; `st` is valid aligned mutable storage.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, initializing `st`.
    let stat = unsafe { st.assume_init() };
    if stat.st_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "IPC directory owner mismatch: expected uid {expected_uid}, found {}",
                stat.st_uid
            ),
        ));
    }
    if (stat.st_mode & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "IPC directory permissions too permissive: {:04o} (must be 0700)",
                stat.st_mode & 0o777
            ),
        ));
    }
    Ok(())
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains embedded NUL byte",
        )
    })
}

/// Hardened RAII guard owning the locked `0700` leaf directory, `flock(s.lock)` descriptor,
/// bound socket filename, and optional `0600` `session.token` (`TDD.md §5.2`).
#[derive(Debug)]
pub struct HardenedSocketDir {
    dir_fd: OwnedFd,
    _lock_fd: OwnedFd,
    dir_path: PathBuf,
    sock_name: CString,
    token_created: bool,
}

impl HardenedSocketDir {
    /// Creates/verifies the `0700` leaf directory (`O_NOFOLLOW` + `fstat`), acquires exclusive
    /// non-blocking `flock(s.lock)`, and unlinks any stale socket file before binding.
    pub fn prepare(socket_path: &Path) -> io::Result<Self> {
        let dir_path = socket_path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC socket path has no parent directory",
            )
        })?;
        let sock_file_name = socket_path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC socket path has no file name",
            )
        })?;
        let sock_name = CString::new(sock_file_name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket file name contains embedded NUL",
            )
        })?;

        if let Some(grandparent) = dir_path.parent()
            && !grandparent.as_os_str().is_empty()
        {
            fs::create_dir_all(grandparent)?;
        }
        let mut dir_builder = fs::DirBuilder::new();
        dir_builder.mode(0o700);
        match dir_builder.create(dir_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }

        let dir_cstr = path_to_cstring(dir_path)?;
        // SAFETY: `open` with `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC` opens only a real directory
        // leaf without following symlinks and prevents FD inheritance into child processes.
        let raw_dir_fd = unsafe {
            libc::open(
                dir_cstr.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_dir_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_dir_fd >= 0` is a newly created descriptor transferred to `OwnedFd`.
        let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir_fd) };
        verify_dir_fd_owner_and_mode(dir_fd.as_raw_fd(), current_euid())?;

        let lock_name =
            CString::new("s.lock").map_err(|_| io::Error::other("invalid static lock filename"))?;
        // SAFETY: `openat` uses our verified `dir_fd` with `O_NOFOLLOW | O_CLOEXEC` and `0600`.
        let raw_lock_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                lock_name.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_lock_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_lock_fd >= 0` is owned exclusively by this frame until stored in `Self`.
        let lock_fd = unsafe { OwnedFd::from_raw_fd(raw_lock_fd) };

        // SAFETY: `flock` on our valid owned `lock_fd` is non-blocking (`LOCK_EX | LOCK_NB`).
        let flock_rc = unsafe { libc::flock(lock_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if flock_rc != 0 {
            let err = io::Error::last_os_error();
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another aerogrid-daemon instance holds s.lock: {err}"),
            ));
        }

        // Unlink any stale socket strictly AFTER acquiring `flock(s.lock)`.
        // SAFETY: `unlinkat` operates on our verified `dir_fd` and NUL-terminated `sock_name`.
        let unlink_rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), sock_name.as_ptr(), 0) };
        if unlink_rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }

        Ok(Self {
            dir_fd,
            _lock_fd: lock_fd,
            dir_path: dir_path.to_path_buf(),
            sock_name,
            token_created: false,
        })
    }
}

/// Outcome of a non-blocking exclusive `flock(s.lock)` probe (`TDD.md §10.2` Layer 2 watchdog).
#[derive(Debug)]
pub enum SocketLockAttempt {
    /// Lock acquired; no live daemon holds `s.lock`.
    Acquired(OwnedFd),
    /// Another process currently holds `s.lock`.
    HeldByAnotherProcess,
    /// Runtime directory does not exist (no live daemon owns a socket dir here).
    DirectoryMissing,
}

/// Attempts a non-blocking exclusive `flock` on the `s.lock` sibling of `socket_path`
/// (`TDD.md §10.2` Layer 2 watchdog).
pub fn try_acquire_socket_lock(socket_path: &Path) -> io::Result<SocketLockAttempt> {
    let dir_path = socket_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC socket path has no parent directory",
        )
    })?;
    let dir_cstr = path_to_cstring(dir_path)?;
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` verifies a real
    // directory without following leaf symlinks or leaking FDs across exec.
    let raw_dir_fd = unsafe {
        libc::open(
            dir_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir_fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(SocketLockAttempt::DirectoryMissing);
        }
        return Err(err);
    }
    // SAFETY: `raw_dir_fd >= 0` is owned by this frame until dropped.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir_fd) };
    verify_dir_fd_owner_and_mode(dir_fd.as_raw_fd(), current_euid())?;

    let lock_name =
        CString::new("s.lock").map_err(|_| io::Error::other("invalid static lock filename"))?;
    // SAFETY: `openat` operates on our verified `dir_fd` with `O_NOFOLLOW | O_CLOEXEC`.
    let raw_lock_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            lock_name.as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_lock_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_lock_fd >= 0` is transferred immediately to `OwnedFd`.
    let lock_fd = unsafe { OwnedFd::from_raw_fd(raw_lock_fd) };
    // SAFETY: `flock` on our owned descriptor is non-blocking (`LOCK_EX | LOCK_NB`).
    let rc = unsafe { libc::flock(lock_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Ok(SocketLockAttempt::HeldByAnotherProcess);
        }
        return Err(err);
    }
    Ok(SocketLockAttempt::Acquired(lock_fd))
}

impl HardenedSocketDir {
    /// Sets `0600` permissions on the bound socket via `fchmodat(..., AT_SYMLINK_NOFOLLOW)`
    /// (works reliably on both Linux and macOS where `fchmod` on a socket returns `EINVAL`).
    pub fn chmod_socket_0600(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        let flags: libc::c_int = 0;
        #[cfg(not(target_os = "linux"))]
        let flags: libc::c_int = libc::AT_SYMLINK_NOFOLLOW;

        // SAFETY: `dir_fd` is our verified `0700` leaf directory FD and `sock_name` is a valid
        // NUL-terminated filename inside it.
        let rc = unsafe {
            libc::fchmodat(
                self.dir_fd.as_raw_fd(),
                self.sock_name.as_ptr(),
                0o600,
                flags,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Atomically writes `session.token` (`0600`) inside the verified `0700` runtime directory.
    pub fn write_session_token_0600(&mut self, token_hex: &str) -> io::Result<PathBuf> {
        let tmp_name = CString::new("session.token.tmp")
            .map_err(|_| io::Error::other("invalid static tmp filename"))?;
        let final_name = CString::new("session.token")
            .map_err(|_| io::Error::other("invalid static token filename"))?;

        // Clean up any leftover temp file before `O_EXCL` create.
        // SAFETY: `dir_fd` is valid and owned; `tmp_name` is NUL-terminated.
        unsafe {
            let _ = libc::unlinkat(self.dir_fd.as_raw_fd(), tmp_name.as_ptr(), 0);
        }

        // SAFETY: `openat` creates a fresh `0600` regular file inside verified `dir_fd` with
        // `O_EXCL | O_NOFOLLOW | O_CLOEXEC`.
        let raw_fd = unsafe {
            libc::openat(
                self.dir_fd.as_raw_fd(),
                tmp_name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd >= 0` is exclusively owned; `File::from_raw_fd` takes ownership & closes it.
        let mut file = unsafe { fs::File::from_raw_fd(raw_fd) };
        file.write_all(token_hex.as_bytes())?;
        file.flush()?;
        drop(file);

        // SAFETY: atomic rename strictly within the verified `0700` `dir_fd`.
        let rename_rc = unsafe {
            libc::renameat(
                self.dir_fd.as_raw_fd(),
                tmp_name.as_ptr(),
                self.dir_fd.as_raw_fd(),
                final_name.as_ptr(),
            )
        };
        if rename_rc != 0 {
            return Err(io::Error::last_os_error());
        }
        self.token_created = true;
        Ok(self.dir_path.join("session.token"))
    }

    /// Removes any stale `session.token` inside the verified `0700` leaf directory when token
    /// authentication is disabled, preventing stale/corrupt token files from breaking clients.
    pub fn remove_session_token_if_present(&mut self) -> io::Result<()> {
        let final_name = CString::new("session.token")
            .map_err(|_| io::Error::other("invalid static token filename"))?;
        // SAFETY: `unlinkat` operates strictly within our verified `0700` `dir_fd`.
        let rc = unsafe { libc::unlinkat(self.dir_fd.as_raw_fd(), final_name.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }
        self.token_created = false;
        Ok(())
    }
}

impl Drop for HardenedSocketDir {
    fn drop(&mut self) {
        // SAFETY: `dir_fd` is still open and owned until after `drop` finishes; unlinking our
        // own socket and session token on clean shutdown is best-effort.
        unsafe {
            let _ = libc::unlinkat(self.dir_fd.as_raw_fd(), self.sock_name.as_ptr(), 0);
            if self.token_created
                && let Ok(tok) = CString::new("session.token")
            {
                let _ = libc::unlinkat(self.dir_fd.as_raw_fd(), tok.as_ptr(), 0);
            }
        }
    }
}

/// Safely reads `<socket_dir>/session.token` anchored to the verified `0700` parent directory
/// (`O_DIRECTORY | O_NOFOLLOW`), using `openat(..., O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)` to
/// prevent symlink TOCTOU and FIFO blocking hangs (`TDD.md §5.2`, `§10.1`).
pub fn read_sibling_session_token(socket_path: &Path) -> io::Result<Option<String>> {
    let Some(dir_path) = socket_path.parent() else {
        return Ok(None);
    };
    let dir_cstr = path_to_cstring(dir_path)?;
    // SAFETY: `open` opens only an existing non-symlink directory with `O_CLOEXEC`.
    let raw_dir_fd = unsafe {
        libc::open(
            dir_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir_fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    // SAFETY: `raw_dir_fd >= 0` is freshly opened and transferred immediately to `OwnedFd`.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir_fd) };
    let euid = current_euid();
    verify_dir_fd_owner_and_mode(dir_fd.as_raw_fd(), euid)?;

    let tok_name = CString::new("session.token")
        .map_err(|_| io::Error::other("invalid static token filename"))?;
    // SAFETY: `openat` uses verified `dir_fd` with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` so a
    // malicious FIFO or symlink cannot block or redirect the open.
    let raw_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            tok_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    // SAFETY: `raw_fd >= 0` is freshly opened and transferred immediately to `File`.
    let file = unsafe { fs::File::from_raw_fd(raw_fd) };
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `file.as_raw_fd()` is open; `st` is valid aligned mutable storage.
    if unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, initializing `st`.
    let stat = unsafe { st.assume_init() };
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG
        || stat.st_uid != euid
        || (stat.st_mode & 0o077) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "session.token must be a regular 0600 file owned by current user",
        ));
    }
    let mut buf = String::new();
    file.take(256).read_to_string(&mut buf)?;
    let trimmed = buf.trim().to_owned();
    Ok((!trimmed.is_empty()).then_some(trimmed))
}

/// Atomically writes a `0600` regular file inside a verified `0700` leaf directory using
/// `O_DIRECTORY | O_NOFOLLOW`, `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`, and `renameat`
/// (`TDD.md §10.2`, `C5`).
pub fn write_private_file_0600_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir_path = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file path has no parent directory",
        )
    })?;
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file path has no file name",
        )
    })?;
    let file_name_bytes = file_name.as_bytes();
    if file_name_bytes.is_empty()
        || file_name_bytes.contains(&b'/')
        || file_name_bytes == b"."
        || file_name_bytes == b".."
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid private file name",
        ));
    }
    let final_cstr = CString::new(file_name_bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "file name contains embedded NUL byte",
        )
    })?;

    if let Some(grandparent) = dir_path.parent()
        && !grandparent.as_os_str().is_empty()
    {
        fs::create_dir_all(grandparent)?;
    }
    let mut dir_builder = fs::DirBuilder::new();
    dir_builder.mode(0o700);
    match dir_builder.create(dir_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }

    let dir_cstr = path_to_cstring(dir_path)?;
    // SAFETY: `open` with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` opens only a real
    // non-symlink directory leaf and never leaks FDs to child processes.
    let raw_dir_fd = unsafe {
        libc::open(
            dir_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_dir_fd >= 0` is freshly opened and transferred immediately to `OwnedFd`.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir_fd) };
    verify_dir_fd_owner_and_mode(dir_fd.as_raw_fd(), current_euid())?;

    let mut nonce = [0u8; 8];
    fill_time_nonce(&mut nonce);
    let tmp_name_str = format!(
        ".tmp.{}.{:016x}",
        std::process::id(),
        u64::from_le_bytes(nonce)
    );
    let tmp_cstr = CString::new(tmp_name_str)
        .map_err(|_| io::Error::other("generated temp filename contains NUL"))?;

    // SAFETY: `openat` creates a fresh `0600` regular file inside verified `0700` `dir_fd` with
    // `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`.
    let raw_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            tmp_cstr.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd >= 0` is exclusively owned; `File::from_raw_fd` takes ownership & closes it.
    let mut file = unsafe { fs::File::from_raw_fd(raw_fd) };
    let write_res = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(err) = write_res {
        // SAFETY: cleanup of our own temp file strictly inside verified `dir_fd`.
        unsafe {
            let _ = libc::unlinkat(dir_fd.as_raw_fd(), tmp_cstr.as_ptr(), 0);
        }
        return Err(err);
    }

    // SAFETY: atomic `renameat` strictly inside verified `0700` `dir_fd`.
    let rename_rc = unsafe {
        libc::renameat(
            dir_fd.as_raw_fd(),
            tmp_cstr.as_ptr(),
            dir_fd.as_raw_fd(),
            final_cstr.as_ptr(),
        )
    };
    if rename_rc != 0 {
        let err = io::Error::last_os_error();
        // SAFETY: cleanup of our own temp file strictly inside verified `dir_fd`.
        unsafe {
            let _ = libc::unlinkat(dir_fd.as_raw_fd(), tmp_cstr.as_ptr(), 0);
        }
        return Err(err);
    }
    Ok(())
}

/// Safely reads a bounded `0600` regular file anchored to a verified `0700` parent directory using
/// `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` + `fstat` ownership/mode checks (`TDD.md §10.2`, `C5`).
pub fn read_private_file_0600_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let dir_path = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file path has no parent directory",
        )
    })?;
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file path has no file name",
        )
    })?;
    let name_cstr = CString::new(file_name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "file name contains embedded NUL byte",
        )
    })?;
    let dir_cstr = path_to_cstring(dir_path)?;
    // SAFETY: `open` opens only an existing non-symlink directory with `O_CLOEXEC`.
    let raw_dir_fd = unsafe {
        libc::open(
            dir_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_dir_fd >= 0` is freshly opened and transferred immediately to `OwnedFd`.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir_fd) };
    let euid = current_euid();
    verify_dir_fd_owner_and_mode(dir_fd.as_raw_fd(), euid)?;

    // SAFETY: `openat` anchored to verified `dir_fd` with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`
    // prevents symlink TOCTOU and FIFO blocking hangs.
    let raw_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            name_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd >= 0` is freshly opened and transferred immediately to `File`.
    let file = unsafe { fs::File::from_raw_fd(raw_fd) };
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `file.as_raw_fd()` is open; `st` is valid aligned mutable storage.
    if unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, initializing `st`.
    let stat = unsafe { st.assume_init() };
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG
        || stat.st_uid != euid
        || (stat.st_mode & 0o077) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private file must be a regular 0600 file owned by current user",
        ));
    }

    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut out = Vec::new();
    file.take(limit).read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("private file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(out)
}

fn fill_time_nonce(out: &mut [u8; 8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mixed = nanos ^ seq.rotate_left(17) ^ u64::from(std::process::id()).rotate_left(33);
    *out = mixed.to_le_bytes();
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn unix_pid_liveness_detects_self_and_rejects_zero() {
        assert!(is_unix_pid_alive(std::process::id()));
        assert!(!is_unix_pid_alive(0));
    }

    #[test]
    fn send_sigterm_rejects_zero_and_overflow_pids() {
        let zero_err = send_sigterm(0).err();
        assert_eq!(
            zero_err.as_ref().map(io::Error::kind),
            Some(io::ErrorKind::InvalidInput),
            "send_sigterm(0) must reject process-group broadcast"
        );
        let max_err = send_sigterm(u32::MAX).err();
        assert_eq!(
            max_err.as_ref().map(io::Error::kind),
            Some(io::ErrorKind::InvalidInput),
            "send_sigterm(u32::MAX) must reject -1 broadcast"
        );
    }

    #[test]
    fn private_file_0600_atomic_roundtrips_and_rejects_symlinks_and_permissive_dirs() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let state_dir = tmp.path().join("state");
        let target = state_dir.join("status.json");
        assert!(write_private_file_0600_atomic(&target, br#"{"ok":true}"#).is_ok());
        let Ok(bytes) = read_private_file_0600_bounded(&target, 1024) else {
            panic!("read failed");
        };
        assert_eq!(bytes, br#"{"ok":true}"#);

        // Oversized read rejected.
        assert!(read_private_file_0600_bounded(&target, 4).is_err());

        // Symlink file rejected on read.
        let link = state_dir.join("link.json");
        assert!(symlink(&target, &link).is_ok());
        assert!(read_private_file_0600_bounded(&link, 1024).is_err());

        // World-readable file rejected on read.
        assert!(fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).is_ok());
        assert!(read_private_file_0600_bounded(&target, 1024).is_err());

        // Permissive parent directory rejected on write.
        let bad_dir = tmp.path().join("bad_dir");
        assert!(fs::create_dir(&bad_dir).is_ok());
        assert!(fs::set_permissions(&bad_dir, fs::Permissions::from_mode(0o755)).is_ok());
        assert!(write_private_file_0600_atomic(&bad_dir.join("s.json"), b"x").is_err());
    }

    #[test]
    fn startup_log_enforces_0700_0600_nofollow_and_size_bounds() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir failed");
        };
        let log_dir = tmp.path().join("logs");
        let Ok(log_path) = append_private_startup_log_in_dir(&log_dir, "first startup error")
        else {
            panic!("startup log write failed");
        };
        let Ok(dir_meta) = fs::symlink_metadata(&log_dir) else {
            panic!("dir metadata failed");
        };
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let Ok(file_meta) = fs::symlink_metadata(&log_path) else {
            panic!("file metadata failed");
        };
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        let Ok(content) = fs::read_to_string(&log_path) else {
            panic!("read log failed");
        };
        assert!(content.contains("first startup error"));

        // Per-entry cap (16 KiB) and file cap (256 KiB).
        let huge = "x".repeat(32 * 1024);
        for _ in 0..20 {
            assert!(append_private_startup_log_in_dir(&log_dir, &huge).is_ok());
        }
        let Ok(bounded_meta) = fs::symlink_metadata(&log_path) else {
            panic!("bounded metadata failed");
        };
        assert!(bounded_meta.len() <= 256 * 1024);

        // Symlinked startup.log MUST be rejected via O_NOFOLLOW.
        let decoy = tmp.path().join("decoy.txt");
        assert!(fs::write(&decoy, "keep").is_ok());
        assert!(fs::remove_file(&log_path).is_ok());
        assert!(symlink(&decoy, &log_path).is_ok());
        assert!(append_private_startup_log_in_dir(&log_dir, "should fail").is_err());
        assert_eq!(fs::read_to_string(&decoy).ok().as_deref(), Some("keep"));

        // Pre-existing group/world-readable startup.log MUST be rejected.
        assert!(fs::remove_file(&log_path).is_ok());
        assert!(fs::write(&log_path, "old").is_ok());
        assert!(fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).is_ok());
        assert!(append_private_startup_log_in_dir(&log_dir, "should fail").is_err());
    }
}
