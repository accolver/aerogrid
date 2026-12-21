//! Batch-scoped `AXEnhancedUserInterface` 3-state FSM, `Size -> Position -> Size` sequencer,
//! corner hiding, and `750 ms` hung-app error discriminator (`TDD.md §7.3.3`, `H6`).

use aero_platform::{ApplyOutcome, PlatformWindowHandle, Point, Rect, SimInstant, Size};

/// Threshold distinguishing real hung-app AX timeouts (`>= 750 ms`) from transient startup
/// `kAXErrorCannotComplete` responses (`< 750 ms`, `TDD.md §6.4, §7.3.3`).
pub const HUNG_APP_THRESHOLD_US: u64 = 750_000;

/// Idle quiet window (`100 ms`) after which disabled `AXEnhancedUserInterface` is restored (`TDD.md §7.3.3`).
pub const EUI_IDLE_RESTORE_US: u64 = 100_000;

/// Normalized macOS Accessibility (`AXError`) return code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AxErrorCode {
    Success,
    /// `kAXErrorInvalidUIElement` (-25202): window closed or native-tab-swapped.
    InvalidUIElement,
    /// `kAXErrorCannotComplete` (-25204): either 1s timeout (hung app) or transient startup error.
    CannotComplete,
    /// `kAXErrorAttributeUnsupported` (-25205): attribute not writable / unsupported on this app.
    AttributeUnsupported,
    /// `kAXErrorAPIDisabled` (-25211): TCC Accessibility revoked or not yet granted.
    ApiDisabled,
    /// `kAXErrorFailure` (-25200) or other non-specific AX error.
    Failure(i32),
}

/// Classification of an AX call error paired with measured elapsed microseconds (`TDD.md §6.4, §7.3.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxErrorDisposition {
    Ok,
    WindowGone,
    /// Only when `CannotComplete` elapsed `>= 750 ms` — triggers per-PID backoff, NEVER GCs windows!
    HungTimeout,
    /// Transient `CannotComplete` (`< 750 ms`), `ApiDisabled` (TCC revoke must NOT evict windows!),
    /// or generic failure.
    TransientError,
    /// Attribute permanently unsupported (e.g., unwritable `AXSize` -> clamped; unsupported EUI -> no-op).
    Unsupported,
}

/// Classifies a raw [`AxErrorCode`] using deterministic elapsed microseconds (`H6`).
#[must_use]
pub const fn classify_ax_error(code: AxErrorCode, elapsed_us: u64) -> AxErrorDisposition {
    match code {
        AxErrorCode::Success => AxErrorDisposition::Ok,
        AxErrorCode::InvalidUIElement => AxErrorDisposition::WindowGone,
        AxErrorCode::CannotComplete => {
            if elapsed_us >= HUNG_APP_THRESHOLD_US {
                AxErrorDisposition::HungTimeout
            } else {
                AxErrorDisposition::TransientError
            }
        }
        AxErrorCode::AttributeUnsupported => AxErrorDisposition::Unsupported,
        // Transient TCC revocation (`kAXErrorAPIDisabled`) MUST NOT map to `AccessDenied`, which
        // evicts windows from `WorldState` (`H6`).
        AxErrorCode::ApiDisabled | AxErrorCode::Failure(_) => AxErrorDisposition::TransientError,
    }
}

/// Outcome of a single AX primitive call carrying measured elapsed microseconds (injected via `Clock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxCallResult<T> {
    pub value: Result<T, AxErrorCode>,
    pub elapsed_us: u64,
}

impl<T> AxCallResult<T> {
    #[must_use]
    pub const fn ok(value: T, elapsed_us: u64) -> Self {
        Self {
            value: Ok(value),
            elapsed_us,
        }
    }

    #[must_use]
    pub const fn err(code: AxErrorCode, elapsed_us: u64) -> Self {
        Self {
            value: Err(code),
            elapsed_us,
        }
    }

    #[must_use]
    pub const fn disposition(&self) -> AxErrorDisposition {
        match self.value {
            Ok(_) => AxErrorDisposition::Ok,
            Err(code) => classify_ax_error(code, self.elapsed_us),
        }
    }
}

