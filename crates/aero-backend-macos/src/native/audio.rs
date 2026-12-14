#![allow(unsafe_code)]

//! macOS `CoreAudio` / `AudioToolbox` `volume [--no-gui]` controller (`TDD.md §7.3.4`, `H1`).
//!
//! Hard invariants enforced here:
//! - Runs strictly off-Brain and off-Main on a dedicated serial GCD queue (`io.aerospace-rs.volume`)
//!   with an atomic backlog cap (`MAX_PENDING_VOLUME_OPS = 8`) rejecting excess requests with
//!   `PlatformError::Timeout` so rapid key-repeat can never wedge the daemon or audio HAL.
//! - Resolves volume channels in strict Apple fallback order:
//!   `kAudioHardwareServiceDeviceProperty_VirtualMainVolume` -> `ElementMain` `VolumeScalar` ->
//!   `PreferredChannelsForStereo` -> channels `[1, 2]`; returns clean `PlatformError::OsError` on
//!   fixed-volume HDMI/DisplayPort/S/PDIF devices.
//! - Uses independent 4-byte `u32` `kAudioDevicePropertyMute` (`0`/`1`), unmuting on `Up` / `Set(>0)`.
//! - Invokes the non-activating Volume HUD callback strictly on `Ok` when `op.show_gui()` is `true`.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aero_platform::{PlatformError, VolumeOp};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2_audio_toolbox::kAudioHardwareServiceDeviceProperty_VirtualMainVolume;
use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectID,
    AudioObjectIsPropertySettable, AudioObjectPropertyAddress, AudioObjectPropertyElement,
    AudioObjectPropertySelector, AudioObjectSetPropertyData, kAudioDevicePropertyMute,
    kAudioDevicePropertyPreferredChannelsForStereo, kAudioDevicePropertyVolumeScalar,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
};

type AudioDeviceID = AudioObjectID;

use crate::audio_math::{avrcp_step_up_nudge, compute_volume_transition, scalar_to_percent};
use crate::engine::VolumeAdjustDoneCb;

/// Maximum queued `CoreAudio` volume requests before backpressure rejects with `Timeout` (`H1`).
const MAX_PENDING_VOLUME_OPS: usize = 8;

/// Callback invoked on successful GUI-enabled volume change: `(percent: Option<0..=100>, muted)`.
pub(crate) type VolumeHudNotifyFn = Arc<dyn Fn(Option<u8>, bool) + Send + Sync>;

/// Dedicated serial `CoreAudio` volume controller (`TDD.md §7.3.4`, `H1`).
pub(crate) struct CoreAudioVolumeController {
    queue: DispatchRetained<DispatchQueue>,
    in_flight: Arc<AtomicUsize>,
    on_show_hud: VolumeHudNotifyFn,
}

impl std::fmt::Debug for CoreAudioVolumeController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreAudioVolumeController")
            .field("in_flight", &self.in_flight.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl CoreAudioVolumeController {
    #[must_use]
    pub(crate) fn new(on_show_hud: VolumeHudNotifyFn) -> Self {
        let queue = DispatchQueue::new("io.aerospace-rs.volume", DispatchQueueAttr::SERIAL);
        Self {
            queue,
            in_flight: Arc::new(AtomicUsize::new(0)),
            on_show_hud,
        }
    }

    /// Dispatches `op` asynchronously onto the dedicated serial `CoreAudio` queue with bounded backlog.
    pub(crate) fn adjust_async(&self, op: VolumeOp, on_done: VolumeAdjustDoneCb) {
        let prev = self.in_flight.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_PENDING_VOLUME_OPS {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            on_done(Err(PlatformError::Timeout));
            return;
        }
        let counter = Arc::clone(&self.in_flight);
        let hud_cb = Arc::clone(&self.on_show_hud);
        self.queue.exec_async(move || {
            let res = adjust_default_output_volume_sync(op);
            counter.fetch_sub(1, Ordering::AcqRel);
            if let Ok((pct, Some(muted))) = res {
                if op.show_gui() {
                    hud_cb(pct, muted);
                }
            }
            on_done(res);
        });
    }
}

#[derive(Debug, Clone)]
enum VolumeTarget {
    VirtualMain,
    MainScalar,
    Channels(Vec<AudioObjectPropertyElement>),
}

const fn output_addr(
    selector: AudioObjectPropertySelector,
    element: AudioObjectPropertyElement,
) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: element,
    }
}

