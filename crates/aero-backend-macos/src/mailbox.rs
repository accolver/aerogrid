//! 2-Bucket Coalescing Per-PID AX Worker Mailbox (`TDD.md §7.2`, `H4`).
//!
//! - **Bucket 1 (`show_move`)** drains strictly BEFORE **Bucket 2 (`hide`)**.
//! - Per-handle monotonic `(topology_epoch, tx_gen)` prevents older ops from overwriting newer ops.
//! - Mutual exclusion per handle: queuing a newer `show_move` removes any pending `hide` for that
//!   handle and vice versa.
//! - Coalesced `FocusOp` retains strictly the highest `focus_gen`.
//! - Bounded control queue (`MAX_CONTROL_OPS = 64`) prevents unbounded memory growth on hung apps
//!   (`AGENTS.md §5.2`), surfacing overflow tokens cleanly so Brain never stalls.
//! - Atomic `remap_handle(old, new)` rewrites handles across all buckets and queued control ops
//!   for `experimental-native-tabs` (`TDD.md §7.3.2`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

use aero_platform::{
    CommandToken, FocusOp, NativeWindowStateOp, PlatformWindowHandle, RecoveryEntry, WindowHideOp,
    WindowShowMoveOp,
};

/// Hard cap on non-coalesced control operations per Per-PID worker mailbox (`AGENTS.md §5.2`).
pub const MAX_CONTROL_OPS: usize = 64;

/// Failure reason returned by [`WorkerMailbox::push_control`] (`H2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushControlError {
    /// Worker mailbox has already been marked stopped (app terminated or shutting down).
    Stopped,
    /// Bounded control queue (`MAX_CONTROL_OPS`) is full.
    Full,
}

/// Non-coalesced control operation routed to a Per-PID AX worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerControlOp {
    Close {
        token: CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    },
    FetchTitles {
        token: CommandToken,
        handles: Vec<PlatformWindowHandle>,
    },
    DumpDebug {
        token: CommandToken,
        handle: PlatformWindowHandle,
    },
    SetNativeState {
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    },
    RestoreBatch {
        entries: Vec<RecoveryEntry>,
    },
}

impl WorkerControlOp {
    #[must_use]
    pub const fn token(&self) -> Option<CommandToken> {
        match self {
            Self::Close { token, .. }
            | Self::FetchTitles { token, .. }
            | Self::DumpDebug { token, .. }
            | Self::SetNativeState { token, .. } => Some(*token),
            Self::RestoreBatch { .. } => None,
        }
    }
}

/// Drained priority-ordered work batch consumed by a Per-PID AX worker turn (`H4`).
///
/// Strict execution order:
/// 1. `restores` & `closes` (urgent lifecycle / clean-shutdown)
/// 2. `show_and_move` (Bucket 1 — unhide & position incoming windows first)
/// 3. `focus` (coalesced highest `focus_gen`, strictly AFTER same-PID unhide/move!)
/// 4. `native_states` (`AXFullScreen` / `AXMinimized`, after show/focus so chained cmds work!)
/// 5. `hides` (Bucket 2 — park outgoing windows last)
/// 6. `queries` (`FetchTitles`, `DumpDebug`)
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DrainedWorkerBatch {
    pub restores: Vec<Vec<RecoveryEntry>>,
    pub closes: Vec<(CommandToken, PlatformWindowHandle, bool)>,
    pub show_and_move: Vec<WindowShowMoveOp>,
    pub focus: Option<FocusOp>,
    pub native_states: Vec<(CommandToken, PlatformWindowHandle, NativeWindowStateOp)>,
    pub hides: Vec<WindowHideOp>,
    pub queries: Vec<WorkerControlOp>,
}

impl DrainedWorkerBatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.restores.is_empty()
            && self.closes.is_empty()
            && self.show_and_move.is_empty()
            && self.focus.is_none()
            && self.native_states.is_empty()
            && self.hides.is_empty()
            && self.queries.is_empty()
    }
}

/// 2-bucket coalescing Per-PID worker mailbox (`TDD.md §7.2`, `H4`).
#[derive(Debug)]
pub struct WorkerMailbox {
    show_move: BTreeMap<PlatformWindowHandle, WindowShowMoveOp>,
    hide: BTreeMap<PlatformWindowHandle, WindowHideOp>,
    latest_geo_order: BTreeMap<PlatformWindowHandle, (u64, u64)>,
    pending_focus: Option<FocusOp>,
    control: VecDeque<WorkerControlOp>,
    stopped: AtomicBool,
}

impl Default for WorkerMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerMailbox {
    #[must_use]
    pub fn new() -> Self {
        Self {
            show_move: BTreeMap::new(),
            hide: BTreeMap::new(),
            latest_geo_order: BTreeMap::new(),
            pending_focus: None,
            control: VecDeque::new(),
            stopped: AtomicBool::new(false),
        }
    }

