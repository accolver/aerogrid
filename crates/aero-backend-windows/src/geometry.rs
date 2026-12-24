//! Pure DPI, DWM shadow-inset, and cross-DPI two-pass move state logic (`TDD.md §9.3`).
//!
//! Zero `unsafe` and zero Win32 imports so this module compiles and unit-tests on every OS.

use aero_platform::Rect;

/// Cross-DPI two-pass settle deadline (600 ms, overrides the generic 500 ms deadline).
pub const CROSS_DPI_SETTLE_DEADLINE_US: u64 = 600_000;

/// Pass-1 fallback timeout before advancing to Pass 2 even if DPI has not changed (150 ms).
const PASS1_FALLBACK_US: u64 = 150_000;

/// Pass-2 verification timeout after Pass 2 is dispatched (350 ms).
const PASS2_VERIFY_US: u64 = 350_000;

/// Maximum DWM shadow thickness at 100% scale before multiplying by `scale_factor`.
const MAX_SHADOW_INSET_LOGICAL_PX: f64 = 24.0;

/// Auto-hide taskbar edge reserve at 100% scale before multiplying by `scale_factor`.
const AUTO_HIDE_TASKBAR_LOGICAL_PX: f64 = 2.0;

/// Invisible DWM drop-shadow borders between `GetWindowRect` and `DWMWA_EXTENDED_FRAME_BOUNDS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ShadowInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

fn sanitize_scale(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn ceil_positive_px(logical_px: f64, scale_factor: f64) -> i32 {
    let raw = (logical_px * sanitize_scale(scale_factor)).ceil();
    if !raw.is_finite() || raw <= 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        let max_f = f64::from(i32::MAX);
        if raw >= max_f { i32::MAX } else { raw as i32 }
    }
}

fn clamp_i64_to_i32(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

/// Clamps each edge of `insets` to `0..=ceil(24.0 * scale_factor)`.
#[must_use]
pub fn clamp_shadow_insets(insets: ShadowInsets, scale_factor: f64) -> ShadowInsets {
    let max_px = ceil_positive_px(MAX_SHADOW_INSET_LOGICAL_PX, scale_factor);
    ShadowInsets {
        left: insets.left.clamp(0, max_px),
        top: insets.top.clamp(0, max_px),
        right: insets.right.clamp(0, max_px),
        bottom: insets.bottom.clamp(0, max_px),
    }
}

/// Computes guarded DWM shadow insets from `window_rect` and `extended_frame_rect`.
///
/// Returns `None` if the window is minimized, maximized, hidden, DWM-cloaked, or has an empty
/// extended frame rectangle. Uses widened `i64` arithmetic and clamps each edge to
/// `0..=ceil(24.0 * scale_factor)`.
#[must_use]
pub fn compute_shadow_insets(
    window_rect: Rect,
    extended_frame_rect: Rect,
    is_iconic: bool,
    is_zoomed: bool,
    is_visible: bool,
    dwm_cloaked: u32,
    scale_factor: f64,
) -> Option<ShadowInsets> {
    if is_iconic
        || is_zoomed
        || !is_visible
        || dwm_cloaked != 0
        || extended_frame_rect.width <= 0
        || extended_frame_rect.height <= 0
    {
        return None;
    }

    let win_left = i64::from(window_rect.x);
    let win_top = i64::from(window_rect.y);
    let win_right = win_left + i64::from(window_rect.width);
    let win_bottom = win_top + i64::from(window_rect.height);

    let ext_left = i64::from(extended_frame_rect.x);
    let ext_top = i64::from(extended_frame_rect.y);
    let ext_right = ext_left + i64::from(extended_frame_rect.width);
    let ext_bottom = ext_top + i64::from(extended_frame_rect.height);

    let raw = ShadowInsets {
        left: clamp_i64_to_i32(ext_left - win_left),
        top: clamp_i64_to_i32(ext_top - win_top),
        right: clamp_i64_to_i32(win_right - ext_right),
        bottom: clamp_i64_to_i32(win_bottom - ext_bottom),
    };

    Some(clamp_shadow_insets(raw, scale_factor))
}

/// Returns the auto-hide taskbar edge inset in physical pixels: `ceil(2.0 * scale_factor)`.
///
/// Guards against `NaN`, infinity, and non-positive scale factors by falling back to `1.0`.
#[must_use]
pub fn auto_hide_taskbar_inset_px(scale_factor: f64) -> i32 {
    ceil_positive_px(AUTO_HIDE_TASKBAR_LOGICAL_PX, scale_factor)
}

/// Action emitted by [`CrossDpiMoveState::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossDpiAction {
    Wait,
    DispatchPass2,
    Complete,
    Cancelled,
    DeadlineExpired,
}