fn has_settable_property(dev: AudioObjectID, addr: AudioObjectPropertyAddress) -> bool {
    let mut addr = addr;
    // SAFETY: `addr` is a valid stack `AudioObjectPropertyAddress` passed to CoreAudio HAL.
    let has = unsafe { AudioObjectHasProperty(dev, NonNull::from(&mut addr)) };
    if !has {
        return false;
    }
    let mut settable: u8 = 0;
    // SAFETY: `addr` and `settable` are valid non-null stack pointers.
    let status = unsafe {
        AudioObjectIsPropertySettable(dev, NonNull::from(&mut addr), NonNull::from(&mut settable))
    };
    status == 0 && settable != 0
}

fn get_default_output_device() -> Result<AudioDeviceID, PlatformError> {
    let mut addr = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut dev: AudioDeviceID = 0;
    let mut size = u32::try_from(std::mem::size_of::<AudioDeviceID>()).unwrap_or(4);
    let system_obj = AudioObjectID::try_from(kAudioObjectSystemObject).unwrap_or(1);
    // SAFETY: `addr`, `size`, and `dev` are valid aligned pointers matching `AudioDeviceID`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            system_obj,
            NonNull::from(&mut addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut dev).cast::<c_void>(),
        )
    };
    if status != 0 || dev == 0 {
        return Err(PlatformError::OsError(format!(
            "No active CoreAudio default output device (OSStatus {status})"
        )));
    }
    Ok(dev)
}

fn preferred_stereo_channels(dev: AudioDeviceID) -> Option<[u32; 2]> {
    let mut addr = output_addr(
        kAudioDevicePropertyPreferredChannelsForStereo,
        kAudioObjectPropertyElementMain,
    );
    // SAFETY: `addr` is a valid stack `AudioObjectPropertyAddress`.
    if !unsafe { AudioObjectHasProperty(dev, NonNull::from(&mut addr)) } {
        return None;
    }
    let mut chans = [0u32; 2];
    let mut size = u32::try_from(std::mem::size_of::<[u32; 2]>()).unwrap_or(8);
    // SAFETY: `chans` holds 2 `u32` elements (`size == 8` bytes).
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev,
            NonNull::from(&mut addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut chans).cast::<c_void>(),
        )
    };
    (status == 0 && size == 8).then_some(chans)
}

fn resolve_volume_target(dev: AudioDeviceID) -> Option<VolumeTarget> {
    if has_settable_property(
        dev,
        output_addr(
            kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
            kAudioObjectPropertyElementMain,
        ),
    ) {
        return Some(VolumeTarget::VirtualMain);
    }
    if has_settable_property(
        dev,
        output_addr(
            kAudioDevicePropertyVolumeScalar,
            kAudioObjectPropertyElementMain,
        ),
    ) {
        return Some(VolumeTarget::MainScalar);
    }
    let mut channels = Vec::new();
    if let Some([left, right]) = preferred_stereo_channels(dev) {
        for ch in [left, right] {
            if ch != 0
                && !channels.contains(&ch)
                && has_settable_property(dev, output_addr(kAudioDevicePropertyVolumeScalar, ch))
            {
                channels.push(ch);
            }
        }
    }
    if channels.is_empty() {
        for ch in [1u32, 2u32] {
            if has_settable_property(dev, output_addr(kAudioDevicePropertyVolumeScalar, ch)) {
                channels.push(ch);
            }
        }
    }
    (!channels.is_empty()).then_some(VolumeTarget::Channels(channels))
}

