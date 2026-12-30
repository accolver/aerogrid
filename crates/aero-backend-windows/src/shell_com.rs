//! Public Windows shell COM and version helpers (`TDD.md §9.2, §9.4`).
//!
//! Strictly uses documented, public Windows APIs only:
//! - `ntdll!RtlGetVersion` for accurate OS build numbers (manifest-independent).
//! - `ole32!CoInitializeEx` / `CoUninitialize` / `CoCreateInstance` for STA COM lifetime.
//! - Public `IVirtualDesktopManager` (`CLSID_VirtualDesktopManager` / `IID_IVirtualDesktopManager`)
//!   read-only for virtual desktop coexistence (fail-open on errors).
//!
//! Never implements undocumented `IApplicationView::SetCloak` vtable dispatch.

use crate::shell::WindowsBuildVersion;

#[cfg(windows)]
pub use aero_classify::win32::Desktop;

/// Fallback desktop classification enum for non-Windows compilation/testing where
/// `aero-classify` is not listed as a dependency of `aero-backend-windows`.
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desktop {
    Current,
    Other,
    Unknown,
}

/// Maps the raw `(HRESULT, BOOL)` return pair from
/// `IVirtualDesktopManager::IsWindowOnCurrentVirtualDesktop` to [`Desktop`].
///
/// Follows `TDD.md §9.2` fail-open policy: only a succeeded `FALSE` yields
/// [`Desktop::Other`]; any failing `HRESULT` yields [`Desktop::Unknown`].
#[must_use]
pub const fn map_vdm_result(hr: i32, on_current: i32) -> Desktop {
    if hr >= 0 {
        if on_current != 0 {
            Desktop::Current
        } else {
            Desktop::Other
        }
    } else {
        Desktop::Unknown
    }
}

/// Queries the real Windows version triple via `ntdll!RtlGetVersion`.
///
/// Unlike `GetVersionExW`, `RtlGetVersion` ignores application compatibility manifests and
/// always returns the true OS build number (e.g., `10.0.26300` on Windows 11 26H2).
/// Returns `0.0.0` on non-Windows targets or if the call fails.
#[must_use]
pub fn query_windows_build_version() -> WindowsBuildVersion {
    #[cfg(windows)]
    {
        win::query_windows_build_version_impl()
    }
    #[cfg(not(windows))]
    {
        WindowsBuildVersion {
            major: 0,
            minor: 0,
            build: 0,
        }
    }
}