    /// Marks the worker stopped so wakeups never re-enter `CFRunLoopRun()` (`TDD.md §7.2`).
    pub fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(crate) fn hide_is_current(&self, op: &WindowHideOp) -> bool {
        !self.is_stopped()
            && self.latest_geo_order.get(&op.handle) == Some(&(op.topology_epoch, op.tx_gen))
            && !self.show_move.contains_key(&op.handle)
            && !self.control.iter().any(|pending| {
                matches!(pending,
                WorkerControlOp::Close {handle,..} | WorkerControlOp::SetNativeState {handle,..}
                    if *handle == op.handle)
            })
    }

    /// Enqueues a Bucket 1 (`Show`/`Move`) op, dropping regressions in `(topology_epoch, tx_gen)`
    /// and canceling any superseded Bucket 2 (`Hide`) op for the same handle.
    pub fn push_show_move(&mut self, op: WindowShowMoveOp) -> bool {
        let key = (op.topology_epoch, op.tx_gen);
        if self
            .latest_geo_order
            .get(&op.handle)
            .is_some_and(|&prev| key < prev)
        {
            return false;
        }
        self.latest_geo_order.insert(op.handle, key);
        self.hide.remove(&op.handle);
        self.show_move.insert(op.handle, op);
        true
    }

    /// Enqueues a Bucket 2 (`Hide`) op, dropping regressions in `(topology_epoch, tx_gen)` and
    /// canceling any superseded Bucket 1 (`Show`/`Move`) op for the same handle.
    pub fn push_hide(&mut self, op: WindowHideOp) -> bool {
        let key = (op.topology_epoch, op.tx_gen);
        if self
            .latest_geo_order
            .get(&op.handle)
            .is_some_and(|&prev| key < prev)
        {
            return false;
        }
        self.latest_geo_order.insert(op.handle, key);
        self.show_move.remove(&op.handle);
        self.hide.insert(op.handle, op);
        true
    }

    /// Coalesces a `FocusOp` keeping strictly the highest `focus_gen` (`H4`).
    pub fn push_focus(&mut self, op: FocusOp) -> bool {
        if self
            .pending_focus
            .as_ref()
            .is_some_and(|prev| op.focus_gen < prev.focus_gen)
        {
            return false;
        }
        self.pending_focus = Some(op);
        true
    }

    /// Enqueues a bounded non-coalesced control op (`MAX_CONTROL_OPS = 64`).
    ///
    /// Rejects pushes immediately with [`PushControlError::Stopped`] if the worker is already
    /// stopped (`H2`), preventing lost tokens and leaked threads on concurrent app termination.
    /// On `Close(handle)`, immediately cancels any pending `show_move`/`hide` for `handle`; on
    /// `SetNativeState(handle)`, cancels any pending `hide` for `handle`.
    pub fn push_control(&mut self, op: WorkerControlOp) -> Result<(), PushControlError> {
        if self.is_stopped() {
            return Err(PushControlError::Stopped);
        }
        if self.control.len() >= MAX_CONTROL_OPS {
            return Err(PushControlError::Full);
        }
        match op {
            WorkerControlOp::Close { handle, .. } => {
                self.show_move.remove(&handle);
                self.hide.remove(&handle);
            }
            WorkerControlOp::SetNativeState { handle, .. } => {
                self.hide.remove(&handle);
            }
            WorkerControlOp::FetchTitles { .. }
            | WorkerControlOp::DumpDebug { .. }
            | WorkerControlOp::RestoreBatch { .. } => {}
        }
        self.control.push_back(op);
        Ok(())
    }

    /// Atomically transfers every queued op referencing `old_handle` onto `new_handle` during a
    /// macOS `experimental-native-tabs` swap (`TDD.md §7.3.2`, `H4`).
    pub fn remap_handle(
        &mut self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) {
        if old_handle == new_handle {
            return;
        }
        let old_order = self.latest_geo_order.remove(&old_handle);
        let old_show = self.show_move.remove(&old_handle);
        let old_hide = self.hide.remove(&old_handle);

        if let Some(mut show) = old_show {
            show.handle = new_handle;
            let _ = self.push_show_move(show);
        } else if let Some(mut hide) = old_hide {
            hide.handle = new_handle;
            let _ = self.push_hide(hide);
        } else if let Some(order) = old_order {
            let cur = self.latest_geo_order.entry(new_handle).or_insert((0, 0));
            if order > *cur {
                *cur = order;
            }
        }

        if let Some(ref mut focus) = self.pending_focus {
            if focus.target == Some(old_handle) {
                focus.target = Some(new_handle);
            }
        }

        for ctrl in &mut self.control {
            match ctrl {
                WorkerControlOp::Close { handle, .. }
                | WorkerControlOp::DumpDebug { handle, .. }
                | WorkerControlOp::SetNativeState { handle, .. } => {
                    if *handle == old_handle {
                        *handle = new_handle;
                    }
                }
                WorkerControlOp::FetchTitles { handles, .. } => {
                    for h in handles {
                        if *h == old_handle {
                            *h = new_handle;
                        }
                    }
                }
                WorkerControlOp::RestoreBatch { entries } => {
                    for entry in entries {
                        if entry.handle == old_handle {
                            entry.handle = new_handle;
                        }
                    }
                }
            }
        }
    }

