//! macOS idempotent read-before-restore crash-recovery planner (`TDD.md §10.2`, `H8`).
//!
//! Guarantees that crash recovery (`--recover-only` or clean shutdown restore):
//! - Never touches recycled PIDs (`entry.process_start_time != 0 && live == Some(expected)`)
//! - Never clobbers visible windows already onscreen (including small `< 40px` windows and
//!   windows legitimately straddling two displays)
//! - Never panics on `i32` area overflow, smaller replacement monitors, or empty monitor lists
//! - Clamps restored sizes BEFORE origins onto the best matching persisted `visible_rect`
//!   (applying `top += 40` notch/menubar inset strictly when falling back to raw display bounds).

use aero_platform::{Point, RecoveryEntry, Rect};

#[cfg(any(target_os = "macos", test))]
pub(crate) fn can_position_fitted(
    live: Rect,
    target: Rect,
    monitors: &[MacOsRecoveryMonitor],
) -> bool {
    monitors.iter().any(|m| m.rect.contains_rect(target))
        && !is_comfortably_visible_on_monitors(live, monitors)
}

/// Move a reduced tile onto its original display before expanding. Growing
/// it on a shorter display first can leave a visible but truncated window.
#[derive(Clone, Copy)]
pub(crate) struct FittedRestore {
    handle: aero_platform::PlatformWindowHandle,
    moved: Rect,
    target: Rect,
}

impl FittedRestore {
    pub(crate) fn position(
        ops: &mut impl crate::eui::AxFrameOps,
        entry: &RecoveryEntry,
        live: Rect,
        target: Rect,
        current: impl Fn() -> bool,
    ) -> Option<Self> {
        let handle = entry.handle;
        let moved = Rect::new(target.x, target.y, live.width, live.height);
        if !current() || ops.get_window_frame(handle).value != Ok(live) || !current() {
            return None;
        }
        ops.set_window_position(handle, Point::new(target.x, target.y))
            .value
            .ok()?;
        if !current() {
            return None;
        }
        let at = ops.get_window_frame(handle).value.ok()?;
        if at != moved && at != target {
            return None;
        }
        Some(Self {
            handle,
            moved: at,
            target,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn target(&self) -> Rect {
        self.target
    }

    pub(crate) fn expand(
        &self,
        ops: &mut impl crate::eui::AxFrameOps,
        current: impl Fn() -> bool,
    ) -> bool {
        if !current() {
            return false;
        }
        let frame = ops.get_window_frame(self.handle).value;
        if !current() {
            return false;
        }
        if frame == Ok(self.target) {
            return true;
        }
        if frame != Ok(self.moved) {
            return false;
        }
        ops.set_window_size(
            self.handle,
            aero_platform::Size::new(self.target.width, self.target.height),
        )
        .value
        .is_ok()
            && current()
            && ops.get_window_frame(self.handle).value == Ok(self.target)
            && current()
    }
}

pub(crate) fn is_fitted_restore(entry: &RecoveryEntry, live: Rect, target: Rect) -> bool {
    entry.hide_method == aero_platform::HideMethod::CornerPark
        && entry.parked_size == Some(aero_platform::Size::new(live.width, live.height))
        && entry.parked_corner_pos == Some(Point::new(live.x, live.y))
        && target == entry.restore_rect
        && live.width > 0
        && live.height > 0
        && live.width <= target.width
        && live.height <= target.height
        && (live.width < target.width || live.height < target.height)
}

/// AX may acknowledge a write while the actual position remains at the anchor.
pub(crate) fn verified_restore(
    result: &crate::eui::AxGeometryExecOutcome,
    entry: &RecoveryEntry,
    live_start: Option<u64>,
    monitors: &[MacOsRecoveryMonitor],
) -> bool {
    use aero_platform::ApplyOutcome;
    let crate::eui::AxGeometryExecOutcome::Apply(
        ApplyOutcome::Applied { observed_rect, .. } | ApplyOutcome::Clamped { observed_rect, .. },
    ) = result
    else {
        return false;
    };
    decide_macos_recovery_action(entry, live_start, *observed_rect, monitors)
        == MacOsRecoveryDecision::SkipAlreadyVisible
}

/// Notch + menu bar top inset (`40 pt`) applied strictly when falling back to raw `CGDisplayBounds`
/// without a persisted `visible_rect` (`TDD.md §10.2`, `H8`).
pub const FALLBACK_MENUBAR_NOTCH_INSET: i32 = 40;

/// Tolerance (`24 pt` Chebyshev) around `entry.parked_corner_pos` considered still corner-parked.
pub const PARKED_CORNER_PROXIMITY_PT: i32 = 24;

/// Minimum comfortably visible window edge (`40 pt`, bounded by actual window dimension for tiny
/// windows, `H8`).
pub const MIN_VISIBLE_EDGE_PT: i32 = 40;

/// Full 4-counter macOS recovery outcome matching `aero_ipc::RecoveryStatusReport` (`M4`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MacOsRecoveryOutcome {
    pub restored: usize,
    pub skipped_visible: usize,
    pub skipped_stale_pid: usize,
    pub failed: usize,
}

impl MacOsRecoveryOutcome {
    #[must_use]
    pub const fn all_restored(self) -> bool {
        self.failed == 0
    }

    #[must_use]
    pub const fn to_restore_summary(self) -> aero_platform::RestoreSummary {
        aero_platform::RestoreSummary {
            restored: self.restored,
            failed: self.failed,
        }
    }
}

/// Display rectangle available during macOS recovery (`TDD.md §10.2`, `H8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsRecoveryMonitor {
    pub display_id: String,
    pub rect: Rect,
    /// `true` for persisted WAL `visible_rect` (already excludes menu bar/Dock); `false` for raw
    /// `CGDisplayBounds` fallback where [`FALLBACK_MENUBAR_NOTCH_INSET`] must be subtracted.
    pub is_visible_work_area: bool,
}

impl MacOsRecoveryMonitor {
    #[must_use]
    pub fn usable_work_area(&self) -> Rect {
        if self.is_visible_work_area {
            self.rect
        } else {
            let inset = FALLBACK_MENUBAR_NOTCH_INSET.min(self.rect.height.saturating_sub(1).max(0));
            Rect::new(
                self.rect.x,
                self.rect.y.saturating_add(inset),
                self.rect.width,
                self.rect.height.saturating_sub(inset),
            )
        }
    }
}

/// Deterministic decision produced by [`decide_macos_recovery_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsRecoveryDecision {
    /// Entry PID is dead, recycled, or lacks a verifiable `process_start_time`.
    SkipStaleProcess,
    /// Window is already comfortably visible onscreen (and not parked in its corner).
    SkipAlreadyVisible,
    /// Window is parked or offscreen and must be restored to this clamped onscreen rect.
    RestoreTo(Rect),
}

