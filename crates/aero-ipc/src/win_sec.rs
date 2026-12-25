#![allow(unsafe_code)]

//! Audited Windows Named Pipe security primitives (`TDD.md §5.2`, `AGENTS.md §4–§5`).
//!
//! All `unsafe` FFI calls into `windows-sys` and handle-transfer APIs are strictly contained in
//! this module. Every `unsafe` block carries a `// SAFETY:` justification covering handle/pointer
//! validity, ownership, thread affinity, non-reentrancy, and error handling.

use std::ffi::c_void;
use std::io::{self, Read as _, Write as _};
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
#[cfg(feature = "server")]
use std::os::windows::io::IntoRawHandle;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF,
    ERROR_IO_PENDING, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY, FALSE, GENERIC_READ, GENERIC_WRITE,
    HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SECURITY_ATTRIBUTES,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_TYPE_DISK,
    GetFileInformationByHandle, GetFileType, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    MoveFileExW, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, GetNamedPipeClientSessionId, GetNamedPipeServerProcessId,
    GetNamedPipeServerSessionId, ImpersonateNamedPipeClient, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, INFINITE, OpenProcess,
    OpenProcessToken, OpenThreadToken, PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
};

use crate::validate_windows_pipe_path;

/// Minimum required integrity level RID (`SECURITY_MANDATORY_MEDIUM_RID`, `0x2000`).
const MIN_INTEGRITY_RID: u32 = 0x2000;

/// Timeout used when retrying a busy pipe in [`open_secure_pipe_client`].
const BUSY_PIPE_WAIT_MS: u32 = 5_000;

/// RAII wrapper for memory allocated by Win32 (`LocalAlloc`) freed with `LocalFree`.
struct LocalAllocGuard(*mut c_void);

impl LocalAllocGuard {
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by a Win32 API documented to allocate via `LocalAlloc`
            // (`ConvertSidToStringSidW`, `ConvertStringSecurityDescriptorToSecurityDescriptorW`,
            // or `GetSecurityInfo`). It is freed at most once here during `Drop`.
            unsafe {
                let _ = LocalFree(self.0.cast::<c_void>() as HLOCAL);
            }
            self.0 = ptr::null_mut();
        }
    }
}

/// RAII wrapper for a non-null, non-`INVALID_HANDLE_VALUE` Win32 `HANDLE`.
struct WinHandle(HANDLE);

