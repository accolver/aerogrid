//! Child process de-escalation via `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` (`TDD.md §9.4`).
//!
//! Uses Raymond Chen's documented Explorer-parent-process technique so user commands spawned
//! from a `uiAccess="true"` daemon inherit Explorer's Medium-IL token without ever calling
//! `CreateProcessWithTokenW` or `CreateProcessAsUserW` (which require `SeImpersonatePrivilege` /
//! `SeAssignPrimaryTokenPrivilege`).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
    PROCESS_CREATE_PROCESS, PROCESS_INFORMATION, STARTUPINFOEXW, STARTUPINFOW,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

/// `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` (`0x00020000`, `winbase.h`).
const PROC_THREAD_ATTRIBUTE_PARENT_PROCESS: usize = 0x0002_0000;

/// RAII wrapper ensuring Win32 `HANDLE` values are always closed once.
#[derive(Debug)]
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    const fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid owned Win32 kernel handle closed exactly once in `Drop`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

/// RAII wrapper around an initialized `PROC_THREAD_ATTRIBUTE_LIST` buffer.
struct ProcThreadAttributeList {
    /// 8-byte-aligned backing storage for the opaque Win32 attribute list.
    _storage: Vec<u64>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcThreadAttributeList {
    fn new_with_single_attribute() -> io::Result<Self> {
        let mut size: usize = 0;
        // SAFETY: First-pass size query with null list pointer as documented by `InitializeProcThreadAttributeList`.
        let _ = unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &raw mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }

        let words = size.div_ceil(std::mem::size_of::<u64>());
        let mut storage = vec![0u64; words];
        let list_ptr = storage.as_mut_ptr().cast::<c_void>();

        // SAFETY: `storage` is 8-byte aligned and at least `size` bytes; `DeleteProcThreadAttributeList` is guaranteed in `Drop`.
        let ok = unsafe { InitializeProcThreadAttributeList(list_ptr, 1, 0, &raw mut size) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            _storage: storage,
            ptr: list_ptr,
        })
    }

    const fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.ptr
    }
}

