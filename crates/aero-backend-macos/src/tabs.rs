//! Per-PID `experimental-native-tabs` uncoalesced remap coordinator (`TDD.md §7.3.2`, `H5`).
//!
//! Strictly gated on the startup-frozen `experimental_native_tabs` flag. When a native tab swap
//! replaces one `CGWindowID` with another sharing an identical [`AxNativeTabGroupFingerprint`],
//! unsubscribes the old element, subscribes the new element, transfers queued [`WorkerMailbox`]
//! operations, and reports title updates without false `WindowGone` eviction.

use std::collections::BTreeMap;

use aero_classify::macos::{AxNativeTabGroupFingerprint, match_native_tab_remap};
use aero_platform::PlatformWindowHandle;

use crate::mailbox::WorkerMailbox;

/// Snapshot of a single live AX window belonging to a PID during `kAXMainWindowChangedNotification`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedTabWindow {
    pub cg_window_id: u32,
    pub fingerprint: AxNativeTabGroupFingerprint,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedTabWindow {
    fingerprint: AxNativeTabGroupFingerprint,
    in_flight_set_frame: bool,
}

/// Result of a detected atomic native-tab handle remap (`H5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTabRemapOutcome {
    pub old_handle: PlatformWindowHandle,
    pub new_handle: PlatformWindowHandle,
    pub new_title: String,
    /// `true` iff an in-flight `SetFrame` was interrupted by the swap (so `MacOsEngine` should
    /// also emit `ApplyOutcome::HandleRemapped` to transition `GeometryEchoFsm` cleanly to `Idle`).
    pub interrupted_in_flight_set_frame: bool,
}

/// Per-PID native tab group tracker (`TDD.md §7.3.2`, `H5`).
#[derive(Debug)]
pub struct NativeTabTracker {
    enabled: bool,
    tracked: BTreeMap<u32, TrackedTabWindow>,
}

impl NativeTabTracker {
    #[must_use]
    pub const fn new(experimental_native_tabs: bool) -> Self {
        Self {
            enabled: experimental_native_tabs,
            tracked: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn track_window(&mut self, win: ObservedTabWindow) {
        if win.cg_window_id == 0 {
            return;
        }
        self.tracked.insert(
            win.cg_window_id,
            TrackedTabWindow {
                fingerprint: win.fingerprint,
                in_flight_set_frame: false,
            },
        );
    }

    pub fn remove_window(&mut self, cg_window_id: u32) {
        self.tracked.remove(&cg_window_id);
    }

    pub fn set_in_flight_set_frame(&mut self, cg_window_id: u32, in_flight: bool) {
        if let Some(entry) = self.tracked.get_mut(&cg_window_id) {
            entry.in_flight_set_frame = in_flight;
        }
    }

    /// Runs uncoalesced native-tab diffing on `kAXMainWindowChangedNotification` (`H5`).
    ///
    /// Invokes `unsubscribe_old` + `subscribe_new` (macOS `AXObserver`s bind per `AXUIElementRef`
    /// and cannot be transferred in place) and atomically remaps `mailbox`.
    pub fn reconcile_main_window_changed(
        &mut self,
        curr_windows: &[ObservedTabWindow],
        mailbox: &mut WorkerMailbox,
        mut unsubscribe_old: impl FnMut(PlatformWindowHandle),
        mut subscribe_new: impl FnMut(PlatformWindowHandle),
    ) -> Option<NativeTabRemapOutcome> {
        if !self.enabled {
            return None;
        }
        let prev_pairs: Vec<(u32, AxNativeTabGroupFingerprint)> = self
            .tracked
            .iter()
            .map(|(&wid, w)| (wid, w.fingerprint.clone()))
            .collect();
        let curr_pairs: Vec<(u32, AxNativeTabGroupFingerprint)> = curr_windows
            .iter()
            .map(|w| (w.cg_window_id, w.fingerprint.clone()))
            .collect();

        let (old_wid, new_wid) = match_native_tab_remap(&prev_pairs, &curr_pairs)?;
        let prev_entry = self.tracked.remove(&old_wid)?;
        let new_obs = curr_windows.iter().find(|w| w.cg_window_id == new_wid)?;

        let old_handle = PlatformWindowHandle(u64::from(old_wid));
        let new_handle = PlatformWindowHandle(u64::from(new_wid));

        unsubscribe_old(old_handle);
        subscribe_new(new_handle);
        mailbox.remap_handle(old_handle, new_handle);

        self.tracked.insert(
            new_wid,
            TrackedTabWindow {
                fingerprint: new_obs.fingerprint.clone(),
                in_flight_set_frame: false,
            },
        );

        Some(NativeTabRemapOutcome {
            old_handle,
            new_handle,
            new_title: new_obs.title.clone(),
            interrupted_in_flight_set_frame: prev_entry.in_flight_set_frame,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp() -> AxNativeTabGroupFingerprint {
        AxNativeTabGroupFingerprint {
            ax_subrole: "AXStandardWindow".to_owned(),
            has_close_button: true,
            has_fullscreen_button: true,
            has_minimize_button: true,
        }
    }

    #[test]
    fn native_tab_tracker_respects_config_gate_re_subscribes_and_updates_title() {
        let mut disabled = NativeTabTracker::new(false);
        disabled.track_window(ObservedTabWindow {
            cg_window_id: 10,
            fingerprint: fp(),
            title: "Tab 1".to_owned(),
        });
        let mut mb = WorkerMailbox::new();
        assert!(
            disabled
                .reconcile_main_window_changed(
                    &[ObservedTabWindow {
                        cg_window_id: 20,
                        fingerprint: fp(),
                        title: "Tab 2".to_owned(),
                    }],
                    &mut mb,
                    |_| {},
                    |_| {},
                )
                .is_none(),
            "disabled experimental-native-tabs must never alias windows"
        );

        let mut enabled = NativeTabTracker::new(true);
        enabled.track_window(ObservedTabWindow {
            cg_window_id: 10,
            fingerprint: fp(),
            title: "Tab 1".to_owned(),
        });
        enabled.set_in_flight_set_frame(10, true);

        let mut unsub = Vec::new();
        let mut sub = Vec::new();
        let outcome = enabled.reconcile_main_window_changed(
            &[ObservedTabWindow {
                cg_window_id: 20,
                fingerprint: fp(),
                title: "Tab 2".to_owned(),
            }],
            &mut mb,
            |h| unsub.push(h),
            |h| sub.push(h),
        );
        assert_eq!(
            outcome,
            Some(NativeTabRemapOutcome {
                old_handle: PlatformWindowHandle(10),
                new_handle: PlatformWindowHandle(20),
                new_title: "Tab 2".to_owned(),
                interrupted_in_flight_set_frame: true,
            })
        );
        assert_eq!(unsub, vec![PlatformWindowHandle(10)]);
        assert_eq!(sub, vec![PlatformWindowHandle(20)]);
    }
}
