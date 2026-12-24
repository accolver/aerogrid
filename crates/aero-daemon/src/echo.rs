//! Dual Echo-Suppression FSMs (Focus + Geometry) and clamp circuit breaker (`TDD.md §6.3`).
//!
//! Purely driven by injected [`SimInstant`] timestamps — ZERO wall-clock reads — so L4 tests
//! can deterministically replay echo storms, rapid `tx_gen` supersession, clamps, and focus
//! ping-pong without sleeps.

use std::collections::{BTreeMap, VecDeque};

use aero_platform::{
    ApplyOutcome, CoordSpace, PlatformWindowHandle, Point, Rect, SimInstant, Size,
};
use smallvec::SmallVec;

/// Post-`FocusApplied` settle window before allowing unsolicited OS focus changes (`100 ms`).
pub const FOCUS_SETTLE_US: u64 = 100_000;
/// Hard ceiling on a focus expectation even if `FocusApplied` never arrives (`1200 ms`).
pub const FOCUS_HARD_CAP_US: u64 = 1_200_000;
/// Focus-follows-mouse suppression cooldown after any visible layout/workspace plan (`100 ms`).
pub const FFM_SUPPRESS_US: u64 = 100_000;
/// Minimum pointer displacement (px) required after FFM cooldown before FFM fires (`2 px`).
pub const FFM_MIN_MOTION_PX: i32 = 2;

/// Default per-window geometry settle deadline (`350 ms`).
pub const APPLY_SETTLE_DEADLINE_US: u64 = 350_000;
/// Widened settle deadline for `BackendCapabilities::ASYNC_CONFIGURE` backends (`500 ms` > Wayland
/// reconciler's `250 ms` client-commit settle ceiling, `TDD.md §6.3 B`).
pub const ASYNC_CONFIGURE_SETTLE_DEADLINE_US: u64 = 500_000;
/// Widened settle deadline for cross-DPI monitor transitions (`600 ms`).
pub const CROSS_DPI_SETTLE_DEADLINE_US: u64 = 600_000;
/// Post-match quiet window before `Settling -> Idle` (`50 ms`).
pub const GEOMETRY_QUIET_WINDOW_US: u64 = 50_000;
/// Bounded slot count for per-window echo suppression ledger (`TDD.md §6.3 B`).
pub const ECHO_LEDGER_CAP: usize = 8;
/// Consecutive post-settle mismatches before tripping the `Clamped` circuit breaker.
pub const CLAMP_MISMATCH_THRESHOLD: u8 = 2;

/// Computes coord-space & DPI-aware pixel tolerance `epsilon` (`TDD.md §6.3 B`).
#[must_use]
pub fn geometry_tolerance_px(
    coord_space: CoordSpace,
    scale_factor: f64,
    extra_xwayland_pad: i32,
) -> i32 {
    match coord_space {
        CoordSpace::Logical => 2_i32.saturating_add(extra_xwayland_pad.max(0)),
        CoordSpace::Physical => {
            let safe_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor.ceil().clamp(1.0, 16.0)
            } else {
                1.0
            };
            // `safe_scale` is clamped to `[1.0, 16.0]`, so conversion is lossless.
            #[allow(clippy::cast_possible_truncation)]
            let base = (safe_scale as i32 + 1).max(2);
            base.saturating_add(extra_xwayland_pad.max(0))
        }
    }
}

/// True iff every edge/dimension of `a` and `b` agrees within `tolerance` pixels.
#[must_use]
pub const fn rects_within_tolerance(a: Rect, b: Rect, tolerance: i32) -> bool {
    a.x.abs_diff(b.x) <= tolerance.unsigned_abs()
        && a.y.abs_diff(b.y) <= tolerance.unsigned_abs()
        && a.width.abs_diff(b.width) <= tolerance.unsigned_abs()
        && a.height.abs_diff(b.height) <= tolerance.unsigned_abs()
}

/// Active focus expectation armed when the Brain dispatches a `FocusOp` (`TDD.md §6.3 A`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusExpectation {
    pub target: Option<PlatformWindowHandle>,
    pub focus_gen: u64,
    pub settled_until: Option<SimInstant>,
    pub hard_deadline: SimInstant,
    pub suppress_from_hiding: SmallVec<[PlatformWindowHandle; 8]>,
}

impl FocusExpectation {
    #[must_use]
    pub const fn active_deadline(&self) -> SimInstant {
        match self.settled_until {
            Some(settled) => {
                if settled.0 < self.hard_deadline.0 {
                    settled
                } else {
                    self.hard_deadline
                }
            }
            None => self.hard_deadline,
        }
    }
}

/// Focus Echo-Suppression FSM + FFM cooldown & 2px displacement gate (`TDD.md §6.3 A`).
#[derive(Debug, Clone, Default)]
pub struct FocusEchoFsm {
    expectation: Option<FocusExpectation>,
    ffm_suppress_until: SimInstant,
    ffm_anchor_point: Option<Point>,
    ffm_awaiting_first_anchor: bool,
    pending_reconcile_check: bool,
}