/// Non-privileged CoreGraphics window snapshot used strictly as a read-only recovery fallback
/// when `AXWindows` omits a window or returns an error (`TDD.md §7.3.1, §10.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgRecoveryWindow {
    pub pid: u32,
    pub frame: Rect,
    pub is_onscreen: bool,
}

/// Deterministic fallback decision when `AXWindows` does not expose a tracked WAL entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgFallbackDecision {
    /// Confirmed absent from a complete `CGWindowListOption::OptionAll` inventory.
    Absent,
    /// Window ID is now owned by a different PID or the process start time no longer matches.
    StaleProcessOrOwner,
    /// Window is already comfortably visible at a non-parked frame (not stranded).
    AlreadyVisible,
    /// Window may still be parked/minimized or inventory is incomplete — fail closed.
    Failed,
}

/// Evaluates whether a WAL entry omitted by `AXWindows` is genuinely stranded or already
/// resolved (closed, recycled, or comfortably visible onscreen) using `CoreGraphics` metadata.
#[must_use]
pub fn decide_cg_fallback_recovery(
    entry: &RecoveryEntry,
    live_process_start_time_us: Option<u64>,
    cg_window: Option<CgRecoveryWindow>,
    snapshot_complete: bool,
    monitors: &[MacOsRecoveryMonitor],
) -> CgFallbackDecision {
    if entry.process_start_time == 0 {
        return CgFallbackDecision::Failed;
    }
    if live_process_start_time_us != Some(entry.process_start_time) {
        return CgFallbackDecision::StaleProcessOrOwner;
    }
    let Some(cg) = cg_window else {
        return if snapshot_complete {
            CgFallbackDecision::Absent
        } else {
            CgFallbackDecision::Failed
        };
    };
    if cg.pid != entry.pid {
        return CgFallbackDecision::StaleProcessOrOwner;
    }
    match entry.hide_method {
        aero_platform::HideMethod::CornerPark => {
            if decide_macos_recovery_action(entry, live_process_start_time_us, cg.frame, monitors)
                == MacOsRecoveryDecision::SkipAlreadyVisible
            {
                CgFallbackDecision::AlreadyVisible
            } else {
                CgFallbackDecision::Failed
            }
        }
        aero_platform::HideMethod::MacMinimized | aero_platform::HideMethod::MacMinimizePending => {
            if cg.is_onscreen
                && decide_macos_recovery_action(
                    entry,
                    live_process_start_time_us,
                    cg.frame,
                    monitors,
                ) == MacOsRecoveryDecision::SkipAlreadyVisible
            {
                CgFallbackDecision::AlreadyVisible
            } else {
                CgFallbackDecision::Failed
            }
        }
        aero_platform::HideMethod::X11Unmap
        | aero_platform::HideMethod::X11UnmapMarked(_)
        | aero_platform::HideMethod::Win32Cloak
        | aero_platform::HideMethod::WaylandMinimize => CgFallbackDecision::Failed,
    }
}