impl WinHandle {
    fn new(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for WinHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid, exclusively owned Win32 kernel handle (checked non-null
        // and not `INVALID_HANDLE_VALUE` in `WinHandle::new`). It is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Non-`async`, `!Send` RAII guard around `ImpersonateNamedPipeClient`.
///
/// Calls `RevertToSelf()` on `Drop`; if `RevertToSelf()` fails, immediately aborts the process
/// so the thread can never continue executing under an untrusted client security context.
#[derive(Debug)]
pub struct RevertGuard {
    _not_send: PhantomData<*const ()>,
}

impl RevertGuard {
    /// Impersonates the client connected to `pipe_handle` on the current OS thread.
    ///
    /// Caller must have already read at least one byte from `pipe_handle` (Win32 requirement for
    /// `ImpersonateNamedPipeClient`) and must not `.await` while this guard is alive.
    fn impersonate(pipe_handle: HANDLE) -> io::Result<Self> {
        // SAFETY: `pipe_handle` is a valid connected named-pipe server handle supplied by the
        // caller. On success, the impersonation token is bound to the current OS thread and is
        // guaranteed to be reverted when `Self` drops (it is `!Send`, so it stays on this thread).
        let ok = unsafe { ImpersonateNamedPipeClient(pipe_handle) };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            _not_send: PhantomData,
        })
    }
}

impl Drop for RevertGuard {
    fn drop(&mut self) {
        // SAFETY: `RevertGuard` is `!Send` and created only after `ImpersonateNamedPipeClient`
        // succeeded on this thread. Failing to revert leaves the thread impersonating a client,
        // so abort immediately (fail closed).
        let ok = unsafe { RevertToSelf() };
        if ok == FALSE {
            std::process::abort();
        }
    }
}

/// Encodes a `&str` as a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
fn to_wide_null(s: &str) -> Vec<u16> {
    path_to_wide_null(Path::new(s))
}

/// Encodes a `&Path` as a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
fn path_to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Converts a raw Win32 `PSID` into its canonical SDDL string (e.g. `"S-1-5-21-..."`).
fn sid_to_string(sid: PSID) -> io::Result<String> {
    if sid.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SID pointer is null",
        ));
    }
    // SAFETY: `sid` is checked non-null; `IsValidSid` validates the SID structure before reading.
    if unsafe { IsValidSid(sid) } == FALSE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Win32 SID structure is invalid",
        ));
    }
    let mut wide_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` is a valid SID pointer and `&mut wide_ptr` is a valid stack output pointer.
    // On success, `ConvertSidToStringSidW` allocates a NUL-terminated UTF-16 string via
    // `LocalAlloc`, which we immediately wrap in `LocalAllocGuard`.
    let ok = unsafe { ConvertSidToStringSidW(sid, &raw mut wide_ptr) };
    if ok == FALSE || wide_ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _guard = LocalAllocGuard(wide_ptr.cast::<c_void>());
    let mut len = 0usize;
    // SAFETY: `wide_ptr` points to a NUL-terminated UTF-16 string owned by `_guard` for the
    // duration of this function; scanning until the first 0 element stays within the allocation.
    while unsafe { *wide_ptr.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `wide_ptr` is valid for `len` `u16` elements and remains live via `_guard`.
    let slice = unsafe { std::slice::from_raw_parts(wide_ptr, len) };
    String::from_utf16(slice)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
}

/// Calls `GetTokenInformation` using the standard two-call size-query pattern.
fn query_token_info(token: HANDLE, info_class: i32) -> io::Result<Vec<u64>> {
    let mut needed: u32 = 0;
    // SAFETY: First call passes a null buffer and 0 length to retrieve the required byte count in
    // `needed`; `token` is a valid `TOKEN_QUERY` handle held by the caller.
    unsafe {
        let _ = GetTokenInformation(token, info_class, ptr::null_mut(), 0, &raw mut needed);
    }
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    // Allocate as `Vec<u64>` to guarantee 8-byte alignment for Win32 token structs.
    let qwords = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0u64; qwords];
    let buf_bytes = u32::try_from(buf.len() * std::mem::size_of::<u64>())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "token info buffer overflow"))?;
    // SAFETY: `buf` is an 8-byte-aligned owned buffer of at least `needed` bytes (`buf_bytes`
    // bytes total). `token` is a valid `TOKEN_QUERY` handle.
    let ok = unsafe {
        GetTokenInformation(
            token,
            info_class,
            buf.as_mut_ptr().cast::<c_void>(),
            buf_bytes,
            &raw mut needed,
        )
    };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

/// Returns the user SID string from a `TOKEN_QUERY` token handle.
fn token_user_sid_string(token: HANDLE) -> io::Result<String> {
    let buf = query_token_info(token, TokenUser)?;
    if buf.len() * std::mem::size_of::<u64>() < std::mem::size_of::<TOKEN_USER>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TokenUser buffer too small",
        ));
    }
    // SAFETY: `query_token_info(TokenUser)` succeeded and `buf` is 8-byte aligned and at least
    // `size_of::<TOKEN_USER>()` bytes. `User.Sid` points into `buf`, which stays alive here.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    sid_to_string(user.User.Sid)
}

/// Returns the integrity level RID (e.g. `0x2000` for Medium) from a `TOKEN_QUERY` token handle.
fn token_integrity_rid(token: HANDLE) -> io::Result<u32> {
    let buf = query_token_info(token, TokenIntegrityLevel)?;
    if buf.len() * std::mem::size_of::<u64>() < std::mem::size_of::<TOKEN_MANDATORY_LABEL>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TokenIntegrityLevel buffer too small",
        ));
    }
    // SAFETY: `query_token_info(TokenIntegrityLevel)` succeeded and `buf` is 8-byte aligned and
    // at least `size_of::<TOKEN_MANDATORY_LABEL>()` bytes. `Label.Sid` points into `buf`.
    let label = unsafe { &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
    let sid = label.Label.Sid;
    if sid.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TokenIntegrityLevel SID is null",
        ));
    }
    // SAFETY: `sid` is non-null and points into `buf`. Validate before indexing sub-authorities.
    if unsafe { IsValidSid(sid) } == FALSE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TokenIntegrityLevel SID is invalid",
        ));
    }
    // SAFETY: `sid` was validated by `IsValidSid`. `GetSidSubAuthorityCount` returns a non-null
    // pointer into the valid SID header.
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "GetSidSubAuthorityCount returned null",
        ));
    }
    // SAFETY: `count_ptr` is non-null and points to a valid `u8` inside `sid`.
    let count = unsafe { *count_ptr };
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TokenIntegrityLevel SID has zero sub-authorities",
        ));
    }
    // SAFETY: `count > 0`, so `count - 1` is strictly in bounds of the SID's sub-authority array.
    let rid_ptr = unsafe { GetSidSubAuthority(sid, u32::from(count - 1)) };
    if rid_ptr.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "GetSidSubAuthority returned null",
        ));
    }
    // SAFETY: `rid_ptr` is non-null and points to a valid `u32` sub-authority inside `sid`.
    Ok(unsafe { *rid_ptr })
}

/// Opens a `TOKEN_QUERY` token for a process handle.
fn open_process_token_query(process: HANDLE) -> io::Result<WinHandle> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `process` is a valid process handle (either `GetCurrentProcess()` pseudo-handle or
    // an open `PROCESS_QUERY_LIMITED_INFORMATION` handle); `token` is a valid output pointer.
    let ok = unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    WinHandle::new(token)
}

/// Returns the current process user's SID string (e.g. `"S-1-5-21-..."`).
pub fn current_process_sid_string() -> io::Result<String> {
    // SAFETY: `GetCurrentProcess()` returns the thread-safe pseudo-handle for this process.
    let proc_handle = unsafe { GetCurrentProcess() };
    let token = open_process_token_query(proc_handle)?;
    token_user_sid_string(token.raw())
}

/// Returns the Windows Terminal Services session ID for the current process.
pub fn current_session_id() -> io::Result<u32> {
    let mut session_id: u32 = 0;
    // SAFETY: `GetCurrentProcessId()` cannot fail; `&mut session_id` is a valid output pointer.
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &raw mut session_id) };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(session_id)
}

/// Builds the hardened SDDL string restricting pipe access to the current user at Medium integrity:
/// `D:(A;;GA;;;<SID>)S:(ML;;NW;;;ME)`.
pub fn pipe_sddl_for_current_user() -> io::Result<String> {
    let sid = current_process_sid_string()?;
    Ok(format!("D:(A;;GA;;;{sid})S:(ML;;NW;;;ME)"))
}

/// Builds a protected-DACL SDDL string for private on-disk files (such as `session.token`):
/// `D:P(A;;GA;;;<SID>)S:(ML;;NW;;;ME)` so NTFS never inherits parent-directory ACEs.
fn private_file_sddl_for_current_user() -> io::Result<String> {
    let sid = current_process_sid_string()?;
    Ok(format!("D:P(A;;GA;;;{sid})S:(ML;;NW;;;ME)"))
}

/// Resolves the default per-session Windows IPC session token path:
/// `%LOCALAPPDATA%\AeroGridDaemon\s<session_id>\session.token` (`TDD.md §10.2`).
pub fn default_windows_session_token_path() -> io::Result<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "LOCALAPPDATA environment variable is not set",
            )
        })?;
    let session_id = current_session_id()?;
    Ok(PathBuf::from(local_app_data)
        .join("AeroGridDaemon")
        .join(format!("s{session_id}"))
        .join("session.token"))
}

/// Maximum number of bytes read from an on-disk Windows session token file (1 KiB).
const MAX_SESSION_TOKEN_FILE_BYTES: u64 = 1024;

/// Monotonic counter used to generate unique sibling temp file names for atomic writes.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum number of `CREATE_NEW` collision retries when creating a sibling temp file.
const MAX_TEMP_CREATE_ATTEMPTS: usize = 64;

/// Atomically writes `data` to `path` with a private current-user Medium-integrity SDDL
/// (`D:(A;;GA;;;<SID>)S:(ML;;NW;;;ME)`) and non-inheritable handle (`bInheritHandle = FALSE`).
pub fn write_private_windows_file_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    struct TempFileGuard {
        path: PathBuf,
        armed: bool,
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let sddl = private_file_sddl_for_current_user()?;
    let wide_sddl = to_wide_null(&sddl);
    let mut sec_desc: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `wide_sddl` is a valid NUL-terminated UTF-16 SDDL string; on success `sec_desc` is allocated via `LocalAlloc` and wrapped in `LocalAllocGuard`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sec_desc,
            ptr::null_mut(),
        )
    };
    if ok == FALSE || sec_desc.is_null() {
        return Err(io::Error::last_os_error());
    }
    let sd_guard = LocalAllocGuard(sec_desc);

    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
            .map_err(|_| io::Error::other("SECURITY_ATTRIBUTES size overflow"))?,
        lpSecurityDescriptor: sd_guard.as_ptr(),
        bInheritHandle: FALSE,
    };

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session.token");
    let pid = std::process::id();

    let mut created: Option<(PathBuf, OwnedHandle)> = None;
    for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.tmp-{pid}-{seq}"));
        let wide_tmp = path_to_wide_null(&tmp_path);
        // SAFETY: `wide_tmp` is a valid NUL-terminated UTF-16 path and `sa` points to a live `SECURITY_ATTRIBUTES` with `sd_guard` alive for the call.
        let handle = unsafe {
            CreateFileW(
                wide_tmp.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                &raw const sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            // SAFETY: `handle` is a valid, newly created, exclusively owned Win32 file handle transferred immediately to `OwnedHandle`.
            let owned = unsafe { OwnedHandle::from_raw_handle(handle.cast::<c_void>()) };
            created = Some((tmp_path, owned));
            break;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_FILE_EXISTS.cast_signed()) {
            continue;
        }
        return Err(err);
    }

    let (tmp_path, owned) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file for atomic write",
        )
    })?;
    let mut guard = TempFileGuard {
        path: tmp_path.clone(),
        armed: true,
    };

    {
        let mut file = std::fs::File::from(owned);
        file.write_all(data)?;
    }

    let wide_tmp = path_to_wide_null(&tmp_path);
    let wide_dst = path_to_wide_null(path);
    // SAFETY: `wide_tmp` and `wide_dst` are valid NUL-terminated UTF-16 paths and the temp file handle has already been closed.
    let moved = unsafe {
        MoveFileExW(
            wide_tmp.as_ptr(),
            wide_dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == FALSE {
        return Err(io::Error::last_os_error());
    }
    guard.armed = false;
    Ok(())
}

/// Reads an on-disk Windows IPC session token (up to 1 KiB), trimming ASCII whitespace.
///
/// Opens with `FILE_FLAG_OPEN_REPARSE_POINT` (no symlink/junction following), verifies the handle
/// is a regular disk file (`FILE_TYPE_DISK`, not a reparse point), and verifies the file owner SID
/// matches the current process user SID before reading.
///
/// Returns `Ok(None)` when the file does not exist or is empty after trimming.
pub fn read_windows_session_token(path: &Path) -> io::Result<Option<String>> {
    let wide_path = path_to_wide_null(path);
    // SAFETY: `wide_path` is a valid NUL-terminated UTF-16 path; `FILE_FLAG_OPEN_REPARSE_POINT` prevents symlink/junction traversal.
    let raw = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(code)
                if code == ERROR_FILE_NOT_FOUND.cast_signed()
                    || code == ERROR_PATH_NOT_FOUND.cast_signed()
        ) {
            return Ok(None);
        }
        return Err(err);
    }
    // SAFETY: `raw` is a newly opened, valid, exclusively owned file handle transferred to `OwnedHandle`.
    let owned = unsafe { OwnedHandle::from_raw_handle(raw.cast::<c_void>()) };
    let handle = owned.as_raw_handle().cast::<c_void>();

    // SAFETY: `handle` is a live Win32 file handle; `GetFileType` is read-only.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session token path is not a regular disk file",
        ));
    }

    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a POD C struct; zero-initialization is valid before `GetFileInformationByHandle` populates it.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is a valid disk file handle and `info` is a valid stack out-param.
    if unsafe { GetFileInformationByHandle(handle, &raw mut info) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session token path must not be a symlink or reparse point",
        ));
    }

    let mut owner_sid: PSID = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `handle` is a valid `SE_FILE_OBJECT` handle; `sd` is allocated by `LocalAlloc` on success and freed via `LocalAllocGuard`.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner_sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut sd,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    let _sd_guard = LocalAllocGuard(sd);
    let owner_str = sid_to_string(owner_sid)?;
    let self_sid = current_process_sid_string()?;
    if owner_str != self_sid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("session token owner SID mismatch: expected {self_sid}, got {owner_str}"),
        ));
    }

    let file = std::fs::File::from(owned);
    let mut buf = Vec::new();
    file.take(MAX_SESSION_TOKEN_FILE_BYTES)
        .read_to_end(&mut buf)?;
    let text =
        String::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let trimmed = text.trim_ascii();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
}

/// Verifies the identity, session, and integrity level of a connected Named Pipe client.
///
/// MUST be called **only after** reading at least one byte (e.g., the 4-byte LE version header)
/// from `handle`, otherwise Win32 `ImpersonateNamedPipeClient` fails.
///
/// Uses a non-`async` `!Send` [`RevertGuard`], opens the impersonation token with
/// `OpenAsSelf = TRUE`, and fails closed on any error or mismatch.
pub fn verify_named_pipe_client(handle: RawHandle) -> io::Result<()> {
    let pipe_handle = handle.cast::<c_void>();
    if pipe_handle.is_null() || pipe_handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid named pipe handle",
        ));
    }

    let self_sid = current_process_sid_string()?;
    let self_session = current_session_id()?;

    let mut client_session: u32 = u32::MAX;
    // SAFETY: `pipe_handle` is a valid connected named-pipe server handle; `client_session` is
    // a valid stack output pointer.
    let ok = unsafe { GetNamedPipeClientSessionId(pipe_handle, &raw mut client_session) };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    if client_session != self_session {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IPC client session mismatch: expected {self_session}, got {client_session}"),
        ));
    }

    // Synchronous impersonation scope: no `.await` points inside this function.
    let _revert = RevertGuard::impersonate(pipe_handle)?;

    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: `_revert` holds an active impersonation token on the current OS thread. Passing
    // `OpenAsSelf = TRUE` evaluates access checks against the process token, preventing client
    // impersonation downgrade tricks. `raw_token` is a valid output pointer.
    let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, TRUE, &raw mut raw_token) };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    let token = WinHandle::new(raw_token)?;

    let client_sid = token_user_sid_string(token.raw())?;
    if client_sid != self_sid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IPC client SID mismatch: expected {self_sid}, got {client_sid}"),
        ));
    }

    let client_integrity_rid = token_integrity_rid(token.raw())?;
    if client_integrity_rid < MIN_INTEGRITY_RID {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "IPC client integrity level too low: 0x{client_integrity_rid:x} (min 0x{MIN_INTEGRITY_RID:x})"
            ),
        ));
    }

    Ok(())
}

/// Verifies the owner SID, live process identity, session, and integrity level of a Named Pipe
/// server handle **before** the client transmits any protocol bytes or session token.
pub fn verify_named_pipe_server(handle: RawHandle) -> io::Result<()> {
    let pipe_handle = handle.cast::<c_void>();
    if pipe_handle.is_null() || pipe_handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid named pipe handle",
        ));
    }

    let self_sid = current_process_sid_string()?;
    let self_session = current_session_id()?;

    // 1. Verify kernel object owner SID equals current user SID.
    let mut owner_sid: PSID = ptr::null_mut();
    let mut sec_desc: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `pipe_handle` is a valid open kernel handle. `GetSecurityInfo` returns a Win32
    // error code (0 = success) and allocates `sec_desc` via `LocalAlloc`; `owner_sid` points
    // into `sec_desc`, which we guard with `LocalAllocGuard`.
    let rc = unsafe {
        GetSecurityInfo(
            pipe_handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner_sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut sec_desc,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc.cast_signed()));
    }
    let _sd_guard = LocalAllocGuard(sec_desc);
    let pipe_owner_sid = sid_to_string(owner_sid)?;
    if pipe_owner_sid != self_sid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IPC pipe owner SID mismatch: expected {self_sid}, got {pipe_owner_sid}"),
        ));
    }

    // 2. Pin the server process via `OpenProcess` so the PID cannot be recycled mid-check.
    let mut server_pid: u32 = 0;
    // SAFETY: `pipe_handle` is a valid connected client pipe handle; `server_pid` is valid.
    let ok = unsafe { GetNamedPipeServerProcessId(pipe_handle, &raw mut server_pid) };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    if server_pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "named pipe server PID is 0",
        ));
    }
    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` and `bInheritHandle = FALSE`
    // opens a non-inheritable handle pinning the server process object.
    let proc_raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, server_pid) };
    let server_proc = WinHandle::new(proc_raw)?;

    // 3. Verify server session ID matches current session ID.
    let mut server_session: u32 = u32::MAX;
    // SAFETY: `pipe_handle` is a valid connected client pipe handle; `server_session` is valid.
    let ok = unsafe { GetNamedPipeServerSessionId(pipe_handle, &raw mut server_session) };
    if ok == FALSE {
        return Err(io::Error::last_os_error());
    }
    if server_session != self_session {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IPC server session mismatch: expected {self_session}, got {server_session}"),
        ));
    }

    // 4. Verify server process token user SID and integrity level >= Medium.
    let server_token = open_process_token_query(server_proc.raw())?;
    let server_user_sid = token_user_sid_string(server_token.raw())?;
    if server_user_sid != self_sid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IPC server SID mismatch: expected {self_sid}, got {server_user_sid}"),
        ));
    }
    let server_integrity_rid = token_integrity_rid(server_token.raw())?;
    if server_integrity_rid < MIN_INTEGRITY_RID {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "IPC server integrity level too low: 0x{server_integrity_rid:x} (min 0x{MIN_INTEGRITY_RID:x})"
            ),
        ));
    }

    Ok(())
}