impl FocusEchoFsm {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            expectation: None,
            ffm_suppress_until: SimInstant(0),
            ffm_anchor_point: None,
            ffm_awaiting_first_anchor: false,
            pending_reconcile_check: false,
        }
    }

    #[must_use]
    pub const fn expectation(&self) -> Option<&FocusExpectation> {
        self.expectation.as_ref()
    }

    /// Arms a new monotonic `focus_gen` expectation for a Brain-dispatched focus transition.
    pub fn arm_focus_plan(
        &mut self,
        target: Option<PlatformWindowHandle>,
        focus_gen: u64,
        suppress_from_hiding: SmallVec<[PlatformWindowHandle; 8]>,
        now: SimInstant,
    ) {
        self.expectation = Some(FocusExpectation {
            target,
            focus_gen,
            settled_until: None,
            hard_deadline: now.saturating_add_us(FOCUS_HARD_CAP_US),
            suppress_from_hiding,
        });
        self.pending_reconcile_check = false;
    }

    /// Arms the `100 ms` FFM cooldown and records the anchor pointer position for `>= 2 px` motion.
    pub fn arm_layout_ffm_cooldown(&mut self, now: SimInstant, current_pointer: Option<Point>) {
        self.ffm_suppress_until = now.saturating_add_us(FFM_SUPPRESS_US);
        self.ffm_anchor_point = current_pointer;
        self.ffm_awaiting_first_anchor = current_pointer.is_none();
    }

    /// Marks the active focus plan as OS-applied and starts the `100 ms` post-apply settle window.
    pub fn on_focus_applied(&mut self, focus_gen: u64, now: SimInstant) {
        if let Some(exp) = self.expectation.as_mut() {
            if exp.focus_gen == focus_gen {
                let settle = now.saturating_add_us(FOCUS_SETTLE_US);
                exp.settled_until = Some(if settle.0 < exp.hard_deadline.0 {
                    settle
                } else {
                    exp.hard_deadline
                });
            }
        }
    }

    /// Returns `true` if an unsolicited OS `WindowFocused` event should be absorbed as an echo.
    ///
    /// Explicit user mouse-click activation is NEVER absorbed (`TDD.md §6.3 A`).
    pub fn should_absorb_os_focus(
        &mut self,
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
        now: SimInstant,
    ) -> bool {
        if explicit_user_click {
            self.expectation = None;
            self.pending_reconcile_check = false;
            return false;
        }
        let Some(exp) = self.expectation.as_ref() else {
            return false;
        };
        if now >= exp.active_deadline() {
            self.expectation = None;
            self.pending_reconcile_check = true;
            return false;
        }
        if handle == exp.target {
            return true;
        }
        if let Some(h) = handle {
            if exp.suppress_from_hiding.contains(&h) {
                return true;
            }
        }
        // Before `FocusApplied` lands, absorb stale pre-command OS focus hops.
        // Once `FocusApplied` landed, during the 100ms settle window also absorb bounces
        // away from the requested target unless triggered by an explicit click.
        true
    }

    /// Advances deadline expiration; returns `true` once when a post-settle reconciliation check
    /// should run to ensure keyboard focus is not stranded offscreen.
    pub fn poll_reconcile_check(&mut self, now: SimInstant) -> bool {
        if let Some(exp) = self.expectation.as_ref() {
            if now >= exp.active_deadline() {
                self.expectation = None;
                self.pending_reconcile_check = true;
            }
        }
        let fire = self.pending_reconcile_check;
        self.pending_reconcile_check = false;
        fire
    }

    /// Evaluates whether a `PointerMoved` event may trigger Focus-Follows-Mouse (`>= 100 ms` after
    /// layout/workspace change AND `>= 2 px` displacement post-cooldown).
    pub fn should_fire_ffm(&mut self, point: Point, now: SimInstant) -> bool {
        if now < self.ffm_suppress_until {
            self.ffm_anchor_point = Some(point);
            self.ffm_awaiting_first_anchor = false;
            return false;
        }
        if self.ffm_awaiting_first_anchor {
            self.ffm_anchor_point = Some(point);
            self.ffm_awaiting_first_anchor = false;
            return false;
        }
        if let Some(anchor) = self.ffm_anchor_point {
            let dx = point.x.abs_diff(anchor.x);
            let dy = point.y.abs_diff(anchor.y);
            let min_u = FFM_MIN_MOTION_PX.unsigned_abs();
            if dx < min_u && dy < min_u {
                return false;
            }
            self.ffm_anchor_point = None;
        }
        true
    }

    pub fn remap_handle(
        &mut self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) {
        if let Some(exp) = self.expectation.as_mut() {
            if exp.target == Some(old_handle) {
                exp.target = Some(new_handle);
            }
            for h in &mut exp.suppress_from_hiding {
                if *h == old_handle {
                    *h = new_handle;
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.expectation = None;
        self.pending_reconcile_check = false;
    }
}

/// 8-slot per-window ring buffer storing superseded `req_rect`s and intermediate `Size -> Pos -> Size`
/// cross-rects so in-flight OS notifications never look like external user moves (`TDD.md §6.3 B`).
#[derive(Debug, Clone, Default)]
pub struct EchoLedger {
    rects: VecDeque<Rect>,
}

impl EchoLedger {
    pub fn push(&mut self, rect: Rect) {
        if self.rects.back() == Some(&rect) {
            return;
        }
        if self.rects.len() >= ECHO_LEDGER_CAP {
            let _ = self.rects.pop_front();
        }
        self.rects.push_back(rect);
    }

    /// Records the requested rect plus both intermediate `Size -> Pos -> Size` cross-rects between
    /// `prev_rect` and `req_rect`.
    pub fn record_transition(&mut self, prev_rect: Option<Rect>, req_rect: Rect) {
        if let Some(prev) = prev_rect {
            // Intermediate step 1: size updated at old origin (`Size -> Pos -> Size`).
            self.push(Rect::new(prev.x, prev.y, req_rect.width, req_rect.height));
            // Intermediate step 2: position updated with old size (`Pos -> Size`).
            self.push(Rect::new(req_rect.x, req_rect.y, prev.width, prev.height));
        }
        self.push(req_rect);
    }

    #[must_use]
    pub fn matches(&self, observed: Rect, tolerance: i32) -> bool {
        self.rects
            .iter()
            .any(|expected| rects_within_tolerance(*expected, observed, tolerance))
    }

    pub fn clear(&mut self) {
        self.rects.clear();
    }
}

/// Per-window geometry echo-suppression FSM state (`TDD.md §6.3 B`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeometryState {
    Idle {
        last_expected_rect: Option<Rect>,
    },
    Applying {
        expected_gen: u64,
        req_rect: Rect,
        last_observed_rect: Option<Rect>,
        worker_acked: bool,
        deferred_at: Option<SimInstant>,
        observed_matched: bool,
        settle_deadline: SimInstant,
        retry_deadline_us: u64,
        mismatch_count: u8,
    },
    Settling {
        expected_gen: u64,
        req_rect: Rect,
        quiet_until: SimInstant,
    },
    Clamped {
        last_req_rect: Rect,
        observed_rect: Rect,
        min_size: Size,
    },
    Hidden {
        expected_gen: u64,
    },
    UserManipulating,
}

impl Default for GeometryState {
    fn default() -> Self {
        Self::Idle {
            last_expected_rect: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PerWindowGeometry {
    state: GeometryState,
    ledger: EchoLedger,
}

/// Result returned by [`GeometryEchoFsm::on_apply_outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryOutcomeAction {
    None,
    EnteredClamped { min_size: Size },
    ClearedClamped,
    NeedsRetry,
}

/// Result returned by [`GeometryEchoFsm::on_geometry_observed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryObservationAction {
    Absorb,
    TriggerRelayout,
    EnterUserDrag,
    CommitUserDrag { final_rect: Rect },
}

/// Deadline sweep output returned by [`GeometryEchoFsm::expire_deadlines`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeometryDeadlineEffects {
    pub retry_handles: Vec<PlatformWindowHandle>,
    pub exhausted_unobserved: Vec<PlatformWindowHandle>,
    pub newly_clamped: Vec<(PlatformWindowHandle, Size)>,
    pub settled_to_idle: Vec<PlatformWindowHandle>,
}

/// Parameters for [`GeometryEchoFsm::prepare_set_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetFrameRequest {
    pub handle: PlatformWindowHandle,
    pub tx_gen: u64,
    pub req_rect: Rect,
    pub prev_rect: Option<Rect>,
    pub cross_dpi: bool,
    pub async_configure: bool,
    pub tolerance: i32,
    pub now: SimInstant,
}