    /// Removes per-handle ordering state when a window is permanently destroyed.
    pub fn forget_handle(&mut self, handle: PlatformWindowHandle) {
        self.show_move.remove(&handle);
        self.hide.remove(&handle);
        self.latest_geo_order.remove(&handle);
    }

    /// Drains all queued work into the canonical priority-ordered [`DrainedWorkerBatch`].
    pub fn drain_batch(&mut self) -> DrainedWorkerBatch {
        let mut batch = DrainedWorkerBatch {
            show_and_move: self.show_move.values().cloned().collect(),
            focus: self.pending_focus.take(),
            hides: self.hide.values().cloned().collect(),
            ..DrainedWorkerBatch::default()
        };
        self.show_move.clear();
        self.hide.clear();

        while let Some(op) = self.control.pop_front() {
            match op {
                WorkerControlOp::RestoreBatch { entries } => batch.restores.push(entries),
                WorkerControlOp::Close {
                    token,
                    handle,
                    quit_if_last,
                } => batch.closes.push((token, handle, quit_if_last)),
                WorkerControlOp::SetNativeState { token, handle, op } => {
                    batch.native_states.push((token, handle, op));
                }
                other @ (WorkerControlOp::FetchTitles { .. }
                | WorkerControlOp::DumpDebug { .. }) => batch.queries.push(other),
            }
        }
        batch
    }

    /// Drains all queued control ops returning their `(token, is_fetch_titles)` metadata when a
    /// worker is terminated or unavailable so Brain never stalls 1.5 s awaiting lost tokens (`C5`).
    pub fn drain_cancelled_control_tokens(&mut self) -> Vec<(CommandToken, bool)> {
        let mut out = Vec::new();
        while let Some(op) = self.control.pop_front() {
            if let Some(tok) = op.token() {
                let is_fetch = matches!(op, WorkerControlOp::FetchTitles { .. });
                out.push((tok, is_fetch));
            }
        }
        out
    }