/// State machine encapsulating the Windows cross-DPI Pass 1 → Pass 2 move transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrossDpiMoveState {
    #[default]
    Idle,
    Pass1Pending {
        identity_gen: u64,
        plan_gen: u64,
        topology_epoch: u64,
        target_dpi: u32,
        dpi_aware: bool,
        target_rect: Rect,
        started_at_us: u64,
    },
    Pass2Verifying {
        identity_gen: u64,
        plan_gen: u64,
        topology_epoch: u64,
        target_dpi: u32,
        dpi_aware: bool,
        target_rect: Rect,
        started_at_us: u64,
        pass2_started_at_us: u64,
    },
    Settled,
    Invalidated,
    TimedOut,
}

impl CrossDpiMoveState {
    /// Begins Pass 1 for a cross-DPI move.
    #[must_use]
    pub const fn start_pass1(
        identity_gen: u64,
        plan_gen: u64,
        topology_epoch: u64,
        target_dpi: u32,
        dpi_aware: bool,
        target_rect: Rect,
        started_at_us: u64,
    ) -> Self {
        Self::Pass1Pending {
            identity_gen,
            plan_gen,
            topology_epoch,
            target_dpi,
            dpi_aware,
            target_rect,
            started_at_us,
        }
    }

    /// Invalidates an in-flight move if identity, plan generation, or topology epoch changed.
    pub const fn invalidate_if_stale(
        &mut self,
        identity_gen: u64,
        plan_gen: u64,
        topology_epoch: u64,
    ) -> bool {
        match *self {
            Self::Pass1Pending {
                identity_gen: cur_id,
                plan_gen: cur_plan,
                topology_epoch: cur_topo,
                ..
            }
            | Self::Pass2Verifying {
                identity_gen: cur_id,
                plan_gen: cur_plan,
                topology_epoch: cur_topo,
                ..
            } if cur_id != identity_gen || cur_plan != plan_gen || cur_topo != topology_epoch => {
                *self = Self::Invalidated;
                true
            }
            _ => false,
        }
    }