/// Per-window generation-gated Geometry Echo-Suppression FSM (`TDD.md §6.3 B`).
#[derive(Debug, Clone, Default)]
pub struct GeometryEchoFsm {
    windows: BTreeMap<PlatformWindowHandle, PerWindowGeometry>,
}

impl GeometryEchoFsm {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            windows: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn state(&self, handle: PlatformWindowHandle) -> Option<&GeometryState> {
        self.windows.get(&handle).map(|w| &w.state)
    }

    /// Transfer an unstarted show, not a new attempt. Preserve the original
    /// deadline and mismatch count, even if the last attempt timed out in queue.
    pub(crate) fn transfer_queued_show(&mut self, op: &aero_platform::WindowShowMoveOp) -> bool {
        match self
            .windows
            .get_mut(&op.handle)
            .map(|entry| &mut entry.state)
        {
            Some(GeometryState::Applying {
                expected_gen,
                req_rect,
                ..
            }) if *req_rect == op.target_rect => {
                *expected_gen = op.tx_gen;
                true
            }
            Some(GeometryState::Clamped { last_req_rect, .. }) => *last_req_rect == op.target_rect,
            _ => false,
        }
    }

    /// True iff any tracked window has an active `Applying` or `Settling` deadline.
    #[must_use]
    pub fn has_active_deadlines(&self) -> bool {
        self.windows.values().any(|w| {
            matches!(
                w.state,
                GeometryState::Applying { .. } | GeometryState::Settling { .. }
            )
        })
    }

    /// Checks whether a Brain-requested `SetFrame(tx_gen, req_rect)` should be dispatched or
    /// suppressed (e.g., while `UserManipulating` or while `Clamped` at the same `req_rect`).
    ///
    /// Preserves `mismatch_count` across retries targeting the same `req_rect` so the `Clamped`
    /// circuit breaker trips on the 2nd consecutive mismatch (`TDD.md §6.3 B`), and clears stale
    /// `Clamped` suppression on `Hidden -> Applying`.
    pub fn prepare_set_frame(&mut self, req: SetFrameRequest) -> bool {
        let entry = self.windows.entry(req.handle).or_default();
        let carried_mismatch = match &entry.state {
            GeometryState::UserManipulating => return false,
            GeometryState::Clamped { last_req_rect, .. }
                if rects_within_tolerance(*last_req_rect, req.req_rect, req.tolerance) =>
            {
                return false;
            }
            GeometryState::Applying {
                req_rect: prev_req,
                mismatch_count,
                ..
            } if rects_within_tolerance(*prev_req, req.req_rect, req.tolerance) => *mismatch_count,
            _ => 0,
        };

        let deadline_delta = if req.cross_dpi {
            CROSS_DPI_SETTLE_DEADLINE_US
        } else if req.async_configure {
            ASYNC_CONFIGURE_SETTLE_DEADLINE_US
        } else {
            APPLY_SETTLE_DEADLINE_US
        };
        entry.ledger.record_transition(req.prev_rect, req.req_rect);
        entry.state = GeometryState::Applying {
            expected_gen: req.tx_gen,
            req_rect: req.req_rect,
            last_observed_rect: None,
            worker_acked: false,
            deferred_at: None,
            observed_matched: false,
            settle_deadline: req.now.saturating_add_us(deadline_delta),
            retry_deadline_us: deadline_delta,
            mismatch_count: carried_mismatch,
        };
        true
    }

