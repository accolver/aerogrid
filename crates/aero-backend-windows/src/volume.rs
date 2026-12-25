//! Windows `CoreAudio` master volume control (`IAudioEndpointVolume`, `TDD.md §9`).
//!
//! Pure volume transition math (`compute_windows_volume_transition`, `scalar_to_percent`)
//! compiles and unit-tests on all OSes with zero `unsafe`.
//! The Windows Vista+ `CoreAudio` COM implementation (`apply_windows_volume`) is gated behind
//! `#[cfg(windows)]` and uses only standard documented interfaces from `mmdeviceapi.h` and
//! `endpointvolume.h` with RAII `ComPtr` / `CoUninitialize` drop guards.

use aero_platform::VolumeOp;

/// Clamps an arbitrary `f32` scalar into `0.0..=1.0`, mapping `NaN` and `-inf` to `0.0`
/// and `+inf` to `1.0`.
#[must_use]
fn sanitize_scalar(scalar: f32) -> f32 {
    if scalar.is_finite() {
        scalar.clamp(0.0, 1.0)
    } else if scalar.is_infinite() && scalar.is_sign_positive() {
        1.0
    } else {
        0.0
    }
}

/// Computes the next `(scalar, muted)` `CoreAudio` endpoint state for a [`VolumeOp`].
///
/// - `NaN`, `-inf`, and negative inputs clamp to `0.0`; `+inf` and values `> 1.0` clamp to `1.0`.
/// - `VolumeOp::Up` and `VolumeOp::Set` unmute the endpoint, matching macOS and Linux parity.
/// - `VolumeOp::Down` preserves the current mute state.
#[must_use]
pub fn compute_windows_volume_transition(
    current_scalar: f32,
    current_muted: bool,
    op: VolumeOp,
) -> (f32, bool) {
    let current = sanitize_scalar(current_scalar);
    match op {
        VolumeOp::Up { step_bps, .. } => {
            let delta = f32::from(step_bps) / 10_000.0;
            ((current + delta).clamp(0.0, 1.0), false)
        }
        VolumeOp::Down { step_bps, .. } => {
            let delta = f32::from(step_bps) / 10_000.0;
            ((current - delta).clamp(0.0, 1.0), current_muted)
        }
        VolumeOp::Set { percent, .. } => (f32::from(percent.min(100)) / 100.0, false),
        VolumeOp::Mute { .. } => (current, true),
        VolumeOp::Unmute { .. } => (current, false),
        VolumeOp::MuteToggle { .. } => (current, !current_muted),
    }
}

/// Converts a `0.0..=1.0` volume scalar into a rounded integer percentage in `0..=100`.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn scalar_to_percent(scalar: f32) -> u8 {
    let clamped = sanitize_scalar(scalar);
    ((clamped * 100.0).round() as u8).min(100)
}

#[cfg(windows)]
mod win32_coreaudio {
    use std::ffi::c_void;
    use std::ptr;

    use aero_platform::VolumeOp;
    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::core::{GUID, HRESULT};

    use super::{compute_windows_volume_transition, scalar_to_percent};