fn get_f32_property(dev: AudioDeviceID, mut addr: AudioObjectPropertyAddress) -> Option<f32> {
    let mut val: f32 = 0.0;
    let mut size = u32::try_from(std::mem::size_of::<f32>()).unwrap_or(4);
    // SAFETY: `addr`, `size`, and `val` are valid pointers matching `f32` (4 bytes).
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev,
            NonNull::from(&mut addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut val).cast::<c_void>(),
        )
    };
    (status == 0 && val.is_finite()).then_some(val.clamp(0.0, 1.0))
}

fn set_f32_property(
    dev: AudioDeviceID,
    mut addr: AudioObjectPropertyAddress,
    val: f32,
) -> Result<(), PlatformError> {
    let mut clamped = val.clamp(0.0, 1.0);
    let size = u32::try_from(std::mem::size_of::<f32>()).unwrap_or(4);
    // SAFETY: `addr` and `clamped` are valid pointers matching `f32` (4 bytes).
    let status = unsafe {
        AudioObjectSetPropertyData(
            dev,
            NonNull::from(&mut addr),
            0,
            std::ptr::null(),
            size,
            NonNull::from(&mut clamped).cast::<c_void>(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(PlatformError::OsError(format!(
            "CoreAudio volume set failed (OSStatus {status})"
        )))
    }
}

fn read_volume_scalar(dev: AudioDeviceID, target: &VolumeTarget) -> Option<f32> {
    match target {
        VolumeTarget::VirtualMain => get_f32_property(
            dev,
            output_addr(
                kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
                kAudioObjectPropertyElementMain,
            ),
        ),
        VolumeTarget::MainScalar => get_f32_property(
            dev,
            output_addr(
                kAudioDevicePropertyVolumeScalar,
                kAudioObjectPropertyElementMain,
            ),
        ),
        VolumeTarget::Channels(chans) => {
            let mut sum = 0.0f32;
            let mut count = 0u32;
            for &ch in chans {
                if let Some(v) =
                    get_f32_property(dev, output_addr(kAudioDevicePropertyVolumeScalar, ch))
                {
                    sum += v;
                    count += 1;
                }
            }
            (count > 0)
                .then(|| (sum / f32::from(u16::try_from(count).unwrap_or(1))).clamp(0.0, 1.0))
        }
    }
}

fn write_volume_scalar(
    dev: AudioDeviceID,
    target: &VolumeTarget,
    scalar: f32,
) -> Result<(), PlatformError> {
    match target {
        VolumeTarget::VirtualMain => set_f32_property(
            dev,
            output_addr(
                kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
                kAudioObjectPropertyElementMain,
            ),
            scalar,
        ),
        VolumeTarget::MainScalar => set_f32_property(
            dev,
            output_addr(
                kAudioDevicePropertyVolumeScalar,
                kAudioObjectPropertyElementMain,
            ),
            scalar,
        ),
        VolumeTarget::Channels(chans) => {
            for &ch in chans {
                set_f32_property(
                    dev,
                    output_addr(kAudioDevicePropertyVolumeScalar, ch),
                    scalar,
                )?;
            }
            Ok(())
        }
    }
}

fn resolve_mute_elements(dev: AudioDeviceID) -> Vec<AudioObjectPropertyElement> {
    if has_settable_property(
        dev,
        output_addr(kAudioDevicePropertyMute, kAudioObjectPropertyElementMain),
    ) {
        return vec![kAudioObjectPropertyElementMain];
    }
    let mut chans = Vec::new();
    if let Some([l, r]) = preferred_stereo_channels(dev) {
        for ch in [l, r] {
            if ch != 0
                && !chans.contains(&ch)
                && has_settable_property(dev, output_addr(kAudioDevicePropertyMute, ch))
            {
                chans.push(ch);
            }
        }
    }
    if chans.is_empty() {
        for ch in [1u32, 2u32] {
            if has_settable_property(dev, output_addr(kAudioDevicePropertyMute, ch)) {
                chans.push(ch);
            }
        }
    }
    chans
}

fn read_muted(dev: AudioDeviceID, mute_elems: &[AudioObjectPropertyElement]) -> Option<bool> {
    let &first = mute_elems.first()?;
    let mut addr = output_addr(kAudioDevicePropertyMute, first);
    let mut val: u32 = 0;
    let mut size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: `kAudioDevicePropertyMute` is strictly a 4-byte `UInt32` (`H1`).
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev,
            NonNull::from(&mut addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut val).cast::<c_void>(),
        )
    };
    (status == 0).then_some(val != 0)
}