    /// Marks `handle` as hidden by workspace hiding (`Idle`/`Applying`/`Settling`/`Clamped` -> `Hidden`).
    pub fn on_hide(&mut self, handle: PlatformWindowHandle, tx_gen: u64) {
        let entry = self.windows.entry(handle).or_default();
        entry.state = GeometryState::Hidden {
            expected_gen: tx_gen,
        };
    }

    /// An undersized AX readback at the right origin can reflect the old
    /// screen's bounds until `AppKit` processes the display change. Keep the
    /// original deadline so a late match cancels the single pending retry.
    pub(crate) fn defer_macos_resize(
        &mut self,
        outcome: &ApplyOutcome,
        tolerance: i32,
        at: SimInstant,
    ) -> bool {
        let ApplyOutcome::Applied {
            handle,
            tx_gen,
            observed_rect: rect,
        } = outcome
        else {
            return false;
        };
        let Some(GeometryState::Applying {
            expected_gen,
            req_rect,
            last_observed_rect,
            worker_acked,
            observed_matched,
            deferred_at,
            mismatch_count: 0,
            ..
        }) = self.windows.get_mut(handle).map(|entry| &mut entry.state)
        else {
            return false;
        };
        if *expected_gen != *tx_gen
            || rect.x != req_rect.x
            || rect.y != req_rect.y
            || rect.width > req_rect.width
            || rect.height > req_rect.height
            || rects_within_tolerance(*rect, *req_rect, tolerance)
        {
            return false;
        }
        *deferred_at = Some(at);
        *last_observed_rect = Some(*rect);
        *worker_acked = true;
        *observed_matched = false;
        true
    }

    /// Reduces a worker [`ApplyOutcome`] with strict `tx_gen` gating (`gen < expected_gen` dropped).
    pub fn on_apply_outcome(
        &mut self,
        outcome: &ApplyOutcome,
        tolerance: i32,
        now: SimInstant,
    ) -> GeometryOutcomeAction {
        match outcome {
            ApplyOutcome::Applied {
                handle,
                tx_gen,
                observed_rect,
            } => self.reduce_applied(*handle, *tx_gen, *observed_rect, tolerance, now),
            ApplyOutcome::Clamped {
                handle,
                tx_gen,
                observed_rect,
                min_size,
            } => self.reduce_clamped(*handle, *tx_gen, *observed_rect, *min_size),
            ApplyOutcome::ParkSizeChanged { handle, tx_gen, .. }
            | ApplyOutcome::Hidden { handle, tx_gen } => {
                // Only update if the window is STILL logically `Hidden` and `tx_gen` is non-stale;
                // never allow a delayed `Hidden` outcome to clobber a newer `Applying`/`Idle` state!
                if let Some(entry) = self.windows.get_mut(handle) {
                    if let GeometryState::Hidden { expected_gen } = entry.state {
                        if *tx_gen >= expected_gen {
                            entry.state = GeometryState::Hidden {
                                expected_gen: *tx_gen,
                            };
                        }
                    }
                }
                GeometryOutcomeAction::None
            }
            ApplyOutcome::DroppedStaleEpoch { handle, tx_gen } => {
                if let Some(entry) = self.windows.get_mut(handle) {
                    if let GeometryState::Applying {
                        expected_gen,
                        req_rect,
                        ..
                    } = entry.state
                    {
                        if *tx_gen >= expected_gen {
                            entry.state = GeometryState::Idle {
                                last_expected_rect: Some(req_rect),
                            };
                        }
                    }
                }
                GeometryOutcomeAction::None
            }
            ApplyOutcome::HandleRemapped {
                old_handle,
                new_handle,
            } => {
                self.remap_handle(*old_handle, *new_handle);
                // Per `TDD.md §6.3 B` (`Applying --> Idle : HandleRemapped`), only clear active
                // `Applying` / `Settling` states; preserve `Hidden`, `Clamped`, `UserManipulating`,
                // and `Idle`'s `last_expected_rect` across background tab switches (`H2`).
                if let Some(entry) = self.windows.get_mut(new_handle) {
                    if matches!(
                        entry.state,
                        GeometryState::Applying { .. } | GeometryState::Settling { .. }
                    ) {
                        entry.state = GeometryState::Idle {
                            last_expected_rect: None,
                        };
                    }
                }
                GeometryOutcomeAction::None
            }
            ApplyOutcome::FocusApplied { .. }
            | ApplyOutcome::ParkUnconfirmed { .. }
            | ApplyOutcome::WindowGone { .. }
            | ApplyOutcome::AccessDenied { .. }
            | ApplyOutcome::GnomeHideRejected { .. }
            | ApplyOutcome::WalFailed { .. } => GeometryOutcomeAction::None,
        }
    }