impl Drop for ProcThreadAttributeList {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList` and its backing `_storage` is still alive during `Drop`.
            unsafe {
                DeleteProcThreadAttributeList(self.ptr);
            }
            self.ptr = ptr::null_mut();
        }
    }
}

/// Appends one argument to a UTF-16 Windows command line using standard `CommandLineToArgvW`
/// quoting and backslash-escaping rules.
fn push_quoted_windows_arg(out: &mut Vec<u16>, arg: &OsStr) {
    let units: Vec<u16> = arg.encode_wide().collect();
    let needs_quotes = units.is_empty()
        || units
            .iter()
            .any(|&u| u == u16::from(b' ') || u == u16::from(b'\t') || u == u16::from(b'"'));

    if !needs_quotes {
        out.extend_from_slice(&units);
        return;
    }

    out.push(u16::from(b'"'));
    let mut backslashes = 0usize;
    for &u in &units {
        if u == u16::from(b'\\') {
            backslashes += 1;
        } else if u == u16::from(b'"') {
            for _ in 0..=(backslashes * 2) {
                out.push(u16::from(b'\\'));
            }
            out.push(u16::from(b'"'));
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(u16::from(b'\\'));
            }
            backslashes = 0;
            out.push(u);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push(u16::from(b'\\'));
    }
    out.push(u16::from(b'"'));
}

/// Validates that `value` contains no interior NUL (`0u16`) code units.
fn validate_no_interior_nul(value: &OsStr, label: &str) -> io::Result<()> {
    if value.encode_wide().any(|u| u == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} must not contain interior NUL bytes"),
        ));
    }
    Ok(())
}

/// Formats `program` and `args` into a NUL-terminated UTF-16 Windows command line buffer.
fn build_windows_command_line(program: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    validate_no_interior_nul(program, "program")?;
    for arg in args {
        validate_no_interior_nul(arg.as_os_str(), "argument")?;
    }
    let mut cmdline = Vec::new();
    push_quoted_windows_arg(&mut cmdline, program);
    for arg in args {
        cmdline.push(u16::from(b' '));
        push_quoted_windows_arg(&mut cmdline, arg.as_os_str());
    }
    cmdline.push(0);
    Ok(cmdline)
}

/// Builds a case-insensitively sorted, double-NUL-terminated UTF-16 `lpEnvironment` block.
///
/// When `clear_env` is `true`, the block contains ONLY `overrides` (never merging the daemon's
/// own environment). When `clear_env` is `false`, `overrides` are overlaid onto `std::env::vars_os()`.
fn build_windows_environment_block(
    overrides: &[(OsString, OsString)],
    clear_env: bool,
) -> Vec<u16> {
    let mut merged: BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)> = BTreeMap::new();

    if !clear_env {
        for (k, v) in std::env::vars_os() {
            let key_wide: Vec<u16> = k.encode_wide().filter(|&u| u != 0).collect();
            if key_wide.is_empty() {
                continue;
            }
            let sort_key = utf16_ascii_upper(&key_wide);
            let val_wide: Vec<u16> = v.encode_wide().filter(|&u| u != 0).collect();
            merged.insert(sort_key, (key_wide, val_wide));
        }
    }

    for (k, v) in overrides {
        let key_wide: Vec<u16> = k.encode_wide().filter(|&u| u != 0).collect();
        if key_wide.is_empty() {
            continue;
        }
        let sort_key = utf16_ascii_upper(&key_wide);
        let val_wide: Vec<u16> = v.encode_wide().filter(|&u| u != 0).collect();
        merged.insert(sort_key, (key_wide, val_wide));
    }

    let mut block = Vec::new();
    for (_sort_key, (key_wide, val_wide)) in merged {
        block.extend_from_slice(&key_wide);
        block.push(u16::from(b'='));
        block.extend_from_slice(&val_wide);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn utf16_ascii_upper(units: &[u16]) -> Vec<u16> {
    units
        .iter()
        .map(|&u| {
            if (u16::from(b'a')..=u16::from(b'z')).contains(&u) {
                u - 32
            } else {
                u
            }
        })
        .collect()
}

fn open_explorer_parent_handle() -> io::Result<OwnedHandle> {
    // SAFETY: Read-only Win32 shell lookup returning Explorer's desktop shell window (or null).
    let shell_hwnd = unsafe { GetShellWindow() };
    if shell_hwnd.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "GetShellWindow returned null (Explorer shell unavailable)",
        ));
    }

    let mut explorer_pid: u32 = 0;
    // SAFETY: Thread-safe kernel metadata lookup borrowing `shell_hwnd`; `explorer_pid` is a valid stack `u32`.
    let _tid = unsafe { GetWindowThreadProcessId(shell_hwnd, &raw mut explorer_pid) };
    if explorer_pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "GetWindowThreadProcessId returned PID 0 for shell window",
        ));
    }

    // SAFETY: Opens Explorer with minimal `PROCESS_CREATE_PROCESS` right and `bInheritHandle = FALSE`; wrapped in `OwnedHandle` on success.
    let explorer_raw = unsafe { OpenProcess(PROCESS_CREATE_PROCESS, 0, explorer_pid) };
    if explorer_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedHandle(explorer_raw))
}

/// Spawns a de-escalated child process parented to `explorer.exe` via
/// `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS`, returning the child PID.
///
/// When `clear_env` is `true`, the child receives ONLY `env` (never inheriting the daemon's
/// environment block).
pub fn spawn_deescalated_child(
    program: &OsStr,
    args: &[OsString],
    env: &[(OsString, OsString)],
    clear_env: bool,
    current_dir: Option<&Path>,
) -> io::Result<u32> {
    Ok(spawn_deescalated_tracked(program, args, env, clear_env, current_dir)?.id())
}

/// Keeps the original process handle so waiting never races PID reuse.
#[derive(Debug)]
pub struct TrackedChild {
    process: OwnedHandle,
    pid: u32,
}

impl TrackedChild {
    pub const fn id(&self) -> u32 {
        self.pid
    }

    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.wait_for(0)
    }

    pub fn wait(&self) -> io::Result<ExitStatus> {
        self.wait_for(INFINITE)?
            .ok_or_else(|| io::Error::other("unexpected process wait timeout"))
    }

    fn wait_for(&self, timeout: u32) -> io::Result<Option<ExitStatus>> {
        let handle = self.process.as_raw();
        // SAFETY: The borrowed process handle from CreateProcessW remains live throughout the wait.
        match unsafe { WaitForSingleObject(handle, timeout) } {
            WAIT_TIMEOUT => return Ok(None),
            WAIT_OBJECT_0 => {}
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0;
        // SAFETY: The process is signaled and the output points to a writable DWORD.
        if unsafe { GetExitCodeProcess(handle, &raw mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(ExitStatus::from_raw(code)))
    }
}

/// Like `spawn_deescalated_child`, retaining the process handle for exit monitoring.
pub fn spawn_deescalated_tracked(
    program: &OsStr,
    args: &[OsString],
    env: &[(OsString, OsString)],
    clear_env: bool,
    current_dir: Option<&Path>,
) -> io::Result<TrackedChild> {
    let mut cmdline = build_windows_command_line(program, args)?;
    let dir_wide: Option<Vec<u16>> = match current_dir {
        Some(p) => {
            validate_no_interior_nul(p.as_os_str(), "current_dir")?;
            let mut w: Vec<u16> = p.as_os_str().encode_wide().collect();
            w.push(0);
            Some(w)
        }
        None => None,
    };

    let explorer_handle = open_explorer_parent_handle()?;

    let mut attr_list = ProcThreadAttributeList::new_with_single_attribute()?;
    // Keep the HANDLE value at a stable stack address for the entire `CreateProcessW` call.
    let mut parent_handle: HANDLE = explorer_handle.as_raw();

    // SAFETY: `attr_list` is initialized for 1 attribute; `parent_handle` remains alive and unmoved until after `CreateProcessW` returns.
    let update_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_list.as_mut_ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_PARENT_PROCESS,
            (&raw mut parent_handle).cast::<c_void>(),
            std::mem::size_of::<HANDLE>(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if update_ok == 0 {
        return Err(io::Error::last_os_error());
    }

    let env_block = if !clear_env && env.is_empty() {
        None
    } else {
        Some(build_windows_environment_block(env, clear_env))
    };
    let env_ptr = env_block
        .as_ref()
        .map_or(ptr::null(), |buf| buf.as_ptr().cast::<c_void>());

    let dir_ptr = dir_wide.as_ref().map_or(ptr::null(), Vec::as_ptr);

    let mut startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).unwrap_or(0),
            lpReserved: ptr::null_mut(),
            lpDesktop: ptr::null_mut(),
            lpTitle: ptr::null_mut(),
            dwX: 0,
            dwY: 0,
            dwXSize: 0,
            dwYSize: 0,
            dwXCountChars: 0,
            dwYCountChars: 0,
            dwFillAttribute: 0,
            dwFlags: 0,
            wShowWindow: 0,
            cbReserved2: 0,
            lpReserved2: ptr::null_mut(),
            hStdInput: ptr::null_mut(),
            hStdOutput: ptr::null_mut(),
            hStdError: ptr::null_mut(),
        },
        lpAttributeList: attr_list.as_mut_ptr(),
    };

    let mut proc_info = PROCESS_INFORMATION {
        hProcess: ptr::null_mut(),
        hThread: ptr::null_mut(),
        dwProcessId: 0,
        dwThreadId: 0,
    };

    let creation_flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT
        | CREATE_NO_WINDOW
        | CREATE_NEW_PROCESS_GROUP;

    // SAFETY: All pointers (`cmdline`, `env_ptr`, `dir_ptr`, `startup`, `proc_info`) and `parent_handle` inside `attr_list` remain valid for the duration of `CreateProcessW`; `bInheritHandles = 0` (`FALSE`); returned handles are wrapped in OwnedHandle below.
    let created = unsafe {
        CreateProcessW(
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0, // FALSE: never inherit daemon handles into de-escalated child processes.
            creation_flags,
            env_ptr,
            dir_ptr,
            (&raw mut startup).cast::<STARTUPINFOW>(),
            &raw mut proc_info,
        )
    };

    if created == 0 {
        return Err(io::Error::last_os_error());
    }

    let _child_thread = OwnedHandle(proc_info.hThread);
    Ok(TrackedChild {
        process: OwnedHandle(proc_info.hProcess),
        pid: proc_info.dwProcessId,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_command_line_quoting_handles_spaces_quotes_and_backslashes() {
        let Ok(cmd) = build_windows_command_line(
            OsStr::new(r"C:\Program Files\App\app.exe"),
            &[
                OsString::from("plain"),
                OsString::from(r#"arg with "quotes""#),
                OsString::from(r"trailing\"),
                OsString::from(""),
            ],
        ) else {
            panic!("expected valid command line");
        };
        assert_eq!(cmd.last(), Some(&0));
        let rendered = String::from_utf16_lossy(&cmd[..cmd.len() - 1]);
        assert_eq!(
            rendered,
            r#""C:\Program Files\App\app.exe" plain "arg with \"quotes\"" trailing\ """#
        );
    }

    #[test]
    fn windows_command_line_rejects_interior_nul_bytes() {
        let Err(err) =
            build_windows_command_line(OsStr::new("cmd.exe"), &[OsString::from("bad\0arg")])
        else {
            panic!("interior NUL must be rejected");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn windows_environment_block_is_sorted_and_double_nul_terminated() {
        let block = build_windows_environment_block(
            &[
                (OsString::from("AEROGRID_Z_VAR"), OsString::from("last")),
                (OsString::from("AEROGRID_A_VAR"), OsString::from("first")),
            ],
            true,
        );
        assert!(block.len() >= 2);
        assert_eq!(block[block.len() - 1], 0);
        assert_eq!(block[block.len() - 2], 0);

        let entries: Vec<String> = block[..block.len() - 2]
            .split(|&u| u == 0)
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(entries, vec!["AEROGRID_A_VAR=first", "AEROGRID_Z_VAR=last"]);
    }

    #[test]
    fn tracked_child_preserves_pid_and_exit_status() -> io::Result<()> {
        let child = spawn_deescalated_tracked(
            OsStr::new("cmd.exe"),
            &["/d".into(), "/c".into(), "exit".into(), "37".into()],
            &[],
            false,
            None,
        )?;
        assert_ne!(child.id(), 0);
        let status = child.wait()?;
        assert_eq!(status.code(), Some(37));
        assert_eq!(child.try_wait()?, Some(status));
        Ok(())
    }

    #[test]
    fn spawn_deescalated_child_runs_cmd_exit_zero() {
        let pid = spawn_deescalated_child(
            OsStr::new("cmd.exe"),
            &[
                OsString::from("/c"),
                OsString::from("exit"),
                OsString::from("0"),
            ],
            &[(OsString::from("AEROGRID_TEST_DEESC"), OsString::from("1"))],
            false,
            None,
        );
        match pid {
            Ok(p) => assert!(p > 0, "expected positive child PID"),
            Err(err) => panic!("spawn_deescalated_child failed: {err}"),
        }
    }
}
