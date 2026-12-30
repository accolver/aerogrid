//! Windows Run-key login-item helper (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
//!
//! Pure formatting logic compiles and runs unit tests on every OS with zero `unsafe`.
//! Win32 Registry FFI (`advapi32.dll`) is gated behind `#[cfg(windows)]` with thin
//! `extern "system"` declarations so no extra external crate is required.

use std::path::Path;

/// Standard per-user Windows autostart Registry subkey under `HKEY_CURRENT_USER`.
pub const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Value name stored under [`RUN_SUBKEY`] for `AeroGrid`.
pub const RUN_VALUE_NAME: &str = "AeroGrid";

/// Formats an executable path into a safely quoted `REG_SZ` Run-key command string (`"<path>"`).
///
/// Rejects empty paths, whitespace-only paths, non-UTF-8 paths, embedded double quotes, control
/// characters (`\r`, `\n`), and interior NUL bytes.
pub fn format_run_value(exe_path: &Path) -> Result<String, String> {
    let raw = exe_path
        .to_str()
        .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("executable path must not be empty".to_owned());
    }
    if raw.contains('\0') {
        return Err("executable path must not contain interior NUL bytes".to_owned());
    }
    if raw.contains('"') {
        return Err("executable path must not contain double quotes".to_owned());
    }
    if raw.chars().any(char::is_control) {
        return Err("executable path must not contain control characters".to_owned());
    }
    Ok(format!("\"{raw}\""))
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr;

    use super::{RUN_SUBKEY, RUN_VALUE_NAME, format_run_value};
    use crate::win32_util::to_wide_null;

    #[allow(clippy::upper_case_acronyms)]
    type HKEY = *mut c_void;
    #[allow(clippy::upper_case_acronyms)]
    type LSTATUS = i32;

    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_OPTION_NON_VOLATILE: u32 = 0;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: LSTATUS = 0;
    const ERROR_FILE_NOT_FOUND: LSTATUS = 2;
    const ERROR_MORE_DATA: LSTATUS = 234;

    /// `HKEY_CURRENT_USER` sentinel (`((HKEY)(ULONG_PTR)((LONG)0x80000001))` from `winreg.h`).
    #[inline]
    fn hkey_current_user() -> HKEY {
        let sign_extended = 0x8000_0001_u32.cast_signed() as isize;
        ptr::without_provenance_mut(sign_extended.cast_unsigned())
    }

    #[link(name = "advapi32")]
    // SAFETY: Matches the exact Windows `advapi32.dll` Unicode Registry ABI signatures.
    unsafe extern "system" {
        fn RegCreateKeyExW(
            h_key: HKEY,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *mut u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut HKEY,
            lpdw_disposition: *mut u32,
        ) -> LSTATUS;
        fn RegOpenKeyExW(
            h_key: HKEY,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut HKEY,
        ) -> LSTATUS;
        fn RegSetValueExW(
            h_key: HKEY,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> LSTATUS;
        fn RegQueryValueExW(
            h_key: HKEY,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> LSTATUS;
        fn RegDeleteValueW(h_key: HKEY, lp_value_name: *const u16) -> LSTATUS;
        #[cfg(test)]
        fn RegDeleteKeyW(h_key: HKEY, lp_sub_key: *const u16) -> LSTATUS;
        fn RegCloseKey(h_key: HKEY) -> LSTATUS;
    }

    /// RAII wrapper ensuring an opened Registry key handle is closed exactly once.
    struct OwnedHkey(HKEY);

    impl OwnedHkey {
        const fn as_raw(&self) -> HKEY {
            self.0
        }
    }

    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a live `HKEY` returned by `RegCreateKeyExW`/`RegOpenKeyExW`, has no thread affinity, and is closed once in `Drop`.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    fn validate_registry_ident(value: &str, label: &str) -> Result<(), String> {
        if value.is_empty() {
            return Err(format!("registry {label} must not be empty"));
        }
        if value.contains('\0') {
            return Err(format!(
                "registry {label} must not contain interior NUL bytes"
            ));
        }
        Ok(())
    }

    /// Creates/updates (when `enabled == true`) or removes (when `enabled == false`) a `REG_SZ`
    /// entry under `HKEY_CURRENT_USER\<subkey>\<name>`.
    ///
    /// Parameterized by `subkey` and `name` so tests can exercise real Registry operations
    /// against an isolated key without touching the user's `Run` entry.
    pub fn set_run_entry(
        subkey: &str,
        name: &str,
        enabled: bool,
        exe_path: &Path,
    ) -> Result<(), String> {
        validate_registry_ident(subkey, "subkey")?;
        validate_registry_ident(name, "value name")?;

        let subkey_wide = to_wide_null(subkey);
        let name_wide = to_wide_null(name);

        if enabled {
            let formatted = format_run_value(exe_path)?;
            let value_wide = to_wide_null(&formatted);
            let byte_len = u32::try_from(std::mem::size_of_val(value_wide.as_slice()))
                .map_err(|_| "registry value exceeds u32 byte length".to_owned())?;

            let mut raw_key: HKEY = ptr::null_mut();
            // SAFETY: Thread-safe Registry call; `subkey_wide` is NUL-terminated UTF-16; `raw_key` is a valid out-param wrapped in `OwnedHkey` on `ERROR_SUCCESS`; non-zero returns the Win32 error code directly.
            let create_status = unsafe {
                RegCreateKeyExW(
                    hkey_current_user(),
                    subkey_wide.as_ptr(),
                    0,
                    ptr::null_mut(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &raw mut raw_key,
                    ptr::null_mut(),
                )
            };
            if create_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegCreateKeyExW({subkey}) failed with status {create_status}"
                ));
            }
            let key = OwnedHkey(raw_key);

            // SAFETY: `key` is a live `HKEY` opened with `KEY_SET_VALUE`; `name_wide` is NUL-terminated UTF-16; `value_wide` holds `byte_len` bytes including trailing UTF-16 NUL; non-zero returns the Win32 error code directly.
            let set_status = unsafe {
                RegSetValueExW(
                    key.as_raw(),
                    name_wide.as_ptr(),
                    0,
                    REG_SZ,
                    value_wide.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if set_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegSetValueExW({subkey}\\{name}) failed with status {set_status}"
                ));
            }
            Ok(())
        } else {
            let mut raw_key: HKEY = ptr::null_mut();
            // SAFETY: Thread-safe Registry call; `subkey_wide` is NUL-terminated UTF-16; `raw_key` is a valid out-param wrapped in `OwnedHkey` on `ERROR_SUCCESS`; non-zero returns the Win32 error code directly.
            let open_status = unsafe {
                RegOpenKeyExW(
                    hkey_current_user(),
                    subkey_wide.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &raw mut raw_key,
                )
            };
            if open_status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if open_status != ERROR_SUCCESS {
                return Err(format!(
                    "RegOpenKeyExW({subkey}) failed with status {open_status}"
                ));
            }
            let key = OwnedHkey(raw_key);

            // SAFETY: `key` is a live `HKEY` opened with `KEY_SET_VALUE`; `name_wide` is NUL-terminated UTF-16; `ERROR_FILE_NOT_FOUND` means the entry is already absent.
            let del_status = unsafe { RegDeleteValueW(key.as_raw(), name_wide.as_ptr()) };
            if del_status == ERROR_SUCCESS || del_status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!(
                    "RegDeleteValueW({subkey}\\{name}) failed with status {del_status}"
                ))
            }
        }
    }

    /// Reads a `REG_SZ` entry under `HKEY_CURRENT_USER\<subkey>\<name>`, returning `Ok(None)` if
    /// the key or value does not exist.
    pub fn get_run_entry(subkey: &str, name: &str) -> Result<Option<String>, String> {
        validate_registry_ident(subkey, "subkey")?;
        validate_registry_ident(name, "value name")?;

        let subkey_wide = to_wide_null(subkey);
        let name_wide = to_wide_null(name);

        let mut raw_key: HKEY = ptr::null_mut();
        // SAFETY: Thread-safe Registry call; `subkey_wide` is NUL-terminated UTF-16; `raw_key` is a valid out-param wrapped in `OwnedHkey` on `ERROR_SUCCESS`.
        let open_status = unsafe {
            RegOpenKeyExW(
                hkey_current_user(),
                subkey_wide.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &raw mut raw_key,
            )
        };
        if open_status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open_status != ERROR_SUCCESS {
            return Err(format!(
                "RegOpenKeyExW({subkey}) failed with status {open_status}"
            ));
        }
        let key = OwnedHkey(raw_key);

        let mut reg_type: u32 = 0;
        let mut cb_data: u32 = 0;
        // SAFETY: First-pass size/type query with null data buffer on live `key`; `name_wide` is NUL-terminated UTF-16; returns Win32 status directly.
        let query_status = unsafe {
            RegQueryValueExW(
                key.as_raw(),
                name_wide.as_ptr(),
                ptr::null_mut(),
                &raw mut reg_type,
                ptr::null_mut(),
                &raw mut cb_data,
            )
        };
        if query_status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if query_status != ERROR_SUCCESS {
            return Err(format!(
                "RegQueryValueExW({subkey}\\{name}) size query failed with status {query_status}"
            ));
        }
        if reg_type != REG_SZ {
            return Err(format!(
                "RegQueryValueExW({subkey}\\{name}) expected REG_SZ ({REG_SZ}), got {reg_type}"
            ));
        }

        let mut buf: Vec<u16> = vec![0u16; (cb_data as usize).div_ceil(2).max(1)];
        for _ in 0..4 {
            let mut buf_bytes = u32::try_from(std::mem::size_of_val(buf.as_slice()))
                .map_err(|_| "registry buffer exceeds u32 byte length".to_owned())?;
            // SAFETY: `key` is live, `name_wide` is NUL-terminated UTF-16, and `buf` provides `buf_bytes` writable bytes; returns Win32 status directly.
            let status = unsafe {
                RegQueryValueExW(
                    key.as_raw(),
                    name_wide.as_ptr(),
                    ptr::null_mut(),
                    &raw mut reg_type,
                    buf.as_mut_ptr().cast::<u8>(),
                    &raw mut buf_bytes,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if status == ERROR_MORE_DATA {
                buf.resize((buf_bytes as usize).div_ceil(2).max(buf.len() + 1), 0);
                continue;
            }
            if status != ERROR_SUCCESS {
                return Err(format!(
                    "RegQueryValueExW({subkey}\\{name}) failed with status {status}"
                ));
            }
            if reg_type != REG_SZ {
                return Err(format!(
                    "RegQueryValueExW({subkey}\\{name}) expected REG_SZ ({REG_SZ}), got {reg_type}"
                ));
            }
            let unit_len = (buf_bytes as usize / 2).min(buf.len());
            let slice = &buf[..unit_len];
            let trimmed_len = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
            return Ok(Some(String::from_utf16_lossy(&slice[..trimmed_len])));
        }

        Err(format!(
            "RegQueryValueExW({subkey}\\{name}) kept returning ERROR_MORE_DATA"
        ))
    }

    /// Enables or disables `AeroGrid`'s `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` entry
    /// pointing to the currently running executable.
    pub fn set_aerogrid_login_item(enabled: bool) -> Result<(), String> {
        let exe_path = if enabled {
            std::env::current_exe()
                .map_err(|err| format!("failed to resolve current executable path: {err}"))?
        } else {
            std::path::PathBuf::new()
        };
        set_run_entry(RUN_SUBKEY, RUN_VALUE_NAME, enabled, &exe_path)
    }

    #[cfg(test)]
    pub(super) fn delete_test_subkey_if_empty(subkey: &str) {
        let wide = to_wide_null(subkey);
        // SAFETY: Test-only cleanup deleting an isolated empty key under `HKCU`; fails harmlessly if non-empty or absent.
        unsafe {
            let _ = RegDeleteKeyW(hkey_current_user(), wide.as_ptr());
        }
    }
}

#[cfg(windows)]
pub use win32::{get_run_entry, set_aerogrid_login_item, set_run_entry};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_run_value_quotes_and_rejects_invalid_paths() {
        assert_eq!(
            format_run_value(Path::new(r"C:\Program Files\AeroGrid\aerospaced.exe")),
            Ok(r#""C:\Program Files\AeroGrid\aerospaced.exe""#.to_owned())
        );
        assert!(format_run_value(Path::new("")).is_err());
        assert!(format_run_value(Path::new("   ")).is_err());
        assert!(format_run_value(Path::new("bad\0path.exe")).is_err());
        assert!(format_run_value(Path::new("bad\"path.exe")).is_err());
        assert!(format_run_value(Path::new("bad\npath.exe")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn registry_run_entry_create_read_update_delete_in_isolated_key() {
        const TEST_SUBKEY: &str = r"Software\AeroGrid\TestRun";
        const PARENT_SUBKEY: &str = r"Software\AeroGrid";

        struct CleanupGuard {
            value_name: String,
        }
        impl Drop for CleanupGuard {
            fn drop(&mut self) {
                let _ = set_run_entry(TEST_SUBKEY, &self.value_name, false, Path::new(""));
                win32::delete_test_subkey_if_empty(TEST_SUBKEY);
                win32::delete_test_subkey_if_empty(PARENT_SUBKEY);
            }
        }

        let value_name = format!("AeroGridTest-{}", std::process::id());
        let _guard = CleanupGuard {
            value_name: value_name.clone(),
        };

        let first_exe = Path::new(r"C:\Program Files\AeroGrid\aerospaced.exe");
        let second_exe = Path::new(r"C:\Users\Test User\AeroGrid\aerospaced.exe");

        assert!(set_run_entry(TEST_SUBKEY, &value_name, true, first_exe).is_ok());
        assert_eq!(
            get_run_entry(TEST_SUBKEY, &value_name),
            Ok(Some(
                r#""C:\Program Files\AeroGrid\aerospaced.exe""#.to_owned()
            ))
        );

        assert!(set_run_entry(TEST_SUBKEY, &value_name, true, second_exe).is_ok());
        assert_eq!(
            get_run_entry(TEST_SUBKEY, &value_name),
            Ok(Some(
                r#""C:\Users\Test User\AeroGrid\aerospaced.exe""#.to_owned()
            ))
        );

        assert!(set_run_entry(TEST_SUBKEY, &value_name, false, Path::new("")).is_ok());
        assert_eq!(get_run_entry(TEST_SUBKEY, &value_name), Ok(None));

        // Deleting an already-absent value is an idempotent no-op.
        assert!(set_run_entry(TEST_SUBKEY, &value_name, false, Path::new("")).is_ok());
    }
}