    fn reduce_applied(
        &mut self,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        observed_rect: Rect,
        tolerance: i32,
        now: SimInstant,
    ) -> GeometryOutcomeAction {
        let Some(entry) = self.windows.get_mut(&handle) else {
            return GeometryOutcomeAction::None;
        };
        let GeometryState::Applying {
            expected_gen,
            req_rect,
            ref mut last_observed_rect,
            ref mut worker_acked,
            ref mut observed_matched,
            ref mut mismatch_count,
            ..
        } = entry.state
        else {
            return GeometryOutcomeAction::None;
        };
        if tx_gen < expected_gen {
            return GeometryOutcomeAction::None;
        }
        *last_observed_rect = Some(observed_rect);
        *worker_acked = true;
        if rects_within_tolerance(observed_rect, req_rect, tolerance) {
            *observed_matched = true;
            entry.state = GeometryState::Settling {
                expected_gen,
                req_rect,
                quiet_until: now.saturating_add_us(GEOMETRY_QUIET_WINDOW_US),
            };
            return GeometryOutcomeAction::None;
        }
        *mismatch_count = mismatch_count.saturating_add(1);
        if *mismatch_count >= CLAMP_MISMATCH_THRESHOLD {
            let min_size = Size::new(observed_rect.width.max(1), observed_rect.height.max(1));
            entry.state = GeometryState::Clamped {
                last_req_rect: req_rect,
                observed_rect,
                min_size,
            };
            GeometryOutcomeAction::EnteredClamped { min_size }
        } else {
            GeometryOutcomeAction::NeedsRetry
        }
    }

    fn reduce_clamped(
        &mut self,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        observed_rect: Rect,
        min_size: Size,
    ) -> GeometryOutcomeAction {
        let Some(entry) = self.windows.get_mut(&handle) else {
            return GeometryOutcomeAction::None;
        };
        if let GeometryState::Applying {
            expected_gen,
            req_rect,
            ..
        } = entry.state
        {
            if tx_gen < expected_gen {
                return GeometryOutcomeAction::None;
            }
            entry.state = GeometryState::Clamped {
                last_req_rect: req_rect,
                observed_rect,
                min_size,
            };
            return GeometryOutcomeAction::EnteredClamped { min_size };
        }
        GeometryOutcomeAction::None
    }

    /// A tagged commit can arrive after `KWin`'s silent 250 ms sweep but before
    /// the Brain deadline. Only convergence is a receipt; divergent samples
    /// still follow the normal geometry and deadline paths.
    pub(crate) fn confirm_matching_configure(
        &mut self,
        handle: PlatformWindowHandle,
        generation: u64,
        rect: Rect,
        tolerance: i32,
        now: SimInstant,
    ) {
        if matches!(self.state(handle),
            Some(GeometryState::Applying { expected_gen, req_rect, settle_deadline, .. })
                if *expected_gen == generation && now < *settle_deadline
                    && rects_within_tolerance(rect, *req_rect, tolerance))
        {
            self.reduce_applied(handle, generation, rect, tolerance, now);
        }
    }

    /// Reduces an OS `WindowGeometryObserved` event against the per-window FSM (`TDD.md §6.3 B`).
    pub fn on_geometry_observed(
        &mut self,
        handle: PlatformWindowHandle,
        observed_rect: Rect,
        left_mouse_down: bool,
        is_focused: bool,
        tolerance: i32,
        now: SimInstant,
    ) -> GeometryObservationAction {
        let entry = self.windows.entry(handle).or_default();
        let drag_start = left_mouse_down && is_focused;
        match &mut entry.state {
            GeometryState::Hidden { .. } => GeometryObservationAction::Absorb,
            GeometryState::UserManipulating => {
                if left_mouse_down {
                    GeometryObservationAction::Absorb
                } else {
                    entry.state = GeometryState::Idle {
                        last_expected_rect: Some(observed_rect),
                    };
                    GeometryObservationAction::CommitUserDrag {
                        final_rect: observed_rect,
                    }
                }
            }
            GeometryState::Applying { .. } => {
                observe_while_applying(entry, observed_rect, drag_start, tolerance, now)
            }
            GeometryState::Settling {
                req_rect,
                quiet_until,
                ..
            } => {
                let req = *req_rect;
                if now >= *quiet_until {
                    entry.state = GeometryState::Idle {
                        last_expected_rect: Some(req),
                    };
                }
                if rects_within_tolerance(observed_rect, req, tolerance)
                    || entry.ledger.matches(observed_rect, tolerance)
                {
                    return GeometryObservationAction::Absorb;
                }
                maybe_enter_drag(entry, drag_start)
            }
            GeometryState::Clamped {
                observed_rect: clamped_obs,
                ..
            } => {
                if drag_start {
                    entry.state = GeometryState::UserManipulating;
                    return GeometryObservationAction::EnterUserDrag;
                }
                let shrank = observed_rect.width < clamped_obs.width.saturating_sub(tolerance)
                    || observed_rect.height < clamped_obs.height.saturating_sub(tolerance);
                if shrank {
                    entry.state = GeometryState::Idle {
                        last_expected_rect: Some(observed_rect),
                    };
                    return GeometryObservationAction::TriggerRelayout;
                }
                GeometryObservationAction::Absorb
            }
            GeometryState::Idle { last_expected_rect } => {
                let expected = *last_expected_rect;
                if entry.ledger.matches(observed_rect, tolerance)
                    || expected.is_some_and(|e| rects_within_tolerance(observed_rect, e, tolerance))
                {
                    return GeometryObservationAction::Absorb;
                }
                maybe_enter_drag(entry, drag_start)
            }
        }
    }

