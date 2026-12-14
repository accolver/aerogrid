//! Per-PID `experimental-native-tabs` uncoalesced remap coordinator (`TDD.md §7.3.2`, `H5`).
//!
//! Strictly gated on the startup-frozen `experimental_native_tabs` flag. When a native tab swap
//! replaces one `CGWindowID` with another sharing an identical [`AxNativeTabGroupFingerprint`],
//! unsubscribes the old element, subscribes the new element, transfers queued [`WorkerMailbox`]
//! operations, and reports title updates without false `WindowGone` eviction.

use std::collections::BTreeMap;

use aero_classify::macos::{AxNativeTabGroupFingerprint, match_native_tab_remap};
use aero_platform::{PlatformWindowHandle, Rect};

use crate::mailbox::WorkerMailbox;

/// Maximum frame delta (position/size in logical points) between two tabs sharing one `NSWindow` (`M2`).
const NATIVE_TAB_FRAME_TOLERANCE_PX: i32 = 8;

/// Snapshot of a single live AX window belonging to a PID during `kAXMainWindowChangedNotification`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedTabWindow {
    pub cg_window_id: u32,
    pub fingerprint: AxNativeTabGroupFingerprint,
    pub title: String,
    /// Optional window frame used to corroborate that `old_wid` and `new_wid` occupy the same
    /// macOS tabbed `NSWindow` rather than an unrelated close+open (`M2`).
    pub frame: Option<Rect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedTabWindow {
    fingerprint: AxNativeTabGroupFingerprint,
    frame: Option<Rect>,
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
                frame: win.frame,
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

    /// Updates the tracked frame after tiling, moving, or resizing so subsequent native-tab
    /// switches compare against the window's live tiled frame rather than its launch frame (`#2`).
    pub fn update_frame(&mut self, cg_window_id: u32, frame: Rect) {
        if let Some(entry) = self.tracked.get_mut(&cg_window_id) {
            entry.frame = Some(frame);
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
        unsubscribe_old: impl FnMut(PlatformWindowHandle),
        subscribe_new: impl FnMut(PlatformWindowHandle),
    ) -> Option<NativeTabRemapOutcome> {
        self.reconcile_main_window_changed_corroborated(
            curr_windows,
            None,
            mailbox,
            unsubscribe_old,
            subscribe_new,
        )
    }

    /// Corroborated native-tab diff (`M2`): when `active_main_wid` is known, requires `new_wid ==
    /// active_main_wid`, and when both previous & new frames are known, requires they occupy the
    /// same `NSWindow` frame within [`NATIVE_TAB_FRAME_TOLERANCE_PX`].
    pub fn reconcile_main_window_changed_corroborated(
        &mut self,
        curr_windows: &[ObservedTabWindow],
        active_main_wid: Option<u32>,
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
        if let Some(main_wid) = active_main_wid {
            if new_wid != main_wid {
                return None;
            }
        }
        let new_obs = curr_windows.iter().find(|w| w.cg_window_id == new_wid)?;
        if let (Some(prev_rect), Some(new_rect)) = (
            self.tracked.get(&old_wid).and_then(|t| t.frame),
            new_obs.frame,
        ) {
            let tol = NATIVE_TAB_FRAME_TOLERANCE_PX;
            if prev_rect.x.saturating_sub(new_rect.x).abs() > tol
                || prev_rect.y.saturating_sub(new_rect.y).abs() > tol
                || prev_rect.width.saturating_sub(new_rect.width).abs() > tol
                || prev_rect.height.saturating_sub(new_rect.height).abs() > tol
            {
                return None;
            }
        }
        let prev_entry = self.tracked.remove(&old_wid)?;

        let old_handle = PlatformWindowHandle(u64::from(old_wid));
        let new_handle = PlatformWindowHandle(u64::from(new_wid));

        unsubscribe_old(old_handle);
        subscribe_new(new_handle);
        mailbox.remap_handle(old_handle, new_handle);

        self.tracked.insert(
            new_wid,
            TrackedTabWindow {
                fingerprint: new_obs.fingerprint.clone(),
                frame: new_obs.frame.or(prev_entry.frame),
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
            frame: Some(Rect::new(0, 25, 800, 600)),
        });
        let mut mb = WorkerMailbox::new();
        assert!(
            disabled
                .reconcile_main_window_changed(
                    &[ObservedTabWindow {
                        cg_window_id: 20,
                        fingerprint: fp(),
                        title: "Tab 2".to_owned(),
                        frame: Some(Rect::new(0, 25, 800, 600)),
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
            frame: Some(Rect::new(0, 25, 800, 600)),
        });
        enabled.set_in_flight_set_frame(10, true);

        // Unrelated close+open at a different frame MUST NOT be misclassified as a tab swap (`M2`).
        assert!(
            enabled
                .reconcile_main_window_changed_corroborated(
                    &[ObservedTabWindow {
                        cg_window_id: 99,
                        fingerprint: fp(),
                        title: "Other Window".to_owned(),
                        frame: Some(Rect::new(500, 300, 400, 400)),
                    }],
                    Some(99),
                    &mut mb,
                    |_| {},
                    |_| {},
                )
                .is_none(),
            "disjoint frame close+open MUST NOT remap as native tab (`M2`)"
        );

        let mut unsub = Vec::new();
        let mut sub = Vec::new();
        let outcome = enabled.reconcile_main_window_changed_corroborated(
            &[ObservedTabWindow {
                cg_window_id: 20,
                fingerprint: fp(),
                title: "Tab 2".to_owned(),
                frame: Some(Rect::new(0, 25, 800, 600)),
            }],
            Some(20),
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