/// Error returned when macOS WAL recovery has hidden entries to restore but Accessibility trust
/// (`kTCCServiceAccessibility`) is not granted (`TDD.md §7.3.4`, `H4`).
pub const ACCESSIBILITY_RECOVERY_DENIED_MSG: &str = "macOS Accessibility permission (kTCCServiceAccessibility) is not granted for this binary; preserving recovery.json";

/// Pure OS-boundary-injectable gating for macOS WAL recovery (`TDD.md §10.2`, `H4`).
///
/// Short-circuits empty `entries` before querying Accessibility trust so an empty WAL (zero
/// tracked hidden windows) is consumed cleanly without touching OS APIs, matching Linux X11
/// recovery. Any non-empty `entries` slice requires Accessibility trust and fails closed without
/// invoking `recover`, preserving `recovery.json` untouched.
pub fn recover_macos_windows_from_wal_with(
    entries: &[RecoveryEntry],
    is_trusted: impl FnOnce() -> bool,
    recover: impl FnOnce(&[RecoveryEntry]) -> MacOsRecoveryOutcome,
) -> Result<MacOsRecoveryOutcome, String> {
    if entries.is_empty() {
        return Ok(MacOsRecoveryOutcome::default());
    }
    if !is_trusted() {
        return Err(ACCESSIBILITY_RECOVERY_DENIED_MSG.to_owned());
    }
    Ok(recover(entries))
}

/// Evaluates idempotent read-before-restore for one macOS WAL [`RecoveryEntry`] (`H8`).
#[must_use]
pub fn decide_macos_recovery_action(
    entry: &RecoveryEntry,
    live_process_start_time_us: Option<u64>,
    live_frame: Rect,
    monitors: &[MacOsRecoveryMonitor],
) -> MacOsRecoveryDecision {
    // 1. Strict anti-PID-recycling check (`H8`).
    if entry.process_start_time == 0 || live_process_start_time_us != Some(entry.process_start_time)
    {
        return MacOsRecoveryDecision::SkipStaleProcess;
    }

    // 2. Check whether the live window is actually parked or stranded offscreen.
    let near_parked = entry
        .parked_corner_pos
        .is_some_and(|park| is_near_point(Point::new(live_frame.x, live_frame.y), park));

    if (!near_parked || entry.parked_size.is_some())
        && is_comfortably_visible_on_monitors(live_frame, monitors)
    {
        return MacOsRecoveryDecision::SkipAlreadyVisible;
    }

    // 3. Clamp `restore_rect` safely onto the best onscreen work area (size BEFORE origin!).
    let target = clamp_restore_rect_to_monitors(entry.restore_rect, monitors);
    MacOsRecoveryDecision::RestoreTo(target)
}

fn is_near_point(a: Point, b: Point) -> bool {
    let dx = (i64::from(a.x) - i64::from(b.x)).abs();
    let dy = (i64::from(a.y) - i64::from(b.y)).abs();
    dx <= i64::from(PARKED_CORNER_PROXIMITY_PT) && dy <= i64::from(PARKED_CORNER_PROXIMITY_PT)
}