    /// Authoritative OS drag start (Windows `EVENT_SYSTEM_MOVESIZESTART`, GNOME/KWin grab start).
    pub fn on_user_drag_started(&mut self, handle: PlatformWindowHandle) {
        let entry = self.windows.entry(handle).or_default();
        entry.state = GeometryState::UserManipulating;
    }

    /// Authoritative OS drag end. Returns `true` if the window was actively being dragged.
    ///
    /// Leaves non-`UserManipulating` states (`Hidden`, `Applying`, `Settling`, `Clamped`) untouched
    /// so a late cancel/end event never clobbers `GeometryState::Hidden` (`v0.4.0 C1`).
    pub fn on_user_drag_ended(&mut self, handle: PlatformWindowHandle, final_rect: Rect) -> bool {
        let Some(entry) = self.windows.get_mut(&handle) else {
            return false;
        };
        if matches!(entry.state, GeometryState::UserManipulating) {
            entry.state = GeometryState::Idle {
                last_expected_rect: Some(final_rect),
            };
            true
        } else {
            false
        }
    }

    /// Returns `true` if any tracked window is currently in `GeometryState::UserManipulating`.
    #[must_use]
    pub fn has_any_user_manipulating(&self) -> bool {
        self.windows
            .values()
            .any(|e| matches!(e.state, GeometryState::UserManipulating))
    }

    /// Returns the observed clamped rect if `handle` is currently `GeometryState::Clamped` (`H1`).
    #[must_use]
    pub fn clamped_observed_rect(&self, handle: PlatformWindowHandle) -> Option<Rect> {
        match self.windows.get(&handle).map(|e| &e.state) {
            Some(GeometryState::Clamped { observed_rect, .. }) => Some(*observed_rect),
            _ => None,
        }
    }

    /// Finalizes `UserManipulating -> Idle` on `LeftMouseUp` without waiting for another OS
    /// `AXWindowMoved`/`AXWindowResized` event (`C1`). Returns `true` if `handle` was dragging.
    pub fn finish_user_manipulating(
        &mut self,
        handle: PlatformWindowHandle,
        final_rect: Rect,
    ) -> bool {
        let Some(entry) = self.windows.get_mut(&handle) else {
            return false;
        };
        if matches!(entry.state, GeometryState::UserManipulating) {
            entry.state = GeometryState::Idle {
                last_expected_rect: Some(final_rect),
            };
            true
        } else {
            false
        }
    }

    /// Escape hatch: if focus moves away from a window stuck in `UserManipulating`, release it
    /// and return all released handles so Brain clears `WorldState::is_user_manipulating`.
    pub fn release_user_manipulating_except(
        &mut self,
        keep_handle: Option<PlatformWindowHandle>,
    ) -> Vec<PlatformWindowHandle> {
        let mut released = Vec::new();
        for (&handle, entry) in &mut self.windows {
            if Some(handle) != keep_handle && matches!(entry.state, GeometryState::UserManipulating)
            {
                entry.state = GeometryState::Idle {
                    last_expected_rect: None,
                };
                released.push(handle);
            }
        }
        released
    }

    /// Transitioning to `Floating` clears `Clamped` (`TDD.md §6.3 B`).
    pub fn on_transition_to_floating(&mut self, handle: PlatformWindowHandle) {
        if let Some(entry) = self.windows.get_mut(&handle) {
            if matches!(entry.state, GeometryState::Clamped { .. }) {
                entry.state = GeometryState::Idle {
                    last_expected_rect: None,
                };
            }
        }
    }

    /// Clears all `Clamped` states (on monitor/scale change or explicit `balance-sizes`/`flatten`/`layout`/`reload-config`).
    pub fn clear_all_clamped(&mut self) -> Vec<PlatformWindowHandle> {
        let mut cleared = Vec::new();
        for (&handle, entry) in &mut self.windows {
            if matches!(entry.state, GeometryState::Clamped { .. }) {
                entry.state = GeometryState::Idle {
                    last_expected_rect: None,
                };
                cleared.push(handle);
            }
        }
        cleared
    }

    /// Clears `Clamped` states strictly for the given window handles.
    pub fn clear_clamped_for_handles(
        &mut self,
        handles: &[PlatformWindowHandle],
    ) -> Vec<PlatformWindowHandle> {
        let mut cleared = Vec::new();
        for &handle in handles {
            if let Some(entry) = self.windows.get_mut(&handle) {
                if matches!(entry.state, GeometryState::Clamped { .. }) {
                    entry.state = GeometryState::Idle {
                        last_expected_rect: None,
                    };
                    cleared.push(handle);
                }
            }
        }
        cleared
    }

    pub fn remap_handle(
        &mut self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) {
        if let Some(entry) = self.windows.remove(&old_handle) {
            self.windows.insert(new_handle, entry);
        }
    }

    pub fn remove_handle(&mut self, handle: PlatformWindowHandle) {
        let _ = self.windows.remove(&handle);
    }

    /// Resets all per-window geometry echo state (e.g. on Wayland `BridgeReconnected`).
    pub fn clear_all(&mut self) {
        self.windows.clear();
    }

    /// Sweeps `Applying.settle_deadline` and `Settling.quiet_until` against `now` (`TDD.md §6.3 B`).
    pub fn expire_deadlines(&mut self, now: SimInstant) -> GeometryDeadlineEffects {
        self.expire_configures(now, false)
    }