    /// Advances the move state machine given current monotonic time, window DPI, and physical frame.
    ///
    /// DPI-unaware windows verify against `observed_frame == target_rect` instead of waiting for a
    /// DPI change that will never happen.
    pub fn poll(&mut self, now_us: u64, current_dpi: u32, observed_frame: Rect) -> CrossDpiAction {
        match *self {
            Self::Idle | Self::Settled => CrossDpiAction::Complete,
            Self::Invalidated => CrossDpiAction::Cancelled,
            Self::TimedOut => CrossDpiAction::DeadlineExpired,
            Self::Pass1Pending {
                identity_gen,
                plan_gen,
                topology_epoch,
                target_dpi,
                dpi_aware,
                target_rect,
                started_at_us,
            } => {
                let elapsed = now_us.saturating_sub(started_at_us);
                if elapsed >= CROSS_DPI_SETTLE_DEADLINE_US {
                    *self = Self::TimedOut;
                    return CrossDpiAction::DeadlineExpired;
                }
                let dpi_matched = dpi_aware && current_dpi == target_dpi;
                let frame_matched = !dpi_aware && observed_frame == target_rect;
                if dpi_matched || frame_matched || elapsed >= PASS1_FALLBACK_US {
                    *self = Self::Pass2Verifying {
                        identity_gen,
                        plan_gen,
                        topology_epoch,
                        target_dpi,
                        dpi_aware,
                        target_rect,
                        started_at_us,
                        pass2_started_at_us: now_us,
                    };
                    CrossDpiAction::DispatchPass2
                } else {
                    CrossDpiAction::Wait
                }
            }
            Self::Pass2Verifying {
                target_rect,
                started_at_us,
                pass2_started_at_us,
                ..
            } => {
                let total_elapsed = now_us.saturating_sub(started_at_us);
                if total_elapsed >= CROSS_DPI_SETTLE_DEADLINE_US {
                    *self = Self::TimedOut;
                    return CrossDpiAction::DeadlineExpired;
                }
                if observed_frame == target_rect
                    || now_us.saturating_sub(pass2_started_at_us) >= PASS2_VERIFY_US
                {
                    *self = Self::Settled;
                    CrossDpiAction::Complete
                } else {
                    CrossDpiAction::Wait
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_insets_clamp_and_guard_invalid_states() {
        let win = Rect::new(93, 100, 814, 607);
        let ext = Rect::new(100, 100, 800, 600);

        let insets = compute_shadow_insets(win, ext, false, false, true, 0, 1.0);
        assert_eq!(
            insets,
            Some(ShadowInsets {
                left: 7,
                top: 0,
                right: 7,
                bottom: 7,
            })
        );

        assert_eq!(
            compute_shadow_insets(win, ext, true, false, true, 0, 1.0),
            None
        );
        assert_eq!(
            compute_shadow_insets(win, ext, false, true, true, 0, 1.0),
            None
        );
        assert_eq!(
            compute_shadow_insets(win, ext, false, false, false, 0, 1.0),
            None
        );
        assert_eq!(
            compute_shadow_insets(win, ext, false, false, true, 1, 1.0),
            None
        );
        assert_eq!(
            compute_shadow_insets(win, Rect::new(100, 100, 0, 600), false, false, true, 0, 1.0),
            None
        );

        // Extreme values clamp to 0..=ceil(24.0 * 1.5) == 36.
        let clamped = clamp_shadow_insets(
            ShadowInsets {
                left: -5,
                top: 100,
                right: 36,
                bottom: 37,
            },
            1.5,
        );
        assert_eq!(
            clamped,
            ShadowInsets {
                left: 0,
                top: 36,
                right: 36,
                bottom: 36,
            }
        );
    }

    #[test]
    fn auto_hide_taskbar_inset_scales_and_guards_nan() {
        assert_eq!(auto_hide_taskbar_inset_px(1.0), 2);
        assert_eq!(auto_hide_taskbar_inset_px(1.25), 3);
        assert_eq!(auto_hide_taskbar_inset_px(1.5), 3);
        assert_eq!(auto_hide_taskbar_inset_px(2.0), 4);
        assert_eq!(auto_hide_taskbar_inset_px(f64::NAN), 2);
        assert_eq!(auto_hide_taskbar_inset_px(f64::INFINITY), 2);
        assert_eq!(auto_hide_taskbar_inset_px(0.0), 2);
        assert_eq!(auto_hide_taskbar_inset_px(-2.0), 2);
    }

    #[test]
    fn cross_dpi_move_transitions_dpi_aware_and_unaware() {
        let target = Rect::new(0, 0, 1280, 720);
        let mut aware = CrossDpiMoveState::start_pass1(1, 10, 3, 144, true, target, 1_000);
        assert_eq!(
            aware.poll(20_000, 96, Rect::new(0, 0, 800, 600)),
            CrossDpiAction::Wait
        );
        assert_eq!(
            aware.poll(30_000, 144, Rect::new(0, 0, 800, 600)),
            CrossDpiAction::DispatchPass2
        );
        assert_eq!(aware.poll(40_000, 144, target), CrossDpiAction::Complete);

        // DPI-unaware window never stalls waiting for DPI change; advances on physical frame match.
        let mut unaware = CrossDpiMoveState::start_pass1(2, 11, 3, 144, false, target, 1_000);
        assert_eq!(
            unaware.poll(10_000, 96, target),
            CrossDpiAction::DispatchPass2
        );
        assert_eq!(unaware.poll(20_000, 96, target), CrossDpiAction::Complete);
    }

    #[test]
    fn cross_dpi_move_fallbacks_invalidation_and_deadline() {
        let target = Rect::new(10, 10, 500, 500);
        let mut fallback = CrossDpiMoveState::start_pass1(1, 1, 1, 192, true, target, 0);
        assert_eq!(
            fallback.poll(149_999, 96, Rect::new(0, 0, 100, 100)),
            CrossDpiAction::Wait
        );
        assert_eq!(
            fallback.poll(150_000, 96, Rect::new(0, 0, 100, 100)),
            CrossDpiAction::DispatchPass2
        );
        assert_eq!(
            fallback.poll(499_999, 96, Rect::new(0, 0, 100, 100)),
            CrossDpiAction::Wait
        );
        assert_eq!(
            fallback.poll(500_000, 96, Rect::new(0, 0, 100, 100)),
            CrossDpiAction::Complete
        );

        let mut stale = CrossDpiMoveState::start_pass1(1, 1, 1, 192, true, target, 0);
        assert!(!stale.invalidate_if_stale(1, 1, 1));
        assert!(stale.invalidate_if_stale(1, 2, 1));
        assert_eq!(stale.poll(1_000, 192, target), CrossDpiAction::Cancelled);

        let mut timed_out = CrossDpiMoveState::start_pass1(1, 1, 1, 192, true, target, 0);
        assert_eq!(
            timed_out.poll(CROSS_DPI_SETTLE_DEADLINE_US, 96, Rect::new(0, 0, 10, 10)),
            CrossDpiAction::DeadlineExpired
        );
    }
}