/// Returns `true` iff `live_frame` has valid positive dimensions, `>= 50%` of its area visible
/// across the union of `monitors`, AND is not clipped below `min(40, dim)` along either axis (`H8`).
#[must_use]
pub fn is_comfortably_visible_on_monitors(
    live_frame: Rect,
    monitors: &[MacOsRecoveryMonitor],
) -> bool {
    if live_frame.width <= 0 || live_frame.height <= 0 || monitors.is_empty() {
        return false;
    }
    let total_area = u128::from(live_frame.width.unsigned_abs())
        .saturating_mul(u128::from(live_frame.height.unsigned_abs()));
    if total_area == 0 {
        return false;
    }

    let mut intersections: Vec<(i64, i64, i64, i64)> = Vec::new();
    let mut max_vis_w: i64 = 0;
    let mut max_vis_h: i64 = 0;

    for mon in monitors {
        let work = mon.usable_work_area();
        if let Some(ir @ (x1, y1, x2, y2)) = rect_intersection_bounds(live_frame, work) {
            let iw = x2 - x1;
            let ih = y2 - y1;
            max_vis_w = max_vis_w.max(iw);
            max_vis_h = max_vis_h.max(ih);
            intersections.push(ir);
        }
    }

    let visible_union_area = union_area_i64_rects(&intersections).min(total_area);
    let min_req_w = i64::from(live_frame.width.min(MIN_VISIBLE_EDGE_PT));
    let min_req_h = i64::from(live_frame.height.min(MIN_VISIBLE_EDGE_PT));

    visible_union_area.saturating_mul(2) >= total_area
        && max_vis_w >= min_req_w
        && max_vis_h >= min_req_h
}

/// Clamps `restore_rect` onto the best matching monitor's usable work area (`H8`).
///
/// Selection precedence: maximum overlap area -> minimum squared center distance -> first monitor.
/// Dimensions are clamped BEFORE coordinates so `clamp(min, max)` can never panic even when a
/// large external monitor was unplugged!
#[must_use]
pub fn clamp_restore_rect_to_monitors(
    restore_rect: Rect,
    monitors: &[MacOsRecoveryMonitor],
) -> Rect {
    let Some(best_mon) = pick_best_monitor(restore_rect, monitors) else {
        return restore_rect;
    };
    let work = best_mon.usable_work_area();
    if work.width <= 0 || work.height <= 0 {
        return restore_rect;
    }

    let clamped_w = restore_rect.width.max(1).min(work.width);
    let clamped_h = restore_rect.height.max(1).min(work.height);

    let max_x = work.right().saturating_sub(clamped_w).max(work.x);
    let max_y = work.bottom().saturating_sub(clamped_h).max(work.y);

    let clamped_x = restore_rect.x.clamp(work.x, max_x);
    let clamped_y = restore_rect.y.clamp(work.y, max_y);

    Rect::new(clamped_x, clamped_y, clamped_w, clamped_h)
}

fn pick_best_monitor(
    restore_rect: Rect,
    monitors: &[MacOsRecoveryMonitor],
) -> Option<&MacOsRecoveryMonitor> {
    if monitors.is_empty() {
        return None;
    }
    let mut best_overlap_mon: Option<&MacOsRecoveryMonitor> = None;
    let mut best_overlap_area: u128 = 0;

    for mon in monitors {
        let work = mon.usable_work_area();
        let (iw, ih) = rect_intersection_dims(restore_rect, work);
        if iw > 0 && ih > 0 {
            let area = u128::from(iw.unsigned_abs()).saturating_mul(u128::from(ih.unsigned_abs()));
            if area > best_overlap_area {
                best_overlap_area = area;
                best_overlap_mon = Some(mon);
            }
        }
    }
    if best_overlap_mon.is_some() {
        return best_overlap_mon;
    }

    let rc = restore_rect.center();
    monitors
        .iter()
        .filter(|mon| {
            let work = mon.usable_work_area();
            work.width > 0 && work.height > 0
        })
        .min_by_key(|mon| {
            let mc = mon.usable_work_area().center();
            let dx = i128::from(rc.x) - i128::from(mc.x);
            let dy = i128::from(rc.y) - i128::from(mc.y);
            dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
        })
}

fn rect_intersection_bounds(a: Rect, b: Rect) -> Option<(i64, i64, i64, i64)> {
    if a.width <= 0 || a.height <= 0 || b.width <= 0 || b.height <= 0 {
        return None;
    }
    let ax1 = i64::from(a.x);
    let ay1 = i64::from(a.y);
    let ax2 = ax1 + i64::from(a.width);
    let ay2 = ay1 + i64::from(a.height);

    let bx1 = i64::from(b.x);
    let by1 = i64::from(b.y);
    let bx2 = bx1 + i64::from(b.width);
    let by2 = by1 + i64::from(b.height);

    let x1 = ax1.max(bx1);
    let y1 = ay1.max(by1);
    let x2 = ax2.min(bx2);
    let y2 = ay2.min(by2);
    (x2 > x1 && y2 > y1).then_some((x1, y1, x2, y2))
}