/// Creates a hardened overlapped Named Pipe server instance bound to the current user's SDDL
/// (`D:(A;;GA;;;<SID>)S:(ML;;NW;;;ME)`), rejecting remote clients and preventing inheritance.
///
/// Instance #0 MUST pass `is_first = true` (`FILE_FLAG_FIRST_PIPE_INSTANCE`) to prevent pipe
/// squatting; subsequent instances #1..N pass `is_first = false`.
pub fn create_secure_pipe_instance(
    pipe_path: &str,
    is_first: bool,
    buf_size: u32,
) -> io::Result<OwnedHandle> {
    validate_windows_pipe_path(pipe_path)
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;

    let sddl = private_file_sddl_for_current_user()?;
    let wide_sddl = to_wide_null(&sddl);
    let mut sec_desc: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `wide_sddl` is a valid NUL-terminated UTF-16 SDDL string. On success, Win32
    // allocates `sec_desc` via `LocalAlloc`, immediately guarded by `LocalAllocGuard`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sec_desc,
            ptr::null_mut(),
        )
    };
    if ok == FALSE || sec_desc.is_null() {
        return Err(io::Error::last_os_error());
    }
    let sd_guard = LocalAllocGuard(sec_desc);

    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
            .map_err(|_| io::Error::other("SECURITY_ATTRIBUTES size overflow"))?,
        lpSecurityDescriptor: sd_guard.as_ptr(),
        bInheritHandle: FALSE,
    };

    let wide_path = to_wide_null(pipe_path);
    let open_mode = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if is_first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

    // SAFETY: `wide_path` is a validated NUL-terminated local pipe path (`\\.\pipe\<name>`),
    // `sa` points to a valid live `SECURITY_ATTRIBUTES` with `sd_guard` alive for the call, and
    // `bInheritHandle` is `FALSE`.
    let handle = unsafe {
        CreateNamedPipeW(
            wide_path.as_ptr(),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            buf_size,
            buf_size,
            0,
            &raw const sa,
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` is a valid, newly created, exclusively owned Named Pipe server handle.
    // Ownership transfers immediately to `OwnedHandle`.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.cast::<c_void>()) })
}

/// Wraps an owned overlapped Named Pipe server handle from [`create_secure_pipe_instance`]
/// into a Tokio [`NamedPipeServer`](tokio::net::windows::named_pipe::NamedPipeServer).
///
/// Must be called from within a Tokio runtime context.
#[cfg(feature = "server")]
pub fn tokio_pipe_server_from_owned(
    owned: OwnedHandle,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    let raw = owned.into_raw_handle();
    // SAFETY: `raw` is a newly created, exclusively owned, overlapped Named Pipe server handle
    // from `create_secure_pipe_instance`; ownership transfers directly to `NamedPipeServer`.
    unsafe { tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle(raw) }
}

/// Creates a hardened Tokio [`NamedPipeServer`](tokio::net::windows::named_pipe::NamedPipeServer)
/// wrapping [`create_secure_pipe_instance`].
///
/// Must be called from within a Tokio runtime context.
#[cfg(feature = "server")]
pub fn create_tokio_pipe_server(
    pipe_path: &str,
    is_first: bool,
    buf_size: u32,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    let owned = create_secure_pipe_instance(pipe_path, is_first, buf_size)?;
    tokio_pipe_server_from_owned(owned)
}

/// Synchronous Windows Named Pipe client stream backed by an overlapped `OwnedHandle`
/// with per-operation read and write timeouts (`TDD.md §5.2`).
#[derive(Debug)]
pub struct TimedPipeStream {
    handle: OwnedHandle,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl TimedPipeStream {
    fn new(handle: OwnedHandle) -> Self {
        Self {
            handle,
            read_timeout: None,
            write_timeout: None,
        }
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    fn raw_handle(&self) -> HANDLE {
        self.handle.as_raw_handle().cast::<c_void>()
    }
}

impl AsRawHandle for TimedPipeStream {
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.as_raw_handle()
    }
}

fn timeout_to_win32_ms(timeout: Option<Duration>) -> u32 {
    match timeout {
        None => INFINITE,
        Some(dur) if dur.is_zero() => 0,
        Some(dur) => {
            let ms = dur.as_millis();
            if ms == 0 {
                1
            } else {
                u32::try_from(ms).unwrap_or(INFINITE - 1).min(INFINITE - 1)
            }
        }
    }
}

fn is_pipe_eof_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == ERROR_BROKEN_PIPE.cast_signed()
                || code == ERROR_HANDLE_EOF.cast_signed()
    )
}

fn wait_overlapped(
    handle: HANDLE,
    event: &WinHandle,
    overlapped: &mut OVERLAPPED,
    timeout: Option<Duration>,
    op_name: &'static str,
) -> io::Result<usize> {
    let wait_ms = timeout_to_win32_ms(timeout);
    // SAFETY: `event.raw()` is a valid manual-reset Win32 event handle owned by `event` for this call.
    let wait_res = unsafe { WaitForSingleObject(event.raw(), wait_ms) };
    let mut transferred: u32 = 0;

    if wait_res == WAIT_OBJECT_0 {
        // SAFETY: `handle` is a valid overlapped pipe handle and `overlapped` is live on the caller's stack.
        let ok = unsafe { GetOverlappedResult(handle, overlapped, &raw mut transferred, TRUE) };
        if ok == FALSE {
            return Err(io::Error::last_os_error());
        }
        return Ok(transferred as usize);
    }

    let wait_err = if wait_res == WAIT_TIMEOUT {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("named pipe {op_name} timed out"),
        )
    } else {
        io::Error::last_os_error()
    };

    // Cancel the pending overlapped IRP and wait until the kernel finishes referencing `overlapped`
    // and the caller's buffer before returning so stack memory is never written after drop.
    // SAFETY: `handle` is a valid overlapped pipe handle and `overlapped` points to the pending I/O request.
    let _ = unsafe { CancelIoEx(handle, overlapped) };
    // SAFETY: `handle` is valid and `overlapped` remains live until `GetOverlappedResult` returns.
    let completed = unsafe { GetOverlappedResult(handle, overlapped, &raw mut transferred, TRUE) };
    if completed != FALSE {
        // The IRP raced and finished right before `CancelIoEx`; return the completed byte count
        // so already-read pipe bytes are never silently discarded.
        return Ok(transferred as usize);
    }

    Err(wait_err)
}

impl io::Read for TimedPipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_read = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: Null security attributes, manual-reset (`TRUE`), initially non-signaled (`FALSE`), unnamed.
        let event_raw = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        let event = WinHandle::new(event_raw)?;
        // SAFETY: `OVERLAPPED` is a plain C POD struct where all-zero is a valid initial state.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.raw();

        let mut bytes_read: u32 = 0;
        let handle = self.raw_handle();
        // SAFETY: `handle` is an exclusively owned overlapped pipe handle, `buf` is valid for `to_read` bytes, and `overlapped` stays live until I/O completes or is cancelled.
        let ok = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr(),
                to_read,
                &raw mut bytes_read,
                &raw mut overlapped,
            )
        };
        if ok != FALSE {
            return Ok(bytes_read as usize);
        }
        let err = io::Error::last_os_error();
        if is_pipe_eof_error(&err) {
            return Ok(0);
        }
        if err.raw_os_error() != Some(ERROR_IO_PENDING.cast_signed()) {
            return Err(err);
        }
        match wait_overlapped(handle, &event, &mut overlapped, self.read_timeout, "read") {
            Ok(n) => Ok(n),
            Err(e) if is_pipe_eof_error(&e) => Ok(0),
            Err(e) => Err(e),
        }
    }
}

impl io::Write for TimedPipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_write = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: Null security attributes, manual-reset (`TRUE`), initially non-signaled (`FALSE`), unnamed.
        let event_raw = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        let event = WinHandle::new(event_raw)?;
        // SAFETY: `OVERLAPPED` is a plain C POD struct where all-zero is a valid initial state.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.raw();

        let mut bytes_written: u32 = 0;
        let handle = self.raw_handle();
        // SAFETY: `handle` is an exclusively owned overlapped pipe handle, `buf` is valid for `to_write` bytes, and `overlapped` stays live until I/O completes or is cancelled.
        let ok = unsafe {
            WriteFile(
                handle,
                buf.as_ptr(),
                to_write,
                &raw mut bytes_written,
                &raw mut overlapped,
            )
        };
        if ok != FALSE {
            return Ok(bytes_written as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_IO_PENDING.cast_signed()) {
            return Err(err);
        }
        wait_overlapped(handle, &event, &mut overlapped, self.write_timeout, "write")
    }

    fn flush(&mut self) -> io::Result<()> {
        // Do not call `FlushFileBuffers` here: on Named Pipes it blocks indefinitely until the
        // peer drains the buffer, bypassing `write_timeout`.
        Ok(())
    }
}

/// Opens a local Named Pipe client handle with `FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT |
/// SECURITY_IDENTIFICATION` and `bInheritHandle = FALSE` so a malicious server can never escalate
/// via impersonation and all I/O can enforce strict timeouts.
pub fn open_secure_pipe_client(pipe_path: &str) -> io::Result<TimedPipeStream> {
    validate_windows_pipe_path(pipe_path)
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;

    let wide_path = to_wide_null(pipe_path);
    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
            .map_err(|_| io::Error::other("SECURITY_ATTRIBUTES size overflow"))?,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: FALSE,
    };
    let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;

    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(u64::from(BUSY_PIPE_WAIT_MS));
    loop {
        // SAFETY: `wide_path` is a validated NUL-terminated local pipe path (`\\.\pipe\<name>`), `sa` is valid with `bInheritHandle = FALSE`, and `flags` enforces overlapped I/O and identification-only SQOS.
        let handle = unsafe {
            CreateFileW(
                wide_path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                &raw const sa,
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            // SAFETY: `handle` is a valid, newly opened, exclusively owned overlapped Named Pipe client handle.
            let owned = unsafe { OwnedHandle::from_raw_handle(handle.cast::<c_void>()) };
            return Ok(TimedPipeStream::new(owned));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed()) {
            let now = std::time::Instant::now();
            if now < deadline {
                let remaining_ms = u32::try_from((deadline - now).as_millis())
                    .unwrap_or(BUSY_PIPE_WAIT_MS)
                    .max(1);
                // SAFETY: `wide_path` is a valid NUL-terminated local pipe path.
                let _ = unsafe { WaitNamedPipeW(wide_path.as_ptr(), remaining_ms) };
                continue;
            }
        }
        return Err(err);
    }
}