    /// `CLSID_MMDeviceEnumerator` (`BCDE0395-E52F-467C-8E3D-C4579291692E`, `mmdeviceapi.h`).
    static CLSID_MM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xBCDE_0395_E52F_467C_8E3D_C457_9291_692E);
    /// `IID_IMMDeviceEnumerator` (`A95664D2-9614-4F35-A746-DE8DB63617E6`, `mmdeviceapi.h`).
    static IID_IMM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xA956_64D2_9614_4F35_A746_DE8D_B636_17E6);
    /// `IID_IAudioEndpointVolume` (`5CDF2C82-841E-4546-9722-0CF74078229A`, `endpointvolume.h`).
    static IID_IAUDIO_ENDPOINT_VOLUME: GUID =
        GUID::from_u128(0x5CDF_2C82_841E_4546_9722_0CF7_4078_229A);

    /// `EDataFlow::eRender` (`mmdeviceapi.h`).
    const E_RENDER: i32 = 0;
    /// `ERole::eConsole` (`mmdeviceapi.h`).
    const E_CONSOLE: i32 = 0;

    // SAFETY: Standard `IUnknown::Release` COM ABI signature (`unknwn.h`).
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    // SAFETY: Standard `IMMDeviceEnumerator::GetDefaultAudioEndpoint` COM ABI signature (`mmdeviceapi.h`).
    type GetDefaultEpFn = unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> i32;
    // SAFETY: Standard `IMMDevice::Activate` COM ABI signature (`mmdeviceapi.h`).
    type ActivateFn = unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> HRESULT;
    // SAFETY: Standard `IAudioEndpointVolume::SetMasterVolumeLevelScalar` COM ABI signature (`endpointvolume.h`).
    type SetScalarFn = unsafe extern "system" fn(*mut c_void, f32, *const GUID) -> HRESULT;
    // SAFETY: Standard `IAudioEndpointVolume::GetMasterVolumeLevelScalar` COM ABI signature (`endpointvolume.h`).
    type GetScalarFn = unsafe extern "system" fn(*mut c_void, *mut f32) -> HRESULT;
    // SAFETY: Standard `IAudioEndpointVolume::SetMute` COM ABI signature (`endpointvolume.h`).
    type SetMuteFn = unsafe extern "system" fn(*mut c_void, i32, *const GUID) -> HRESULT;
    // SAFETY: Standard `IAudioEndpointVolume::GetMute` COM ABI signature (`endpointvolume.h`).
    type GetMuteFn = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface: *const c_void,
        add_ref: *const c_void,
        release: ReleaseFn,
    }

    #[repr(C)]
    struct IMMDeviceEnumeratorVtbl {
        base: IUnknownVtbl,
        enum_audio_endpoints: *const c_void,
        get_default_audio_endpoint: GetDefaultEpFn,
    }

    #[repr(C)]
    struct IMMDeviceVtbl {
        base: IUnknownVtbl,
        activate: ActivateFn,
    }

    #[repr(C)]
    struct IAudioEndpointVolumeVtbl {
        base: IUnknownVtbl,
        register_control_change_notify: *const c_void,
        unregister_control_change_notify: *const c_void,
        get_channel_count: *const c_void,
        set_master_volume_level: *const c_void,
        set_master_volume_level_scalar: SetScalarFn,
        get_master_volume_level: *const c_void,
        get_master_volume_level_scalar: GetScalarFn,
        set_channel_volume_level: *const c_void,
        set_channel_volume_level_scalar: *const c_void,
        get_channel_volume_level: *const c_void,
        get_channel_volume_level_scalar: *const c_void,
        set_mute: SetMuteFn,
        get_mute: GetMuteFn,
    }

    /// RAII guard that calls `CoUninitialize` only when `CoInitializeEx` returned `S_OK`/`S_FALSE`.
    struct ComInitGuard {
        should_uninit: bool,
    }

    impl ComInitGuard {
        fn init_sta() -> Result<Self, String> {
            // SAFETY: Initializes COM apartment on the calling worker thread; `CoUninitialize` is paired in `Drop` only on `S_OK`/`S_FALSE`.
            let hr = unsafe {
                CoInitializeEx(
                    ptr::null(),
                    u32::try_from(COINIT_APARTMENTTHREADED).unwrap_or(2),
                )
            };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(format!("CoInitializeEx failed: HRESULT 0x{hr:08X}"))
            }
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Paired with a successful `CoInitializeEx` (`S_OK`/`S_FALSE`) on the same thread.
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    /// RAII owner of a COM interface pointer whose `Drop` invokes `IUnknown::Release`.
    struct ComPtr {
        ptr: *mut c_void,
    }

    impl ComPtr {
        const fn from_raw(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self { ptr })
            }
        }

        const fn as_ptr(&self) -> *mut c_void {
            self.ptr
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `self.ptr` is a valid non-null COM interface pointer whose first field points to an `IUnknownVtbl`; released exactly once in `Drop`.
                unsafe {
                    let vtbl = *(self.ptr.cast::<*const IUnknownVtbl>());
                    ((*vtbl).release)(self.ptr);
                }
                self.ptr = ptr::null_mut();
            }
        }
    }

    fn open_default_endpoint_volume() -> Result<ComPtr, String> {
        let mut enum_raw: *mut c_void = ptr::null_mut();
        // SAFETY: COM is initialized on this thread; `CLSID_MM_DEVICE_ENUMERATOR` and `IID_IMM_DEVICE_ENUMERATOR` are documented Vista+ GUIDs; `enum_raw` is wrapped in `ComPtr` on success.
        let hr = unsafe {
            CoCreateInstance(
                &raw const CLSID_MM_DEVICE_ENUMERATOR,
                ptr::null_mut(),
                CLSCTX_ALL,
                &raw const IID_IMM_DEVICE_ENUMERATOR,
                &raw mut enum_raw,
            )
        };
        if hr < 0 {
            return Err(format!(
                "CoCreateInstance(MMDeviceEnumerator) failed: HRESULT 0x{hr:08X}"
            ));
        }
        let enumerator = ComPtr::from_raw(enum_raw)
            .ok_or_else(|| "CoCreateInstance returned null IMMDeviceEnumerator".to_owned())?;

        let mut device_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `enumerator` is a valid `IMMDeviceEnumerator` COM pointer; `GetDefaultAudioEndpoint` writes an owned `IMMDevice` interface pointer on success.
        let hr = unsafe {
            let vtbl = *(enumerator.as_ptr().cast::<*const IMMDeviceEnumeratorVtbl>());
            ((*vtbl).get_default_audio_endpoint)(
                enumerator.as_ptr(),
                E_RENDER,
                E_CONSOLE,
                &raw mut device_raw,
            )
        };
        if hr < 0 {
            return Err(format!(
                "IMMDeviceEnumerator::GetDefaultAudioEndpoint failed: HRESULT 0x{hr:08X}"
            ));
        }
        let device = ComPtr::from_raw(device_raw)
            .ok_or_else(|| "GetDefaultAudioEndpoint returned null IMMDevice".to_owned())?;

        let mut endpoint_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `device` is a valid `IMMDevice` COM pointer; `Activate` with `IID_IAUDIO_ENDPOINT_VOLUME` writes an owned `IAudioEndpointVolume` pointer on success.
        let hr = unsafe {
            let vtbl = *(device.as_ptr().cast::<*const IMMDeviceVtbl>());
            ((*vtbl).activate)(
                device.as_ptr(),
                &raw const IID_IAUDIO_ENDPOINT_VOLUME,
                CLSCTX_ALL,
                ptr::null_mut(),
                &raw mut endpoint_raw,
            )
        };
        if hr < 0 {
            return Err(format!(
                "IMMDevice::Activate(IAudioEndpointVolume) failed: HRESULT 0x{hr:08X}"
            ));
        }
        ComPtr::from_raw(endpoint_raw)
            .ok_or_else(|| "IMMDevice::Activate returned null IAudioEndpointVolume".to_owned())
    }

    /// Applies `op` to the default Windows console audio render endpoint via `CoreAudio` COM
    /// and returns `(new_percent, new_muted)`.
    pub fn apply_windows_volume_state(op: VolumeOp) -> Result<(u8, bool), String> {
        let _com = ComInitGuard::init_sta()?;
        let endpoint = open_default_endpoint_volume()?;

        let mut current_scalar: f32 = 0.0;
        // SAFETY: `endpoint` is a valid `IAudioEndpointVolume` COM pointer and `current_scalar` is a valid stack `f32` out-param.
        let hr = unsafe {
            let vtbl = *(endpoint.as_ptr().cast::<*const IAudioEndpointVolumeVtbl>());
            ((*vtbl).get_master_volume_level_scalar)(endpoint.as_ptr(), &raw mut current_scalar)
        };
        if hr < 0 {
            return Err(format!(
                "IAudioEndpointVolume::GetMasterVolumeLevelScalar failed: HRESULT 0x{hr:08X}"
            ));
        }

        let mut current_muted_raw: i32 = 0;
        // SAFETY: `endpoint` is a valid `IAudioEndpointVolume` COM pointer and `current_muted_raw` is a valid stack `BOOL` (`i32`) out-param.
        let hr = unsafe {
            let vtbl = *(endpoint.as_ptr().cast::<*const IAudioEndpointVolumeVtbl>());
            ((*vtbl).get_mute)(endpoint.as_ptr(), &raw mut current_muted_raw)
        };
        if hr < 0 {
            return Err(format!(
                "IAudioEndpointVolume::GetMute failed: HRESULT 0x{hr:08X}"
            ));
        }
        let current_muted = current_muted_raw != 0;

        let (next_scalar, next_muted) =
            compute_windows_volume_transition(current_scalar, current_muted, op);

        if !current_scalar.is_finite()
            || (next_scalar - current_scalar).abs() > 1e-6
            || matches!(op, VolumeOp::Set { .. })
        {
            // SAFETY: `endpoint` is a valid `IAudioEndpointVolume` COM pointer; `next_scalar` is clamped to `0.0..=1.0`; null event context GUID is permitted by CoreAudio.
            let hr = unsafe {
                let vtbl = *(endpoint.as_ptr().cast::<*const IAudioEndpointVolumeVtbl>());
                ((*vtbl).set_master_volume_level_scalar)(
                    endpoint.as_ptr(),
                    next_scalar,
                    ptr::null(),
                )
            };
            if hr < 0 {
                return Err(format!(
                    "IAudioEndpointVolume::SetMasterVolumeLevelScalar failed: HRESULT 0x{hr:08X}"
                ));
            }
        }

        if next_muted != current_muted {
            // SAFETY: `endpoint` is a valid `IAudioEndpointVolume` COM pointer; null event context GUID is permitted by CoreAudio.
            let hr = unsafe {
                let vtbl = *(endpoint.as_ptr().cast::<*const IAudioEndpointVolumeVtbl>());
                ((*vtbl).set_mute)(endpoint.as_ptr(), i32::from(next_muted), ptr::null())
            };
            if hr < 0 {
                return Err(format!(
                    "IAudioEndpointVolume::SetMute failed: HRESULT 0x{hr:08X}"
                ));
            }
        }

        Ok((scalar_to_percent(next_scalar), next_muted))
    }

    /// Applies `op` to the default Windows console audio render endpoint via `CoreAudio` COM
    /// and returns the resulting volume percentage in `0..=100`.
    pub fn apply_windows_volume(op: VolumeOp) -> Result<u8, String> {
        apply_windows_volume_state(op).map(|(percent, _muted)| percent)
    }
}