fn rect_intersection_dims(a: Rect, b: Rect) -> (i64, i64) {
    rect_intersection_bounds(a, b).map_or((0, 0), |(x1, y1, x2, y2)| (x2 - x1, y2 - y1))
}

/// Computes exact union area of axis-aligned rectangles via X-coordinate sweep so mirrored or
/// overlapping displays can never double-count visible area (`M4`).
fn union_area_i64_rects(rects: &[(i64, i64, i64, i64)]) -> u128 {
    if rects.is_empty() {
        return 0;
    }
    let mut xs: Vec<i64> = Vec::with_capacity(rects.len() * 2);
    for &(x1, _, x2, _) in rects {
        xs.push(x1);
        xs.push(x2);
    }
    xs.sort_unstable();
    xs.dedup();

    let mut total: u128 = 0;
    let mut y_spans: Vec<(i64, i64)> = Vec::new();
    for pair in xs.windows(2) {
        let (xa, xb) = (pair[0], pair[1]);
        if xb <= xa {
            continue;
        }
        y_spans.clear();
        for &(x1, y1, x2, y2) in rects {
            if x1 <= xa && x2 >= xb {
                y_spans.push((y1, y2));
            }
        }
        if y_spans.is_empty() {
            continue;
        }
        y_spans.sort_unstable();
        let mut cur_y1 = y_spans[0].0;
        let mut cur_y2 = y_spans[0].1;
        let mut covered_y: u128 = 0;
        for &(y1, y2) in &y_spans[1..] {
            if y1 <= cur_y2 {
                cur_y2 = cur_y2.max(y2);
            } else {
                covered_y = covered_y.saturating_add(u128::from((cur_y2 - cur_y1).unsigned_abs()));
                cur_y1 = y1;
                cur_y2 = y2;
            }
        }
        covered_y = covered_y.saturating_add(u128::from((cur_y2 - cur_y1).unsigned_abs()));
        total =
            total.saturating_add(u128::from((xb - xa).unsigned_abs()).saturating_mul(covered_y));
    }
    total
}

#[cfg(test)]
mod tests {
    use aero_platform::{HideMethod, PlatformWindowHandle};

    use super::*;

    fn sample_entry(restore: Rect, parked: Option<Point>, start_time: u64) -> RecoveryEntry {
        RecoveryEntry {
            handle: PlatformWindowHandle(42),
            pid: 900,
            process_start_time: start_time,
            restore_rect: restore,
            parked_corner_pos: parked,
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        }
    }

    #[test]
    fn fitted_restore_rechecks_display_loss_and_newly_covered_anchor() {
        let live = Rect::new(-1199, 950, 1200, 800);
        let target = Rect::new(3440, -99, 1424, 2513);
        let panel = |rect| MacOsRecoveryMonitor {
            display_id: "cg".into(),
            rect,
            is_visible_work_area: false,
        };
        let source = panel(Rect::new(3432, -137, 1440, 2560));
        let laptop = panel(Rect::new(0, 0, 1512, 982));
        let covered = panel(Rect::new(-1440, 900, 1440, 1080));
        assert!(can_position_fitted(
            live,
            target,
            &[laptop.clone(), source.clone()]
        ));
        assert!(!can_position_fitted(live, target, &[laptop]));
        assert!(!can_position_fitted(live, target, &[source, covered]));
    }

    #[test]
    fn fitted_park_crash_preserves_visible_intermediate_but_restores_hidden_tile() {
        let monitors = [
            MacOsRecoveryMonitor {
                display_id: "external".into(),
                rect: Rect::new(1512, 30, 1920, 1050),
                is_visible_work_area: true,
            },
            MacOsRecoveryMonitor {
                display_id: "laptop".into(),
                rect: Rect::new(0, 33, 1512, 949),
                is_visible_work_area: true,
            },
        ];
        let original = Rect::new(1520, 38, 1904, 1033);
        let entry = sample_entry(original, Some(Point::new(-1199, 950)), 123);
        let decide = |frame| decide_macos_recovery_action(&entry, Some(123), frame, &monitors);
        assert_eq!(
            decide(Rect::new(1520, 38, 1200, 800)),
            MacOsRecoveryDecision::SkipAlreadyVisible
        );
        assert_eq!(
            decide(Rect::new(-1199, 950, 1200, 800)),
            MacOsRecoveryDecision::RestoreTo(original)
        );
    }