/// Abstract Per-PID Accessibility operations invoked by [`EuiSessionState`] (`TDD.md §7.3.3`).
pub trait AxFrameOps {
    fn get_enhanced_user_interface(&mut self) -> AxCallResult<bool>;
    fn set_enhanced_user_interface(&mut self, enabled: bool) -> AxCallResult<()>;
    fn set_window_size(&mut self, handle: PlatformWindowHandle, size: Size) -> AxCallResult<()>;
    fn set_window_position(
        &mut self,
        handle: PlatformWindowHandle,
        origin: Point,
    ) -> AxCallResult<()>;
    fn get_window_frame(&mut self, handle: PlatformWindowHandle) -> AxCallResult<Rect>;
}

/// 3-state `AXEnhancedUserInterface` lifecycle machine (`TDD.md §7.3.3`, `H6`).
///
/// Guarantees a timed-out restore (`PendingRestore`) is NEVER forgotten across consecutive frame
/// batches (preventing permanent VoiceOver/accessibility breakage on apps like Chrome/Electron).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EuiState {
    #[default]
    Idle,
    /// We observed `AXEnhancedUserInterface == true` and temporarily disabled it for active moves.
    DisabledForBatch { last_op_at: SimInstant },
    /// A prior restore attempt timed out on a hung app; MUST retry on next wakeup/probe without
    /// stalling the batch, and MUST stay disabled without re-querying `get_eui()` if a new batch starts.
    PendingRestore,
}

/// Outcome of executing one geometry apply (`SetFrame` or corner-park `Hide`) under [`EuiSessionState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxGeometryExecOutcome {
    Apply(ApplyOutcome),
    HungTimeout,
    TransientFailure,
}

/// Per-PID batch-scoped `AXEnhancedUserInterface` controller (`TDD.md §7.3.3`, `H6`).
#[derive(Debug, Default)]
pub struct EuiSessionState {
    state: EuiState,
}