fn write_muted(
    dev: AudioDeviceID,
    mute_elems: &[AudioObjectPropertyElement],
    muted: bool,
) -> Result<(), PlatformError> {
    if mute_elems.is_empty() {
        return Err(PlatformError::OsError(
            "Default output device does not support software mute control".to_owned(),
        ));
    }
    let mut val: u32 = u32::from(muted);
    let size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    for &el in mute_elems {
        let mut addr = output_addr(kAudioDevicePropertyMute, el);
        // SAFETY: `kAudioDevicePropertyMute` is strictly a 4-byte `UInt32` (`H1`).
        let status = unsafe {
            AudioObjectSetPropertyData(
                dev,
                NonNull::from(&mut addr),
                0,
                std::ptr::null(),
                size,
                NonNull::from(&mut val).cast::<c_void>(),
            )
        };
        if status != 0 {
            return Err(PlatformError::OsError(format!(
                "CoreAudio mute set failed (OSStatus {status})"
            )));
        }
    }
    Ok(())
}

/// Executes a synchronous `CoreAudio` volume/mute mutation on the default output device.
pub(crate) fn adjust_default_output_volume_sync(
    op: VolumeOp,
) -> Result<(Option<u8>, Option<bool>), PlatformError> {
    let dev = get_default_output_device()?;
    let vol_target = resolve_volume_target(dev);
    let mute_elems = resolve_mute_elements(dev);

    let needs_scalar = matches!(
        op,
        VolumeOp::Up { .. } | VolumeOp::Down { .. } | VolumeOp::Set { .. }
    );
    if needs_scalar && vol_target.is_none() {
        return Err(PlatformError::OsError(
            "Default audio output device does not support software volume control (fixed-volume HDMI/DisplayPort/digital output)".to_owned(),
        ));
    }

    let prev_scalar = vol_target
        .as_ref()
        .and_then(|t| read_volume_scalar(dev, t))
        .unwrap_or(0.0);
    let prev_muted = read_muted(dev, &mute_elems).unwrap_or(false);
    let transition = compute_volume_transition(prev_scalar, prev_muted, op);

    if let (Some(target), Some(desired)) = (&vol_target, transition.target_scalar) {
        write_volume_scalar(dev, target, desired)?;
        if let Some(readback) = read_volume_scalar(dev, target) {
            if let Some(nudged) = avrcp_step_up_nudge(prev_scalar, desired, readback, op) {
                let _ = write_volume_scalar(dev, target, nudged);
            }
        }
    }
    if let Some(desired_muted) = transition.target_muted {
        if !mute_elems.is_empty() {
            write_muted(dev, &mute_elems, desired_muted)?;
        } else if !needs_scalar {
            return Err(PlatformError::OsError(
                "Default audio output device does not support software mute control".to_owned(),
            ));
        }
    }

    let final_pct = vol_target
        .as_ref()
        .map(|t| read_volume_scalar(dev, t).map_or(transition.display_percent, scalar_to_percent));
    let final_muted = read_muted(dev, &mute_elems).unwrap_or(transition.display_muted);
    Ok((final_pct, Some(final_muted)))
}