    #[test]
    fn recovery_rejects_recycled_or_unverified_pid() {
        let mon = MacOsRecoveryMonitor {
            display_id: "m1".to_owned(),
            rect: Rect::new(0, 25, 1920, 1055),
            is_visible_work_area: true,
        };
        let entry = sample_entry(
            Rect::new(100, 100, 800, 600),
            Some(Point::new(1919, 1079)),
            123_456,
        );
        assert_eq!(
            decide_macos_recovery_action(
                &entry,
                Some(999_999),
                Rect::new(1919, 1079, 800, 600),
                std::slice::from_ref(&mon)
            ),
            MacOsRecoveryDecision::SkipStaleProcess
        );
        assert_eq!(
            decide_macos_recovery_action(
                &entry,
                None,
                Rect::new(1919, 1079, 800, 600),
                std::slice::from_ref(&mon)
            ),
            MacOsRecoveryDecision::SkipStaleProcess
        );
        // Zero process_start_time in entry is unverified -> skip.
        let unverified = sample_entry(Rect::new(100, 100, 800, 600), None, 0);
        assert_eq!(
            decide_macos_recovery_action(
                &unverified,
                Some(0),
                Rect::new(1919, 1079, 800, 600),
                &[mon]
            ),
            MacOsRecoveryDecision::SkipStaleProcess
        );
    }

    #[test]
    fn recovery_preserves_small_visible_windows_and_straddling_windows_without_clobber() {
        let m1 = MacOsRecoveryMonitor {
            display_id: "m1".to_owned(),
            rect: Rect::new(0, 25, 1920, 1055),
            is_visible_work_area: true,
        };
        let m2 = MacOsRecoveryMonitor {
            display_id: "m2".to_owned(),
            rect: Rect::new(1920, 25, 1920, 1055),
            is_visible_work_area: true,
        };
        let entry = sample_entry(
            Rect::new(100, 100, 800, 600),
            Some(Point::new(1919, 1079)),
            555,
        );

        // Legitimate tiny 36x36 utility window 100% onscreen MUST NOT be clobbered (`H8`)!
        assert_eq!(
            decide_macos_recovery_action(
                &entry,
                Some(555),
                Rect::new(500, 500, 36, 36),
                std::slice::from_ref(&m1)
            ),
            MacOsRecoveryDecision::SkipAlreadyVisible
        );

        // Window straddling two displays (40% on m1 + 40% on m2 = 80% visible) MUST NOT be clobbered!
        assert_eq!(
            decide_macos_recovery_action(
                &entry,
                Some(555),
                Rect::new(1520, 200, 1000, 600),
                &[m1.clone(), m2],
            ),
            MacOsRecoveryDecision::SkipAlreadyVisible
        );

        // Window still sitting near parked corner IS restored!
        assert_eq!(
            decide_macos_recovery_action(&entry, Some(555), Rect::new(1915, 1075, 800, 600), &[m1]),
            MacOsRecoveryDecision::RestoreTo(Rect::new(100, 100, 800, 600))
        );
    }

    #[test]
    fn recovery_clamps_oversized_restore_rect_onto_smaller_fallback_display_without_panic() {
        // Huge external 2560x1440 window restored after unplugging onto a 1280x800 raw CGDisplayBounds
        // (top += 40 inset -> usable work area (0, 40, 1280, 760)).
        let raw_laptop = MacOsRecoveryMonitor {
            display_id: "laptop".to_owned(),
            rect: Rect::new(0, 0, 1280, 800),
            is_visible_work_area: false,
        };
        let entry = sample_entry(
            Rect::new(2600, 0, 2000, 1200),
            Some(Point::new(4500, 1400)),
            777,
        );
        let decision = decide_macos_recovery_action(
            &entry,
            Some(777),
            Rect::new(4500, 1400, 2000, 1200),
            &[raw_laptop],
        );
        assert_eq!(
            decision,
            MacOsRecoveryDecision::RestoreTo(Rect::new(0, 40, 1280, 760))
        );

        // Huge i32 dimensions never overflow area math, and empty monitor slice never panics.
        let huge = sample_entry(Rect::new(0, 0, 100_000, 100_000), None, 777);
        assert_eq!(
            decide_macos_recovery_action(&huge, Some(777), Rect::new(0, 0, 100_000, 100_000), &[]),
            MacOsRecoveryDecision::RestoreTo(Rect::new(0, 0, 100_000, 100_000))
        );
    }