    /// Removes a specific control op by `token` (used if waking the worker fails immediately, `C5`).
    pub fn remove_control_by_token(&mut self, token: CommandToken) -> bool {
        if let Some(pos) = self.control.iter().position(|op| op.token() == Some(token)) {
            let _ = self.control.remove(pos);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use aero_platform::{HideMethod, Point, Rect};

    use super::*;

    fn show(h: u64, epoch: u64, tx: u64) -> WindowShowMoveOp {
        WindowShowMoveOp {
            handle: PlatformWindowHandle(h),
            tx_gen: tx,
            topology_epoch: epoch,
            unhide: true,
            target_rect: Rect::new(0, 25, 800, 600),
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }
    }

    fn hide(h: u64, epoch: u64, tx: u64) -> WindowHideOp {
        WindowHideOp {
            handle: PlatformWindowHandle(h),
            tx_gen: tx,
            topology_epoch: epoch,
            method: HideMethod::CornerPark,
            corner_attempt: None,
            resize_park: None,
            park_position: Some(Point::new(1919, 1079)),
            restore_rect: Rect::new(0, 25, 800, 600),
        }
    }

    #[test]
    fn docking_drained_hide_loses_write_authority_after_show_remap_or_stop() {
        let mut mb = WorkerMailbox::new();
        let op = hide(1, 2, 3);
        assert!(mb.push_hide(op.clone()));
        assert_eq!(mb.drain_batch().hides, std::slice::from_ref(&op));
        assert!(mb.hide_is_current(&op));
        assert!(mb.push_show_move(show(1, 2, 4)));
        assert!(!mb.hide_is_current(&op));
        let newer = hide(1, 2, 5);
        assert!(mb.push_hide(newer.clone()));
        mb.remap_handle(newer.handle, PlatformWindowHandle(2));
        assert!(!mb.hide_is_current(&newer));
        let remapped = hide(2, 2, 5);
        assert!(mb.hide_is_current(&remapped));
        mb.mark_stopped();
        assert!(!mb.hide_is_current(&remapped));
    }

    #[test]
    fn mailbox_enforces_monotonic_tx_gen_mutual_exclusion_and_bounded_control_cap() {
        let mut mb = WorkerMailbox::new();

        // Newer show cancels older hide; stale older hide is rejected!
        assert!(mb.push_hide(hide(1, 1, 2)));
        assert!(mb.push_show_move(show(1, 1, 3)));
        assert!(!mb.push_hide(hide(1, 1, 1)));

        // Focus coalesces to highest focus_gen.
        assert!(mb.push_focus(FocusOp {
            target: Some(PlatformWindowHandle(1)),
            focus_gen: 5,
            raise: true,
        }));
        assert!(!mb.push_focus(FocusOp {
            target: Some(PlatformWindowHandle(2)),
            focus_gen: 4,
            raise: true,
        }));

        // Close cancels pending geometry op for handle 2.
        assert!(mb.push_show_move(show(2, 1, 1)));
        assert!(
            mb.push_control(WorkerControlOp::Close {
                token: CommandToken(9),
                handle: PlatformWindowHandle(2),
                quit_if_last: false,
            })
            .is_ok()
        );

        let batch = mb.drain_batch();
        assert_eq!(batch.show_and_move.len(), 1);
        assert_eq!(batch.show_and_move[0].handle, PlatformWindowHandle(1));
        assert_eq!(batch.hides, []);
        assert_eq!(batch.focus.map(|f| f.focus_gen), Some(5));
        assert_eq!(batch.closes.len(), 1);
        assert_eq!(batch.closes[0].1, PlatformWindowHandle(2));

        // Control queue enforces MAX_CONTROL_OPS cap without OOM.
        for i in 0..MAX_CONTROL_OPS {
            assert!(
                mb.push_control(WorkerControlOp::DumpDebug {
                    token: CommandToken(i as u64 + 1),
                    handle: PlatformWindowHandle(1),
                })
                .is_ok()
            );
        }
        let overflow = mb.push_control(WorkerControlOp::DumpDebug {
            token: CommandToken(999),
            handle: PlatformWindowHandle(1),
        });
        assert_eq!(overflow, Err(PushControlError::Full));
    }

    #[test]
    fn mailbox_remap_handle_rewrites_all_buckets_focus_and_controls() {
        let mut mb = WorkerMailbox::new();
        let old = PlatformWindowHandle(10);
        let new = PlatformWindowHandle(20);
        assert!(mb.push_show_move(show(10, 1, 5)));
        assert!(mb.push_focus(FocusOp {
            target: Some(old),
            focus_gen: 7,
            raise: true,
        }));
        assert!(
            mb.push_control(WorkerControlOp::FetchTitles {
                token: CommandToken(3),
                handles: vec![old, PlatformWindowHandle(30)],
            })
            .is_ok()
        );

        mb.remap_handle(old, new);
        let batch = mb.drain_batch();
        assert_eq!(batch.show_and_move.len(), 1);
        assert_eq!(batch.show_and_move[0].handle, new);
        assert_eq!(batch.focus.and_then(|f| f.target), Some(new));
        assert_eq!(
            batch.queries,
            vec![WorkerControlOp::FetchTitles {
                token: CommandToken(3),
                handles: vec![new, PlatformWindowHandle(30)],
            }]
        );
    }

    #[test]
    fn mailbox_set_native_state_cancels_hide_remaps_and_rejects_when_stopped() {
        let mut mb = WorkerMailbox::new();
        let old = PlatformWindowHandle(40);
        let new = PlatformWindowHandle(41);

        assert!(mb.push_hide(hide(40, 1, 1)));
        assert_eq!(
            mb.push_control(WorkerControlOp::SetNativeState {
                token: CommandToken(11),
                handle: old,
                op: NativeWindowStateOp::SetFullscreen(Some(true)),
            }),
            Ok(())
        );
        mb.remap_handle(old, new);
        let batch = mb.drain_batch();
        assert!(
            batch.hides.is_empty(),
            "SetNativeState MUST cancel queued hide for the same handle"
        );
        assert_eq!(
            batch.native_states,
            vec![(
                CommandToken(11),
                new,
                NativeWindowStateOp::SetFullscreen(Some(true))
            )]
        );

        // Once stopped, `push_control` MUST reject with `Stopped` (`H2`), and `drain_cancelled_control_tokens`
        // returns any previously queued tokens cleanly.
        assert_eq!(
            mb.push_control(WorkerControlOp::SetNativeState {
                token: CommandToken(12),
                handle: new,
                op: NativeWindowStateOp::Minimize,
            }),
            Ok(())
        );
        mb.mark_stopped();
        assert_eq!(
            mb.push_control(WorkerControlOp::DumpDebug {
                token: CommandToken(13),
                handle: new,
            }),
            Err(PushControlError::Stopped)
        );
        assert_eq!(
            mb.drain_cancelled_control_tokens(),
            vec![(CommandToken(12), false)]
        );
    }
}