    pub(crate) fn expire_configures(
        &mut self,
        now: SimInstant,
        silent_expiry: bool,
    ) -> GeometryDeadlineEffects {
        let mut effects = GeometryDeadlineEffects::default();
        for (&handle, entry) in &mut self.windows {
            match &mut entry.state {
                GeometryState::Applying {
                    req_rect,
                    last_observed_rect,
                    settle_deadline,
                    retry_deadline_us,
                    mismatch_count,
                    observed_matched,
                    worker_acked,
                    ..
                } if now >= *settle_deadline => {
                    let req = *req_rect;
                    if *observed_matched && *worker_acked {
                        entry.state = GeometryState::Idle {
                            last_expected_rect: Some(req),
                        };
                        effects.settled_to_idle.push(handle);
                    } else {
                        *mismatch_count = mismatch_count.saturating_add(1);
                        if *mismatch_count >= CLAMP_MISMATCH_THRESHOLD {
                            if silent_expiry && last_observed_rect.is_none() {
                                entry.state = GeometryState::Idle {
                                    last_expected_rect: None,
                                };
                                effects.exhausted_unobserved.push(handle);
                                continue;
                            }
                            let obs = last_observed_rect.unwrap_or(req);
                            let min_size = Size::new(obs.width.max(1), obs.height.max(1));
                            entry.state = GeometryState::Clamped {
                                last_req_rect: req,
                                observed_rect: obs,
                                min_size,
                            };
                            effects.newly_clamped.push((handle, min_size));
                        } else {
                            *settle_deadline = now.saturating_add_us(*retry_deadline_us);
                            effects.retry_handles.push(handle);
                        }
                    }
                }
                GeometryState::Settling {
                    req_rect,
                    quiet_until,
                    ..
                } if now >= *quiet_until => {
                    let req = *req_rect;
                    entry.state = GeometryState::Idle {
                        last_expected_rect: Some(req),
                    };
                    effects.settled_to_idle.push(handle);
                }
                _ => {}
            }
        }
        effects
    }
}

fn observe_while_applying(
    entry: &mut PerWindowGeometry,
    observed_rect: Rect,
    drag_start: bool,
    tolerance: i32,
    now: SimInstant,
) -> GeometryObservationAction {
    if let GeometryState::Applying {
        expected_gen,
        req_rect,
        last_observed_rect,
        worker_acked,
        deferred_at,
        observed_matched,
        ..
    } = &mut entry.state
    {
        // Coalesced geometry may predate the worker reply processed in Lane 1.
        if deferred_at.is_some_and(|at| now <= at) {
            return GeometryObservationAction::Absorb;
        }
        *last_observed_rect = Some(observed_rect);
        let req = *req_rect;
        let expected = *expected_gen;
        if rects_within_tolerance(observed_rect, req, tolerance) {
            *observed_matched = true;
            if *worker_acked {
                entry.state = GeometryState::Settling {
                    expected_gen: expected,
                    req_rect: req,
                    quiet_until: now.saturating_add_us(GEOMETRY_QUIET_WINDOW_US),
                };
            }
            return GeometryObservationAction::Absorb;
        }
    }
    if entry.ledger.matches(observed_rect, tolerance) {
        return GeometryObservationAction::Absorb;
    }
    maybe_enter_drag(entry, drag_start)
}