    #[test]
    fn recovery_does_not_double_count_mirrored_displays_and_skips_zero_sized_monitors() {
        let m1 = MacOsRecoveryMonitor {
            display_id: "m1".to_owned(),
            rect: Rect::new(0, 25, 1920, 1055),
            is_visible_work_area: true,
        };
        let m2_mirrored = MacOsRecoveryMonitor {
            display_id: "m2".to_owned(),
            rect: Rect::new(0, 25, 1920, 1055),
            is_visible_work_area: true,
        };
        let entry = sample_entry(Rect::new(100, 100, 800, 600), None, 888);

        // Only 25% of an 800x600 window is visible on the mirrored pair -> MUST restore, never
        // double-count 25% + 25% = 50% (`M4`)!
        assert_eq!(
            decide_macos_recovery_action(
                &entry,
                Some(888),
                Rect::new(1720, 200, 800, 600),
                &[m1.clone(), m2_mirrored]
            ),
            MacOsRecoveryDecision::RestoreTo(Rect::new(100, 100, 800, 600))
        );

        // Degenerate 0x0 monitor closer to restore_rect center must be skipped in favor of real display (`M4`).
        let zero_mon = MacOsRecoveryMonitor {
            display_id: "ghost".to_owned(),
            rect: Rect::new(4000, 4000, 0, 0),
            is_visible_work_area: true,
        };
        assert_eq!(
            clamp_restore_rect_to_monitors(Rect::new(3900, 3900, 800, 600), &[zero_mon, m1]),
            Rect::new(1120, 480, 800, 600)
        );
    }

    #[test]
    fn wal_recovery_gating_short_circuits_empty_and_fails_closed_when_untrusted() {
        // 1. Empty WAL returns Ok(default) without querying Accessibility or invoking OS recovery.
        let mut trusted_called = false;
        let mut recover_called = false;
        let empty_res = recover_macos_windows_from_wal_with(
            &[],
            || {
                trusted_called = true;
                false
            },
            |_| {
                recover_called = true;
                MacOsRecoveryOutcome {
                    restored: 99,
                    ..MacOsRecoveryOutcome::default()
                }
            },
        );
        assert_eq!(empty_res, Ok(MacOsRecoveryOutcome::default()));
        assert!(!trusted_called, "empty WAL must not require TCC trust");
        assert!(!recover_called, "empty WAL must not invoke OS recovery");

        // 2. Non-empty WAL with untrusted process fails closed (H4) without invoking OS recovery.
        let entry = sample_entry(
            Rect::new(100, 100, 800, 600),
            Some(Point::new(1919, 1079)),
            42,
        );
        let mut denied_trusted_called = false;
        let mut denied_recover_called = false;
        let denied_res = recover_macos_windows_from_wal_with(
            std::slice::from_ref(&entry),
            || {
                denied_trusted_called = true;
                false
            },
            |_| {
                denied_recover_called = true;
                MacOsRecoveryOutcome::default()
            },
        );
        assert_eq!(
            denied_res,
            Err(ACCESSIBILITY_RECOVERY_DENIED_MSG.to_owned())
        );
        assert!(denied_trusted_called);
        assert!(
            !denied_recover_called,
            "untrusted non-empty WAL must fail closed and preserve recovery.json"
        );

        // 3. Non-empty WAL with trusted process delegates to OS recovery and propagates outcome.
        let expected = MacOsRecoveryOutcome {
            restored: 1,
            skipped_visible: 0,
            skipped_stale_pid: 0,
            failed: 0,
        };
        let mut seen_len = 0usize;
        let ok_res = recover_macos_windows_from_wal_with(
            std::slice::from_ref(&entry),
            || true,
            |slice| {
                seen_len = slice.len();
                expected
            },
        );
        assert_eq!(ok_res, Ok(expected));
        assert_eq!(seen_len, 1);
    }