#[cfg(windows)]
pub use win32_coreaudio::{apply_windows_volume, apply_windows_volume_state};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_up_adds_step_clamps_and_unmutes() {
        let (next, muted) = compute_windows_volume_transition(
            0.50,
            true,
            VolumeOp::Up {
                step_bps: 625,
                show_gui: false,
            },
        );
        assert!((next - 0.5625).abs() < 1e-6);
        assert!(!muted);

        let (clamped, muted_top) = compute_windows_volume_transition(
            0.98,
            true,
            VolumeOp::Up {
                step_bps: 1000,
                show_gui: true,
            },
        );
        assert!((clamped - 1.0).abs() < 1e-6);
        assert!(!muted_top);
    }

    #[test]
    fn volume_down_subtracts_step_clamps_and_preserves_mute() {
        let (next, muted) = compute_windows_volume_transition(
            0.50,
            true,
            VolumeOp::Down {
                step_bps: 625,
                show_gui: false,
            },
        );
        assert!((next - 0.4375).abs() < 1e-6);
        assert!(muted);

        let (clamped, unmuted) = compute_windows_volume_transition(
            0.02,
            false,
            VolumeOp::Down {
                step_bps: 625,
                show_gui: false,
            },
        );
        assert!((clamped - 0.0).abs() < 1e-6);
        assert!(!unmuted);
    }

    #[test]
    fn volume_set_clamps_percent_and_unmutes() {
        let (next, muted) = compute_windows_volume_transition(
            0.10,
            true,
            VolumeOp::Set {
                percent: 75,
                show_gui: false,
            },
        );
        assert!((next - 0.75).abs() < 1e-6);
        assert!(!muted);

        let (clamped, muted_over) = compute_windows_volume_transition(
            0.10,
            true,
            VolumeOp::Set {
                percent: 250,
                show_gui: false,
            },
        );
        assert!((clamped - 1.0).abs() < 1e-6);
        assert!(!muted_over);
    }

    #[test]
    fn volume_mute_unmute_and_toggle_preserve_clamped_scalar() {
        let (s1, m1) =
            compute_windows_volume_transition(0.42, false, VolumeOp::Mute { show_gui: false });
        assert!((s1 - 0.42).abs() < 1e-6);
        assert!(m1);

        let (s2, m2) =
            compute_windows_volume_transition(0.42, true, VolumeOp::Unmute { show_gui: false });
        assert!((s2 - 0.42).abs() < 1e-6);
        assert!(!m2);

        let (s3, m3) = compute_windows_volume_transition(
            0.42,
            false,
            VolumeOp::MuteToggle { show_gui: false },
        );
        assert!((s3 - 0.42).abs() < 1e-6);
        assert!(m3);

        let (s4, m4) =
            compute_windows_volume_transition(0.42, true, VolumeOp::MuteToggle { show_gui: false });
        assert!((s4 - 0.42).abs() < 1e-6);
        assert!(!m4);
    }

    #[test]
    fn volume_transition_and_percent_sanitize_nan_inf_and_out_of_range() {
        let (nan_s, _) =
            compute_windows_volume_transition(f32::NAN, false, VolumeOp::Mute { show_gui: false });
        assert!((nan_s - 0.0).abs() < 1e-6);

        let (pos_inf_s, _) = compute_windows_volume_transition(
            f32::INFINITY,
            false,
            VolumeOp::Mute { show_gui: false },
        );
        assert!((pos_inf_s - 1.0).abs() < 1e-6);

        let (neg_inf_s, _) = compute_windows_volume_transition(
            f32::NEG_INFINITY,
            false,
            VolumeOp::Mute { show_gui: false },
        );
        assert!((neg_inf_s - 0.0).abs() < 1e-6);

        let (over_s, _) =
            compute_windows_volume_transition(5.0, false, VolumeOp::Mute { show_gui: false });
        assert!((over_s - 1.0).abs() < 1e-6);

        let (under_s, _) =
            compute_windows_volume_transition(-3.0, false, VolumeOp::Mute { show_gui: false });
        assert!((under_s - 0.0).abs() < 1e-6);

        assert_eq!(scalar_to_percent(0.0), 0);
        assert_eq!(scalar_to_percent(0.5625), 56);
        assert_eq!(scalar_to_percent(0.996), 100);
        assert_eq!(scalar_to_percent(1.0), 100);
        assert_eq!(scalar_to_percent(f32::NAN), 0);
        assert_eq!(scalar_to_percent(f32::INFINITY), 100);
        assert_eq!(scalar_to_percent(f32::NEG_INFINITY), 0);
        assert_eq!(scalar_to_percent(-0.5), 0);
        assert_eq!(scalar_to_percent(1.8), 100);
    }
}