fn maybe_enter_drag(entry: &mut PerWindowGeometry, drag_start: bool) -> GeometryObservationAction {
    if drag_start {
        entry.state = GeometryState::UserManipulating;
        GeometryObservationAction::EnterUserDrag
    } else {
        GeometryObservationAction::Absorb
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_ledger_absorbs_intermediate_size_pos_size_cross_rects() {
        let mut fsm = GeometryEchoFsm::new();
        let h = PlatformWindowHandle(1);
        let old = Rect::new(0, 0, 500, 500);
        let new = Rect::new(600, 100, 800, 700);
        assert!(fsm.prepare_set_frame(SetFrameRequest {
            handle: h,
            tx_gen: 1,
            req_rect: new,
            prev_rect: Some(old),
            cross_dpi: false,
            async_configure: false,
            tolerance: 2,
            now: SimInstant(0),
        }));

        // Intermediate cross-rect 1 (new size at old origin) is absorbed!
        assert_eq!(
            fsm.on_geometry_observed(
                h,
                Rect::new(0, 0, 800, 700),
                false,
                true,
                2,
                SimInstant(10_000)
            ),
            GeometryObservationAction::Absorb
        );
        // Intermediate cross-rect 2 (new origin with old size) is absorbed!
        assert_eq!(
            fsm.on_geometry_observed(
                h,
                Rect::new(600, 100, 500, 500),
                false,
                true,
                2,
                SimInstant(20_000)
            ),
            GeometryObservationAction::Absorb
        );
        // Stale gen 0 Applied outcome is dropped!
        assert_eq!(
            fsm.on_apply_outcome(
                &ApplyOutcome::Applied {
                    handle: h,
                    tx_gen: 0,
                    observed_rect: Rect::new(0, 0, 10, 10),
                },
                2,
                SimInstant(30_000),
            ),
            GeometryOutcomeAction::None
        );
        assert!(matches!(fsm.state(h), Some(GeometryState::Applying { .. })));

        // Matching gen 1 Applied outcome transitions to Settling, then Idle after 50ms.
        assert_eq!(
            fsm.on_apply_outcome(
                &ApplyOutcome::Applied {
                    handle: h,
                    tx_gen: 1,
                    observed_rect: Rect::new(601, 99, 800, 701),
                },
                2,
                SimInstant(40_000),
            ),
            GeometryOutcomeAction::None
        );
        assert!(matches!(fsm.state(h), Some(GeometryState::Settling { .. })));
        let effects = fsm.expire_deadlines(SimInstant(100_000));
        assert_eq!(effects.settled_to_idle, vec![h]);
        assert!(matches!(fsm.state(h), Some(GeometryState::Idle { .. })));
    }

    #[test]
    fn focus_fsm_absorbs_hide_hops_and_requires_ffm_cooldown_plus_2px_motion() {
        let mut fsm = FocusEchoFsm::new();
        let h_target = PlatformWindowHandle(2);
        let h_hiding = PlatformWindowHandle(1);
        let mut hiding = SmallVec::new();
        hiding.push(h_hiding);

        fsm.arm_focus_plan(Some(h_target), 7, hiding, SimInstant(1_000));
        fsm.arm_layout_ffm_cooldown(SimInstant(1_000), Some(Point::new(100, 100)));

        // Hide-induced bounce is absorbed.
        assert!(fsm.should_absorb_os_focus(Some(h_hiding), false, SimInstant(10_000)));
        // Explicit user click ALWAYS breaks through!
        assert!(!fsm.should_absorb_os_focus(Some(h_hiding), true, SimInstant(20_000)));

        // FFM suppressed during 100ms cooldown.
        assert!(!fsm.should_fire_ffm(Point::new(200, 200), SimInstant(50_000)));
        // After cooldown, 1px jitter from latest anchor (200, 200) does NOT fire FFM.
        assert!(!fsm.should_fire_ffm(Point::new(201, 200), SimInstant(120_000)));
        // >= 2px motion post-cooldown DOES fire FFM!
        assert!(fsm.should_fire_ffm(Point::new(202, 200), SimInstant(121_000)));
    }

    #[test]
    fn handle_remapped_preserves_hidden_and_clamped_while_clearing_applying() {
        let mut fsm = GeometryEchoFsm::new();
        let h_hidden = PlatformWindowHandle(10);
        let h_hidden_new = PlatformWindowHandle(11);
        fsm.on_hide(h_hidden, 1);
        let _ = fsm.on_apply_outcome(
            &ApplyOutcome::HandleRemapped {
                old_handle: h_hidden,
                new_handle: h_hidden_new,
            },
            2,
            SimInstant(10_000),
        );
        assert!(matches!(
            fsm.state(h_hidden_new),
            Some(GeometryState::Hidden { .. })
        ));

        let h_apply = PlatformWindowHandle(20);
        let h_apply_new = PlatformWindowHandle(21);
        assert!(fsm.prepare_set_frame(SetFrameRequest {
            handle: h_apply,
            tx_gen: 2,
            req_rect: Rect::new(0, 0, 800, 600),
            prev_rect: None,
            cross_dpi: false,
            async_configure: false,
            tolerance: 2,
            now: SimInstant(20_000),
        }));
        let _ = fsm.on_apply_outcome(
            &ApplyOutcome::HandleRemapped {
                old_handle: h_apply,
                new_handle: h_apply_new,
            },
            2,
            SimInstant(21_000),
        );
        assert!(matches!(
            fsm.state(h_apply_new),
            Some(GeometryState::Idle {
                last_expected_rect: None
            })
        ));
    }

    #[test]
    fn clear_clamped_for_handles_is_surgical() {
        let mut fsm = GeometryEchoFsm::new();
        let (h_in_clamped, h_out_clamped, h_in_drag, h_in_hidden) = (
            PlatformWindowHandle(10),
            PlatformWindowHandle(11),
            PlatformWindowHandle(12),
            PlatformWindowHandle(13),
        );
        for h in [h_in_clamped, h_out_clamped] {
            let _ = fsm.prepare_set_frame(SetFrameRequest {
                handle: h,
                tx_gen: 1,
                req_rect: Rect::new(0, 0, 500, 500),
                prev_rect: None,
                cross_dpi: false,
                async_configure: false,
                tolerance: 2,
                now: SimInstant(0),
            });
            let _ = fsm.on_apply_outcome(
                &ApplyOutcome::Clamped {
                    handle: h,
                    tx_gen: 1,
                    observed_rect: Rect::new(0, 0, 600, 500),
                    min_size: Size::new(600, 500),
                },
                1,
                SimInstant(1),
            );
            let _ = fsm.on_apply_outcome(
                &ApplyOutcome::Clamped {
                    handle: h,
                    tx_gen: 1,
                    observed_rect: Rect::new(0, 0, 600, 500),
                    min_size: Size::new(600, 500),
                },
                1,
                SimInstant(2),
            );
        }
        fsm.on_user_drag_started(h_in_drag);
        fsm.on_hide(h_in_hidden, 1);

        let cleared = fsm.clear_clamped_for_handles(&[h_in_clamped, h_in_drag, h_in_hidden]);
        assert_eq!(cleared, vec![h_in_clamped]);
        assert!(matches!(
            fsm.state(h_in_clamped),
            Some(GeometryState::Idle {
                last_expected_rect: None
            })
        ));
        assert!(matches!(
            fsm.state(h_out_clamped),
            Some(GeometryState::Clamped { .. })
        ));
        assert!(matches!(
            fsm.state(h_in_drag),
            Some(GeometryState::UserManipulating)
        ));
        assert!(matches!(
            fsm.state(h_in_hidden),
            Some(GeometryState::Hidden { .. })
        ));
    }
}