#[cfg(windows)]
pub use win::{
    CLSID_VIRTUAL_DESKTOP_MANAGER, ComApartmentGuard, IID_IVIRTUAL_DESKTOP_MANAGER,
    VirtualDesktopManager, clear_thread_local_vdm, query_window_desktop,
};

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::marker::PhantomData;
    use std::ptr::{self, NonNull};

    use aero_classify::win32::Desktop;
    use windows_sys::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor};
    use windows_sys::core::{BOOL, GUID};

    use super::map_vdm_result;
    use crate::shell::WindowsBuildVersion;

    /// `CLSID_VirtualDesktopManager` (`{AA509086-5CA9-4C25-8F95-589D3C07B48A}` from `shobjidl_core.h`).
    pub const CLSID_VIRTUAL_DESKTOP_MANAGER: GUID = GUID {
        data1: 0xAA50_9086,
        data2: 0x5CA9,
        data3: 0x4C25,
        data4: [0x8F, 0x95, 0x58, 0x9D, 0x3C, 0x07, 0xB4, 0x8A],
    };

    /// `IID_IVirtualDesktopManager` (`{A5CD92FF-29BE-454C-8D04-D82879FB3F1B}` from `shobjidl_core.h`).
    pub const IID_IVIRTUAL_DESKTOP_MANAGER: GUID = GUID {
        data1: 0xA5CD_92FF,
        data2: 0x29BE,
        data3: 0x454C,
        data4: [0x8D, 0x04, 0xD8, 0x28, 0x79, 0xFB, 0x3F, 0x1B],
    };

    /// `RPC_E_DISCONNECTED`: Explorer restarted or COM server disconnected.
    const RPC_E_DISCONNECTED: i32 = 0x8001_0108_u32.cast_signed();
    /// `HRESULT_FROM_WIN32(RPC_S_SERVER_UNAVAILABLE)`: RPC server unavailable.
    const RPC_S_SERVER_UNAVAILABLE_HR: i32 = 0x8007_06BA_u32.cast_signed();

    /// Matches Windows `RTL_OSVERSIONINFOW` (`wdm.h` / `winnt.h`).
    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    // SAFETY: Matches the exact Windows `ntdll.dll` `RtlGetVersion` ABI signature (`NTSTATUS RtlGetVersion(PRTL_OSVERSIONINFOW)`).
    unsafe extern "system" {
        fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
    }

    pub(super) fn query_windows_build_version_impl() -> WindowsBuildVersion {
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: u32::try_from(std::mem::size_of::<RtlOsVersionInfoW>())
                .unwrap_or(0),
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0u16; 128],
        };

        // SAFETY: (a) Thread-safe OS version query with no COM/UI affinity.
        // (b) `info` is a valid stack `RTL_OSVERSIONINFOW` with `dwOSVersionInfoSize` initialized.
        // (c) Pure kernel read; non-reentrant.
        // (d) Returns `NTSTATUS` (`0` = `STATUS_SUCCESS`); non-zero falls back to `0.0.0`.
        let status = unsafe { RtlGetVersion(&raw mut info) };
        if status == 0 {
            WindowsBuildVersion {
                major: info.dw_major_version,
                minor: info.dw_minor_version,
                build: info.dw_build_number,
            }
        } else {
            WindowsBuildVersion {
                major: 0,
                minor: 0,
                build: 0,
            }
        }
    }

    /// Exact COM vtable layout for public `IVirtualDesktopManager` from `shobjidl_core.h`.
    #[repr(C)]
    struct IVirtualDesktopManagerVtbl {
        // IUnknown
        // SAFETY: Function-pointer slot matching `IUnknown::QueryInterface` COM ABI (`extern "system"`).
        query_interface: unsafe extern "system" fn(
            this: *mut core::ffi::c_void,
            riid: *const GUID,
            ppv: *mut *mut core::ffi::c_void,
        ) -> i32,
        // SAFETY: Function-pointer slot matching `IUnknown::AddRef` COM ABI (`extern "system"`).
        add_ref: unsafe extern "system" fn(this: *mut core::ffi::c_void) -> u32,
        // SAFETY: Function-pointer slot matching `IUnknown::Release` COM ABI (`extern "system"`).
        release: unsafe extern "system" fn(this: *mut core::ffi::c_void) -> u32,
        // IVirtualDesktopManager
        // SAFETY: Function-pointer slot matching `IVirtualDesktopManager::IsWindowOnCurrentVirtualDesktop` COM ABI.
        is_window_on_current_virtual_desktop: unsafe extern "system" fn(
            this: *mut core::ffi::c_void,
            top_level_window: HWND,
            on_current_desktop: *mut BOOL,
        ) -> i32,
        // SAFETY: Function-pointer slot matching `IVirtualDesktopManager::GetWindowDesktopId` COM ABI.
        get_window_desktop_id: unsafe extern "system" fn(
            this: *mut core::ffi::c_void,
            top_level_window: HWND,
            desktop_id: *mut GUID,
        ) -> i32,
        // SAFETY: Function-pointer slot matching `IVirtualDesktopManager::MoveWindowToDesktop` COM ABI.
        move_window_to_desktop: unsafe extern "system" fn(
            this: *mut core::ffi::c_void,
            top_level_window: HWND,
            desktop_id: *const GUID,
        ) -> i32,
    }

    #[repr(C)]
    struct IVirtualDesktopManagerRaw {
        vtbl: *const IVirtualDesktopManagerVtbl,
    }

    /// RAII guard for a COM Single-Threaded Apartment (`COINIT_APARTMENTTHREADED`).
    ///
    /// Calls `CoUninitialize` on drop **only** when `CoInitializeEx` returned `S_OK` or `S_FALSE`,
    /// and clears any thread-local [`VirtualDesktopManager`] first so COM interface pointers are
    /// never released after `CoUninitialize`.
    #[derive(Debug)]
    pub struct ComApartmentGuard {
        hresult: i32,
        needs_uninit: bool,
        _not_send_sync: PhantomData<*const ()>,
    }

    impl ComApartmentGuard {
        /// Initializes COM in STA mode (`COINIT_APARTMENTTHREADED`) on the calling thread.
        ///
        /// Accepts `S_OK`, `S_FALSE` (already STA; balanced with `CoUninitialize` on drop), and
        /// `RPC_E_CHANGED_MODE` (already MTA; does **not** call `CoUninitialize` on drop).
        pub fn init_sta() -> Result<Self, i32> {
            let coinit = COINIT_APARTMENTTHREADED.cast_unsigned();
            // SAFETY: (a) Initializes COM apartment for the calling thread only (`!Send`/`!Sync`). (b) `pvReserved` is null per Win32 spec. (c) Non-reentrant thread-local init. (d) `S_OK`/`S_FALSE` pair with `CoUninitialize`; `RPC_E_CHANGED_MODE` does not; errors return `Err`.
            let hr = unsafe { CoInitializeEx(ptr::null(), coinit) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    hresult: hr,
                    needs_uninit: true,
                    _not_send_sync: PhantomData,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    hresult: hr,
                    needs_uninit: false,
                    _not_send_sync: PhantomData,
                })
            } else {
                Err(hr)
            }
        }

        /// Returns the raw `HRESULT` returned by `CoInitializeEx`.
        #[must_use]
        pub const fn hresult(&self) -> i32 {
            self.hresult
        }

        /// Returns `true` when this guard owns a matching `CoUninitialize` call (`S_OK`/`S_FALSE`).
        #[must_use]
        pub const fn owns_apartment(&self) -> bool {
            self.needs_uninit
        }
    }

    impl Drop for ComApartmentGuard {
        fn drop(&mut self) {
            // Always release any TLS COM interface before leaving the guarded scope
            // (even when `RPC_E_CHANGED_MODE` left apartment ownership to the caller).
            clear_thread_local_vdm();
            if self.needs_uninit {
                // SAFETY: (a) `!Send`/`!Sync` guarantees drop runs on the exact thread that called `CoInitializeEx`.
                // (b) No owned COM pointers remain in TLS after `clear_thread_local_vdm()`.
                // (c) Non-reentrant teardown paired with `S_OK`/`S_FALSE`.
                // (d) `CoUninitialize` returns void and is invoked exactly once because `needs_uninit` is cleared.
                unsafe {
                    CoUninitialize();
                }
                self.needs_uninit = false;
            }
        }
    }

    /// Safe wrapper around the public, documented Windows `IVirtualDesktopManager` COM interface.
    ///
    /// Strictly `!Send + !Sync` so it remains bound to the COM apartment thread that created it.
    pub struct VirtualDesktopManager {
        ptr: NonNull<IVirtualDesktopManagerRaw>,
        _not_send_sync: PhantomData<*const ()>,
    }

    impl std::fmt::Debug for VirtualDesktopManager {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("VirtualDesktopManager")
                .field("ptr", &self.ptr)
                .finish()
        }
    }

    impl VirtualDesktopManager {
        /// Instantiates `CLSID_VirtualDesktopManager` requesting `IID_IVirtualDesktopManager`.
        ///
        /// The calling thread must already have COM initialized (e.g., via [`ComApartmentGuard`]).
        pub fn new() -> Result<Self, i32> {
            let clsid = CLSID_VIRTUAL_DESKTOP_MANAGER;
            let iid = IID_IVIRTUAL_DESKTOP_MANAGER;
            let mut raw: *mut core::ffi::c_void = ptr::null_mut();
            // SAFETY: (a) Calling thread must hold a COM apartment; returned wrapper is `!Send`/`!Sync`.
            // (b) `clsid`/`iid` are valid stack GUIDs; `raw` is a valid stack out-param; ownership transfers to `Self` and is released in `Drop`.
            // (c) `CLSCTX_INPROC_SERVER` COM activation; no callbacks into our state.
            // (d) Returns `HRESULT`; non-zero or null `raw` returns `Err` without creating `Self`.
            let hr = unsafe {
                CoCreateInstance(
                    &raw const clsid,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &raw const iid,
                    &raw mut raw,
                )
            };
            if hr < 0 {
                return Err(hr);
            }
            let Some(ptr) = NonNull::new(raw.cast::<IVirtualDesktopManagerRaw>()) else {
                // Return `E_POINTER` when COM reports success with a null out-pointer.
                return Err(0x8000_4003_u32.cast_signed());
            };
            Ok(Self {
                ptr,
                _not_send_sync: PhantomData,
            })
        }

        /// Calls `IsWindowOnCurrentVirtualDesktop` on `GetAncestor(hwnd, GA_ROOTOWNER)`,
        /// returning the raw `HRESULT` alongside the mapped [`Desktop`] value.
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        pub fn query_desktop_with_hr(&self, hwnd: HWND) -> (i32, Desktop) {
            if hwnd.is_null() {
                return (0, Desktop::Unknown);
            }

            // SAFETY: (a) Read-only Win32 ancestor lookup safe on this STA thread.
            // (b) `hwnd` is checked non-null; returns root owner HWND or null.
            // (c) Kernel metadata lookup; non-reentrant.
            // (d) Null falls back to `hwnd` so the COM method validates it cleanly.
            let root = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
            let target = if root.is_null() { hwnd } else { root };

            let mut on_current: BOOL = 0;
            // SAFETY: (a) `!Send`/`!Sync` guarantees invocation on the creating COM apartment thread.
            // (b) `self.ptr` is an owned non-null `IVirtualDesktopManager` interface pointer valid until `Drop`; `on_current` is a valid stack `BOOL` out-param.
            // (c) Read-only documented public COM call matching `shobjidl_core.h` vtable slot 3.
            // (d) Failing `HRESULT` maps fail-open to `Desktop::Unknown` via `map_vdm_result`.
            let hr = unsafe {
                let vtbl = self.ptr.as_ref().vtbl;
                if vtbl.is_null() {
                    return (-1, Desktop::Unknown);
                }
                ((*vtbl).is_window_on_current_virtual_desktop)(
                    self.ptr.as_ptr().cast(),
                    target,
                    &raw mut on_current,
                )
            };
            (hr, map_vdm_result(hr, on_current))
        }

        /// Queries whether `hwnd`'s root owner resides on the current virtual desktop.
        ///
        /// Maps `Ok(TRUE)` to [`Desktop::Current`], `Ok(FALSE)` to [`Desktop::Other`], and any
        /// error or unavailable result fail-open to [`Desktop::Unknown`].
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        pub fn is_window_on_current_desktop(&self, hwnd: HWND) -> Desktop {
            self.query_desktop_with_hr(hwnd).1
        }
    }

    impl Drop for VirtualDesktopManager {
        fn drop(&mut self) {
            // SAFETY: (a) `!Send`/`!Sync` guarantees release runs on the creating COM apartment thread.
            // (b) `self.ptr` is owned uniquely by `Self` and released exactly once here.
            // (c) Standard `IUnknown::Release` on slot 2.
            // (d) Returns updated refcount (`u32`), ignored after relinquishing our reference.
            unsafe {
                let vtbl = self.ptr.as_ref().vtbl;
                if !vtbl.is_null() {
                    let _ = ((*vtbl).release)(self.ptr.as_ptr().cast());
                }
            }
        }
    }

    thread_local! {
        static TLS_VDM: RefCell<Option<VirtualDesktopManager>> = const { RefCell::new(None) };
    }

    /// Drops the thread-local cached [`VirtualDesktopManager`] (e.g., on `TaskbarCreated` or
    /// before calling `CoUninitialize`).
    pub fn clear_thread_local_vdm() {
        let _ = TLS_VDM.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = None;
            }
        });
    }

    /// Queries the virtual desktop membership of `hwnd` using a lazily initialized thread-local
    /// [`VirtualDesktopManager`].
    ///
    /// Safe to call on threads with or without COM initialized: if COM is unavailable on the
    /// calling thread, returns [`Desktop::Unknown`] (fail-open). If the shell RPC server
    /// disconnected (e.g., Explorer restart), invalidates the cached instance so the next query
    /// rebuilds it.
    ///
    /// Threads that call `CoUninitialize` directly (instead of using [`ComApartmentGuard`]) must
    /// call [`clear_thread_local_vdm`] first.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn query_window_desktop(hwnd: HWND) -> Desktop {
        if hwnd.is_null() {
            return Desktop::Unknown;
        }

        let Ok(res) = TLS_VDM.try_with(|cell| {
            let Ok(mut slot) = cell.try_borrow_mut() else {
                return Desktop::Unknown;
            };
            if slot.is_none() {
                match VirtualDesktopManager::new() {
                    Ok(vdm) => *slot = Some(vdm),
                    Err(_) => return Desktop::Unknown,
                }
            }
            let Some(vdm) = slot.as_ref() else {
                return Desktop::Unknown;
            };
            let (hr, desktop) = vdm.query_desktop_with_hr(hwnd);
            if hr == RPC_E_DISCONNECTED || hr == RPC_S_SERVER_UNAVAILABLE_HR {
                *slot = None;
            }
            desktop
        }) else {
            return Desktop::Unknown;
        };

        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_vdm_result_handles_current_other_and_fail_open_errors() {
        assert_eq!(map_vdm_result(0, 1), Desktop::Current);
        assert_eq!(map_vdm_result(1, 1), Desktop::Current);
        assert_eq!(map_vdm_result(0, 0), Desktop::Other);
        assert_eq!(map_vdm_result(1, 0), Desktop::Other);

        // Failing HRESULTs must always fail open to Unknown, regardless of out-param value.
        let e_access_denied = 0x8007_0005_u32.cast_signed();
        let e_invalid_arg = 0x8007_0057_u32.cast_signed();
        let rpc_disconnected = 0x8001_0108_u32.cast_signed();
        assert_eq!(map_vdm_result(-1, 0), Desktop::Unknown);
        assert_eq!(map_vdm_result(e_access_denied, 0), Desktop::Unknown);
        assert_eq!(map_vdm_result(e_invalid_arg, 1), Desktop::Unknown);
        assert_eq!(map_vdm_result(rpc_disconnected, 0), Desktop::Unknown);
    }

    #[test]
    fn query_windows_build_version_returns_real_version_on_windows() {
        let ver = query_windows_build_version();
        #[cfg(windows)]
        {
            assert!(ver.major >= 10, "expected Windows 10+, got {ver:?}");
            assert!(ver.build > 0, "expected positive build number, got {ver:?}");
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                ver,
                WindowsBuildVersion {
                    major: 0,
                    minor: 0,
                    build: 0,
                }
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn com_apartment_and_vdm_lifecycle_works_on_windows() {
        let guard = ComApartmentGuard::init_sta();
        assert!(
            guard.is_ok(),
            "ComApartmentGuard::init_sta failed: {guard:?}"
        );
        let vdm = VirtualDesktopManager::new();
        assert!(vdm.is_ok(), "VirtualDesktopManager::new failed: {vdm:?}");
        if let Ok(vdm) = vdm {
            assert_eq!(
                vdm.is_window_on_current_desktop(std::ptr::null_mut()),
                Desktop::Unknown
            );
        }
        assert_eq!(query_window_desktop(std::ptr::null_mut()), Desktop::Unknown);
        clear_thread_local_vdm();
        drop(guard);
    }
}