impl EuiSessionState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: EuiState::Idle,
        }
    }

    #[must_use]
    pub const fn state(&self) -> EuiState {
        self.state
    }

    #[must_use]
    pub const fn needs_restore(&self) -> bool {
        matches!(
            self.state,
            EuiState::DisabledForBatch { .. } | EuiState::PendingRestore
        )
    }

    /// Prepares the per-PID EUI guard before a batch of `SetFrame` or corner-park `Hide` ops.
    ///
    /// - If `PendingRestore`: transitions directly to `DisabledForBatch` without calling `get_eui()`
    ///   so we NEVER forget the restore obligation (`H6`).
    /// - If `Idle`: queries `get_enhanced_user_interface()` and disables ONLY when `Ok(true)`.
    ///   NEVER touches `AXManualAccessibility`.
    pub fn begin_frame_batch<O: AxFrameOps>(&mut self, ops: &mut O, now: SimInstant) {
        match self.state {
            EuiState::DisabledForBatch { .. } | EuiState::PendingRestore => {
                self.state = EuiState::DisabledForBatch { last_op_at: now };
            }
            EuiState::Idle => {
                let query = ops.get_enhanced_user_interface();
                if query.value == Ok(true) {
                    let set_res = ops.set_enhanced_user_interface(false);
                    if set_res.value.is_ok() {
                        self.state = EuiState::DisabledForBatch { last_op_at: now };
                    }
                }
            }
        }
    }

    /// Executes upstream `Size -> Position -> Size` (`TDD.md §7.3.3`) under the active EUI batch.
    ///
    /// Emits `ApplyOutcome::Applied { observed_rect }` on AX success so `GeometryEchoFsm` owns
    /// the 1-retry min-size circuit breaker (`H6`), reserving `ApplyOutcome::Clamped` strictly for
    /// unwritable `AXSize` (`AttributeUnsupported`).
    pub fn apply_size_pos_size<O: AxFrameOps>(
        &mut self,
        ops: &mut O,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        target_rect: Rect,
        now: SimInstant,
    ) -> AxGeometryExecOutcome {
        self.touch(now);
        let target_size = Size::new(target_rect.width, target_rect.height);
        let target_pos = Point::new(target_rect.x, target_rect.y);

        // Pass 1: Size (handles cross-monitor DPI / constraint relaxation before move).
        let sz1 = ops.set_window_size(handle, target_size);
        let mut size_unsupported = false;
        match sz1.disposition() {
            AxErrorDisposition::Ok => {}
            AxErrorDisposition::Unsupported => size_unsupported = true,
            AxErrorDisposition::WindowGone => {
                return AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone { handle, tx_gen });
            }
            AxErrorDisposition::HungTimeout => return AxGeometryExecOutcome::HungTimeout,
            AxErrorDisposition::TransientError => return AxGeometryExecOutcome::TransientFailure,
        }

        // Pass 2: Position.
        let pos = ops.set_window_position(handle, target_pos);
        match pos.disposition() {
            AxErrorDisposition::Ok => {}
            AxErrorDisposition::WindowGone => {
                return AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone { handle, tx_gen });
            }
            AxErrorDisposition::HungTimeout => return AxGeometryExecOutcome::HungTimeout,
            AxErrorDisposition::TransientError | AxErrorDisposition::Unsupported => {
                return AxGeometryExecOutcome::TransientFailure;
            }
        }

        // Read back observed frame; if size drifted during cross-monitor move and AXSize is
        // supported, issue Pass 3 (`Size`) and re-read final observed frame (`Size -> Pos -> Size`).
        let mut observed = match ops.get_window_frame(handle) {
            r if r.value.is_ok() => r.value.unwrap_or(target_rect),
            r => match r.disposition() {
                AxErrorDisposition::WindowGone => {
                    return AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone {
                        handle,
                        tx_gen,
                    });
                }
                AxErrorDisposition::HungTimeout => return AxGeometryExecOutcome::HungTimeout,
                AxErrorDisposition::TransientError
                | AxErrorDisposition::Unsupported
                | AxErrorDisposition::Ok => return AxGeometryExecOutcome::TransientFailure,
            },
        };

        if !size_unsupported
            && (observed.width != target_rect.width || observed.height != target_rect.height)
        {
            let sz2 = ops.set_window_size(handle, target_size);
            match sz2.disposition() {
                AxErrorDisposition::Ok => {
                    let readback = ops.get_window_frame(handle);
                    match readback.value {
                        Ok(after) => observed = after,
                        Err(_) => match readback.disposition() {
                            AxErrorDisposition::WindowGone => {
                                return AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone {
                                    handle,
                                    tx_gen,
                                });
                            }
                            AxErrorDisposition::HungTimeout => {
                                return AxGeometryExecOutcome::HungTimeout;
                            }
                            AxErrorDisposition::TransientError
                            | AxErrorDisposition::Unsupported
                            | AxErrorDisposition::Ok => {
                                return AxGeometryExecOutcome::TransientFailure;
                            }
                        },
                    }
                }
                AxErrorDisposition::WindowGone => {
                    return AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone {
                        handle,
                        tx_gen,
                    });
                }
                AxErrorDisposition::HungTimeout => return AxGeometryExecOutcome::HungTimeout,
                AxErrorDisposition::Unsupported => size_unsupported = true,
                AxErrorDisposition::TransientError => {
                    return AxGeometryExecOutcome::TransientFailure;
                }
            }
        }

        if size_unsupported
            && (observed.width != target_rect.width || observed.height != target_rect.height)
        {
            AxGeometryExecOutcome::Apply(ApplyOutcome::Clamped {
                handle,
                tx_gen,
                observed_rect: observed,
                min_size: Size::new(observed.width, observed.height),
            })
        } else {
            AxGeometryExecOutcome::Apply(ApplyOutcome::Applied {
                handle,
                tx_gen,
                observed_rect: observed,
            })
        }
    }

    /// WAL-backed experimental size-before-position hide. A superseding
    /// transaction owns cleanup from the instant the generation changes.
    pub(crate) fn resize_and_park(
        &mut self,
        ops: &mut impl AxFrameOps,
        hide: &aero_platform::WindowHideOp,
        target: Rect,
        now: SimInstant,
        current: impl Fn() -> bool,
    ) -> AxGeometryExecOutcome {
        let h = hide.handle;
        let original = hide.restore_rect;
        let intermediate = Rect::new(original.x, original.y, target.width, target.height);
        let fail = AxGeometryExecOutcome::TransientFailure;
        let Ok(live) = ops.get_window_frame(h).value else {
            return fail;
        };
        if !current() {
            return fail;
        }
        if let Some(previous) = hide.resize_park.and_then(|p| p.previous) {
            if live != target
                && (live != previous || live.width != target.width || live.height != target.height)
            {
                return fail;
            }
        } else if live == original {
            let result = ops.set_window_size(h, Size::new(target.width, target.height));
            if result.value.is_err()
                || !current()
                || ops.get_window_frame(h).value != Ok(intermediate)
                || !current()
            {
                return fail;
            }
        } else if live != intermediate && live != target {
            return fail;
        }
        let point = Point::new(target.x, target.y);
        if live != target {
            let outcome = self.apply_corner_hide(ops, h, hide.tx_gen, point, now);
            if !matches!(
                outcome,
                AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { .. })
            ) {
                if current() && ops.get_window_frame(h).value == Ok(intermediate) && current() {
                    let _ = ops.set_window_size(h, Size::new(original.width, original.height));
                }
                return outcome;
            }
        }
        if !current() {
            return fail;
        }
        let frame = ops.get_window_frame(h).value;
        if frame != Ok(target) || !current() {
            if frame == Ok(intermediate) && current() {
                let _ = ops.set_window_size(h, Size::new(original.width, original.height));
            }
            return fail;
        }
        AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden {
            handle: h,
            tx_gen: hide.tx_gen,
        })
    }

    /// `AppKit` can clamp y on the first move to a shorter display. Reassert
    /// the same WAL point at most once while x is still at the exterior edge.
    pub(crate) fn park_across_screens(
        &mut self,
        ops: &mut impl AxFrameOps,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        point: Point,
        now: SimInstant,
        current: impl Fn() -> bool,
    ) -> AxGeometryExecOutcome {
        for attempt in 0..2 {
            let outcome = self.apply_corner_hide(ops, handle, tx_gen, point, now);
            if !matches!(
                outcome,
                AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { .. })
            ) {
                return outcome;
            }
            let read = ops.get_window_frame(handle);
            match read.value {
                Ok(r) if r.x == point.x && r.y == point.y => return outcome,
                Ok(r) if r.x == point.x && attempt == 0 && current() => (),
                _ => {
                    return match read.disposition() {
                        AxErrorDisposition::WindowGone => {
                            AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone {
                                handle,
                                tx_gen,
                            })
                        }
                        AxErrorDisposition::HungTimeout => AxGeometryExecOutcome::HungTimeout,
                        _ => AxGeometryExecOutcome::TransientFailure,
                    };
                }
            }
        }
        AxGeometryExecOutcome::TransientFailure
    }

    /// Executes a position-only corner-park hide (`MacWindow.swift:172`, `H6`) under the active EUI
    /// guard — NEVER altering window size while hiding!
    pub fn apply_corner_hide<O: AxFrameOps>(
        &mut self,
        ops: &mut O,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        park_position: Point,
        now: SimInstant,
    ) -> AxGeometryExecOutcome {
        self.touch(now);
        let pos = ops.set_window_position(handle, park_position);
        match pos.disposition() {
            AxErrorDisposition::Ok => {
                AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { handle, tx_gen })
            }
            AxErrorDisposition::WindowGone => {
                AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone { handle, tx_gen })
            }
            AxErrorDisposition::HungTimeout => AxGeometryExecOutcome::HungTimeout,
            AxErrorDisposition::TransientError | AxErrorDisposition::Unsupported => {
                AxGeometryExecOutcome::TransientFailure
            }
        }
    }

    /// Attempts to restore `AXEnhancedUserInterface = true` if forced (cancel/shutdown) OR once the
    /// `100 ms` idle boundary has elapsed OR if a prior restore left the state in `PendingRestore`.
    ///
    /// On timeout/transient failure, enters/stays in `PendingRestore` without stalling (`TDD.md §7.3.3`).
    pub fn maybe_restore<O: AxFrameOps>(
        &mut self,
        ops: &mut O,
        now: SimInstant,
        force: bool,
    ) -> bool {
        let should_try = match self.state {
            EuiState::Idle => return true,
            EuiState::PendingRestore => true,
            EuiState::DisabledForBatch { last_op_at } => {
                force || now.saturating_duration_since_us(last_op_at) >= EUI_IDLE_RESTORE_US
            }
        };
        if !should_try {
            return false;
        }
        let res = ops.set_enhanced_user_interface(true);
        match res.disposition() {
            AxErrorDisposition::Ok
            | AxErrorDisposition::WindowGone
            | AxErrorDisposition::Unsupported => {
                self.state = EuiState::Idle;
                true
            }
            AxErrorDisposition::HungTimeout | AxErrorDisposition::TransientError => {
                self.state = EuiState::PendingRestore;
                false
            }
        }
    }

    fn touch(&mut self, now: SimInstant) {
        if let EuiState::DisabledForBatch { last_op_at } = &mut self.state {
            if now > *last_op_at {
                *last_op_at = now;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeAxOps {
        eui_value: bool,
        get_eui_calls: usize,
        set_eui_log: Vec<bool>,
        fail_restore_times: usize,
        size_calls: Vec<Size>,
        pos_calls: Vec<Point>,
        frame: Rect,
        drift_on_first_move: bool,
        size_unsupported: bool,
        clamp_on_move: Option<Rect>,
    }

    impl AxFrameOps for FakeAxOps {
        fn get_enhanced_user_interface(&mut self) -> AxCallResult<bool> {
            self.get_eui_calls += 1;
            AxCallResult::ok(self.eui_value, 100)
        }

        fn set_enhanced_user_interface(&mut self, enabled: bool) -> AxCallResult<()> {
            self.set_eui_log.push(enabled);
            if enabled && self.fail_restore_times > 0 {
                self.fail_restore_times -= 1;
                return AxCallResult::err(AxErrorCode::CannotComplete, 1_000_000);
            }
            self.eui_value = enabled;
            AxCallResult::ok((), 100)
        }

        fn set_window_size(&mut self, _h: PlatformWindowHandle, size: Size) -> AxCallResult<()> {
            self.size_calls.push(size);
            if self.size_unsupported {
                return AxCallResult::err(AxErrorCode::AttributeUnsupported, 100);
            }
            self.frame.width = size.width;
            self.frame.height = size.height;
            AxCallResult::ok((), 100)
        }

        fn set_window_position(
            &mut self,
            _h: PlatformWindowHandle,
            origin: Point,
        ) -> AxCallResult<()> {
            self.pos_calls.push(origin);
            self.frame.x = origin.x;
            self.frame.y = origin.y;
            if let Some(frame) = self.clamp_on_move.take() {
                self.frame = frame;
            }
            if self.drift_on_first_move {
                self.drift_on_first_move = false;
                self.frame.width = self.frame.width.saturating_sub(20);
            }
            AxCallResult::ok((), 100)
        }

        fn get_window_frame(&mut self, _h: PlatformWindowHandle) -> AxCallResult<Rect> {
            AxCallResult::ok(self.frame, 100)
        }
    }

    #[test]
    fn fitted_restore_moves_small_frame_first_and_refuses_changed_geometry() {
        let live = Rect::new(-1199, 950, 1200, 800);
        let target = Rect::new(3440, -99, 1424, 2513);
        let entry = aero_platform::RecoveryEntry {
            handle: PlatformWindowHandle(1),
            pid: 11,
            process_start_time: 123,
            restore_rect: target,
            parked_corner_pos: Some(Point::new(live.x, live.y)),
            parked_size: Some(Size::new(1200, 800)),
            hide_method: aero_platform::HideMethod::CornerPark,
            taskbar_removed: false,
        };
        assert!(crate::recovery::is_fitted_restore(&entry, live, target));
        let changed = Rect::new(3440, -99, 1424, 1081);
        let mut ops = FakeAxOps {
            frame: live,
            ..FakeAxOps::default()
        };
        let Some(pending) =
            crate::recovery::FittedRestore::position(&mut ops, &entry, live, target, || true)
        else {
            panic!("expected deferred expansion")
        };
        assert_eq!(ops.frame, Rect::new(3440, -99, 1200, 800));
        assert!(!pending.expand(&mut ops, || false));
        ops.frame.x += 1;
        assert!(!pending.expand(&mut ops, || true));
        assert_eq!(ops.size_calls, [] as [Size; 0]);
        for (start, drift, active, expected) in [
            (live, None, true, target),
            (changed, None, true, changed),
            (live, Some(changed), true, changed),
            (live, None, false, live),
        ] {
            let mut ops = FakeAxOps {
                frame: start,
                clamp_on_move: drift,
                ..FakeAxOps::default()
            };
            let ok =
                crate::recovery::FittedRestore::position(&mut ops, &entry, live, target, || active)
                    .is_some_and(|pending| pending.expand(&mut ops, || active));
            assert_eq!(ok, expected == target);
            assert_eq!(ops.frame, expected);
            assert_eq!(ops.size_calls.len(), usize::from(ok));
        }
    }

    #[test]
    fn fitted_park_requires_current_exact_size_before_and_after_move() {
        let original = Rect::new(1520, 38, 1904, 1033);
        let target = Rect::new(-1199, 950, 1200, 800);
        let intermediate = Rect::new(1520, 38, 1200, 800);
        let mut hide = aero_platform::WindowHideOp {
            handle: PlatformWindowHandle(1),
            tx_gen: 3,
            topology_epoch: 1,
            method: aero_platform::HideMethod::CornerPark,
            park_position: Some(Point::new(target.x, target.y)),
            corner_attempt: None,
            resize_park: Some(aero_platform::backend::ResizePark {
                size: Size::new(1200, 800),
                pid: 11,
                process_start_time: 123,
                previous: Some(Rect::new(-1199, 915, 1200, 800)),
            }),
            restore_rect: original,
        };
        for frame in [
            original,
            intermediate,
            Rect::new(9, 9, 1200, 800),
            Rect::new(-1199, 915, 1200, 800),
        ] {
            let mut ops = FakeAxOps {
                frame,
                ..FakeAxOps::default()
            };
            let result = EuiSessionState::new().resize_and_park(
                &mut ops,
                &hide,
                target,
                SimInstant(0),
                || true,
            );
            if frame.x == -1199 {
                assert_eq!(ops.frame, target);
                assert!(matches!(
                    result,
                    AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { .. })
                ));
            } else {
                assert_eq!(ops.frame, frame);
                assert_eq!(ops.size_calls, [] as [Size; 0]);
                assert_eq!(ops.pos_calls, [] as [Point; 0]);
                assert!(matches!(result, AxGeometryExecOutcome::TransientFailure));
            }
        }
        if let Some(p) = &mut hide.resize_park {
            p.previous = None;
        }
        for (frame, unsupported, drift, stale, expected) in [
            (original, false, false, false, target),
            (original, true, false, false, original),
            (original, false, false, true, intermediate),
            (intermediate, false, false, false, target),
            (target, false, false, false, target),
            (
                original,
                false,
                true,
                false,
                Rect::new(-1199, 950, 1180, 800),
            ),
            (
                Rect::new(9, 9, 1200, 800),
                false,
                false,
                false,
                Rect::new(9, 9, 1200, 800),
            ),
        ] {
            let mut ops = FakeAxOps {
                frame,
                size_unsupported: unsupported,
                drift_on_first_move: drift,
                ..FakeAxOps::default()
            };
            let first = std::cell::Cell::new(true);
            let result = EuiSessionState::new().resize_and_park(
                &mut ops,
                &hide,
                target,
                SimInstant(0),
                || !stale || first.replace(false),
            );
            assert_eq!(ops.frame, expected);
            assert_eq!(
                matches!(
                    result,
                    AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { .. })
                ),
                expected == target
            );
            if stale || unsupported || frame == target {
                assert_eq!(ops.pos_calls, [] as [Point; 0]);
            }
        }
    }

    #[test]
    fn docking_reasserts_journaled_origin_without_resizing_after_appkit_clamp() {
        for (x, active, expected_y) in [(4871, true, 1048), (4871, false, 30), (100, true, 30)] {
            let mut ops = FakeAxOps {
                frame: Rect::new(1520, -99, 1424, 2513),
                clamp_on_move: Some(Rect::new(x, 30, 502, 941)),
                ..FakeAxOps::default()
            };
            let p = Point::new(4871, 1048);
            let result = EuiSessionState::new().park_across_screens(
                &mut ops,
                PlatformWindowHandle(1),
                2,
                p,
                SimInstant(1),
                || active,
            );
            assert_eq!(ops.frame, Rect::new(x, expected_y, 502, 941));
            assert_eq!(ops.size_calls, [] as [Size; 0]);
            assert_eq!(
                matches!(
                    result,
                    AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { .. })
                ),
                expected_y == 1048
            );
        }
    }

    #[test]
    fn error_classifier_discriminates_750ms_timeout_and_never_evicts_on_api_disabled() {
        assert_eq!(
            classify_ax_error(AxErrorCode::CannotComplete, 749_999),
            AxErrorDisposition::TransientError
        );
        assert_eq!(
            classify_ax_error(AxErrorCode::CannotComplete, 750_000),
            AxErrorDisposition::HungTimeout
        );
        assert_eq!(
            classify_ax_error(AxErrorCode::InvalidUIElement, 100),
            AxErrorDisposition::WindowGone
        );
        assert_eq!(
            classify_ax_error(AxErrorCode::ApiDisabled, 100),
            AxErrorDisposition::TransientError
        );
    }

    #[test]
    fn eui_preserves_pending_restore_across_consecutive_batches_and_runs_size_pos_size() {
        let mut ops = FakeAxOps {
            eui_value: true,
            fail_restore_times: 1,
            drift_on_first_move: true,
            ..FakeAxOps::default()
        };
        let mut eui = EuiSessionState::new();
        let h = PlatformWindowHandle(1);

        // Batch 1: disables EUI once, runs Size -> Pos -> Size (2nd size fixes move drift).
        eui.begin_frame_batch(&mut ops, SimInstant(1_000));
        assert_eq!(ops.get_eui_calls, 1);
        assert_eq!(ops.set_eui_log, vec![false]);
        let target = Rect::new(100, 25, 900, 700);
        let out = eui.apply_size_pos_size(&mut ops, h, 1, target, SimInstant(2_000));
        assert_eq!(
            out,
            AxGeometryExecOutcome::Apply(ApplyOutcome::Applied {
                handle: h,
                tx_gen: 1,
                observed_rect: target,
            })
        );
        assert_eq!(ops.size_calls.len(), 2);
        assert_eq!(ops.pos_calls, vec![Point::new(100, 25)]);

        // Before 100ms idle, restore waits; at 100ms idle, first restore times out -> PendingRestore!
        assert!(!eui.maybe_restore(&mut ops, SimInstant(50_000), false));
        assert!(!eui.maybe_restore(&mut ops, SimInstant(102_000), false));
        assert_eq!(eui.state(), EuiState::PendingRestore);

        // Batch 2 arrives while in `PendingRestore`: MUST NOT call `get_eui()` (which would read
        // `false` and forget the restore obligation!), and corner-park hide is position-only (`H6`).
        eui.begin_frame_batch(&mut ops, SimInstant(110_000));
        assert_eq!(ops.get_eui_calls, 1);
        let size_before_hide = ops.size_calls.len();
        let hide_out =
            eui.apply_corner_hide(&mut ops, h, 2, Point::new(1919, 1079), SimInstant(111_000));
        assert_eq!(
            hide_out,
            AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden {
                handle: h,
                tx_gen: 2,
            })
        );
        assert_eq!(ops.size_calls.len(), size_before_hide);

        // Forced restore on shutdown succeeds and returns FSM to `Idle` with EUI re-enabled!
        assert!(eui.maybe_restore(&mut ops, SimInstant(112_000), true));
        assert_eq!(eui.state(), EuiState::Idle);
        assert!(ops.eui_value);
    }
}