    #[test]
    fn cg_fallback_recovery_handles_visible_absent_and_recycled_windows() {
        let mon = MacOsRecoveryMonitor {
            display_id: "cg-display-1".to_owned(),
            rect: Rect::new(0, 39, 1800, 1130),
            is_visible_work_area: true,
        };
        let entry = sample_entry(
            Rect::new(500, 96, 800, 786),
            Some(Point::new(1799, 1137)),
            1_798_219_014_631_023,
        );

        // Regression for Raycast wid=1473: omitted from AXWindows, but CGWindowListOption::OptionAll
        // confirms it is already comfortably visible at its restore rect.
        assert_eq!(
            decide_cg_fallback_recovery(
                &entry,
                Some(entry.process_start_time),
                Some(CgRecoveryWindow {
                    pid: entry.pid,
                    frame: Rect::new(500, 96, 800, 786),
                    is_onscreen: true,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::AlreadyVisible
        );

        // Absent from complete vs incomplete snapshot.
        assert_eq!(
            decide_cg_fallback_recovery(
                &entry,
                Some(entry.process_start_time),
                None,
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::Absent
        );
        assert_eq!(
            decide_cg_fallback_recovery(
                &entry,
                Some(entry.process_start_time),
                None,
                false,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::Failed
        );

        // Recycled window ID owned by another PID or changed process start time.
        assert_eq!(
            decide_cg_fallback_recovery(
                &entry,
                Some(entry.process_start_time),
                Some(CgRecoveryWindow {
                    pid: entry.pid + 1,
                    frame: Rect::new(1799, 1137, 800, 786),
                    is_onscreen: true,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::StaleProcessOrOwner
        );
        assert_eq!(
            decide_cg_fallback_recovery(
                &entry,
                Some(entry.process_start_time + 1),
                Some(CgRecoveryWindow {
                    pid: entry.pid,
                    frame: Rect::new(1799, 1137, 800, 786),
                    is_onscreen: true,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::StaleProcessOrOwner
        );
    }

    #[test]
    fn cg_fallback_recovery_fails_closed_for_parked_minimized_and_non_macos_entries() {
        let mon = MacOsRecoveryMonitor {
            display_id: "cg-display-1".to_owned(),
            rect: Rect::new(0, 39, 1800, 1130),
            is_visible_work_area: true,
        };
        let entry = sample_entry(
            Rect::new(500, 96, 800, 786),
            Some(Point::new(1799, 1137)),
            1_798_219_014_631_023,
        );

        // Still parked at the corner -> must fail closed.
        assert_eq!(
            decide_cg_fallback_recovery(
                &entry,
                Some(entry.process_start_time),
                Some(CgRecoveryWindow {
                    pid: entry.pid,
                    frame: Rect::new(1799, 1137, 800, 786),
                    is_onscreen: true,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::Failed
        );

        // Minimized entry requires is_onscreen == true AND comfortably visible.
        let mut minimized = entry.clone();
        minimized.hide_method = aero_platform::HideMethod::MacMinimized;
        assert_eq!(
            decide_cg_fallback_recovery(
                &minimized,
                Some(minimized.process_start_time),
                Some(CgRecoveryWindow {
                    pid: minimized.pid,
                    frame: Rect::new(500, 96, 800, 786),
                    is_onscreen: false,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::Failed
        );
        assert_eq!(
            decide_cg_fallback_recovery(
                &minimized,
                Some(minimized.process_start_time),
                Some(CgRecoveryWindow {
                    pid: minimized.pid,
                    frame: Rect::new(500, 96, 800, 786),
                    is_onscreen: true,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::AlreadyVisible
        );

        // Non-macOS hide method fails closed.
        let mut non_macos = entry.clone();
        non_macos.hide_method = aero_platform::HideMethod::X11Unmap;
        assert_eq!(
            decide_cg_fallback_recovery(
                &non_macos,
                Some(non_macos.process_start_time),
                Some(CgRecoveryWindow {
                    pid: non_macos.pid,
                    frame: Rect::new(500, 96, 800, 786),
                    is_onscreen: true,
                }),
                true,
                std::slice::from_ref(&mon),
            ),
            CgFallbackDecision::Failed
        );

        // Missing process_start_time (0) fails closed rather than silently skipping as stale.
        let mut zero_start = entry;
        zero_start.process_start_time = 0;
        assert_eq!(
            decide_cg_fallback_recovery(&zero_start, None, None, true, std::slice::from_ref(&mon),),
            CgFallbackDecision::Failed
        );
    }
}
