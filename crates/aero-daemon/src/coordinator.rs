//! Off-Brain Non-Blocking `PlanCoordinator` (`TDD.md §6.2.3`, `§10.2`).
//!
//! Coordinates 3-stage layout execution without blocking the Brain actor or OS workers on `wal_seq`:
//! - **Stage A:** Dispatches `show_and_move` immediately AND enqueues Phase-1 atomic WAL commit
//!   whenever `plan.hides` is non-empty.
//! - **Stage B:** Gates `dispatch_hide_and_focus` (with hides) on WAL `Ok` (within bounded timeout:
//!   `50 ms` Unix / `250 ms` Windows) + bounded `<= 16 ms` arrival barrier. On WAL failure/timeout,
//!   **fail-safe**: ABORTS Stage B hides (never hides windows without WAL coverage!) and emits
//!   [`ApplyOutcome::WalFailed`].
//! - **Stage C:** Dispatches `dispatch_warp_pointer` after target frames land, and runs a
//!   non-blocking Phase-2 WAL prune removing newly visible windows from `recovery.json`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aero_platform::{
    ApplyOutcome, DesiredLayoutPlan, PlatformBackend, PlatformWindowHandle, RecoveryEntry,
    RestoreSummary,
};

use crate::wal::{WAL_SCHEMA_VERSION, WalDocument, WalMonitorEntry, WalPayload, WalWriter};

/// Default WAL gate timeout (`50 ms` on Unix, `250 ms` on Windows per `TDD.md §6.2.3`).
#[cfg(target_os = "windows")]
pub const DEFAULT_WAL_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(not(target_os = "windows"))]
pub const DEFAULT_WAL_TIMEOUT: Duration = Duration::from_millis(50);

/// Bounded Phase-1/2 arrival barrier so fast incoming windows render before outgoing hides
/// without allowing a hung incoming app to stall hiding (`<= 16 ms`, `TDD.md §6.2.3`).
pub const DEFAULT_ARRIVAL_BARRIER: Duration = Duration::from_millis(16);

/// Configuration for [`PlanCoordinator`].
#[derive(Debug, Clone)]
pub struct PlanCoordinatorConfig {
    pub wal_timeout: Duration,
    pub arrival_barrier: Duration,
    pub daemon_pid: u32,
    pub os_boot_id: String,
}

impl Default for PlanCoordinatorConfig {
    fn default() -> Self {
        Self {
            wal_timeout: DEFAULT_WAL_TIMEOUT,
            arrival_barrier: DEFAULT_ARRIVAL_BARRIER,
            daemon_pid: std::process::id(),
            os_boot_id: crate::wal::current_os_boot_id(),
        }
    }
}

/// Off-Brain plan stager & active recovery-entry tracker (`TDD.md §6.2.3`, `§10.2`).
///
/// Serializes async plan staging via an internal async mutex and tracks `latest_plan_id` so
/// rapid workspace switches can NEVER overtake each other, hide a newly visible window, or
/// overwrite `recovery.json` with a stale `wal_seq`.
pub struct PlanCoordinator {
    backend: Arc<dyn PlatformBackend>,
    wal: Arc<dyn WalWriter>,
    config: PlanCoordinatorConfig,
    /// Authoritative set of currently hidden windows persisted to `recovery.json`.
    hidden_entries: Mutex<BTreeMap<PlatformWindowHandle, RecoveryEntry>>,
    /// Highest `plan_id` accepted by the Brain; supersedes older queued plans.
    latest_plan_id: AtomicU64,
    /// Set once clean shutdown begins so queued/in-flight `execute_plan_async` tasks abort cleanly
    /// instead of racing Step-5 recovery or WAL deletion (`H1`).
    shutting_down: AtomicBool,
    /// Serializes off-Brain async plan staging so Stage B/C never reorder across plans.
    stage_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for PlanCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanCoordinator")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl PlanCoordinator {
    #[must_use]
    pub fn new(
        backend: Arc<dyn PlatformBackend>,
        wal: Arc<dyn WalWriter>,
        config: PlanCoordinatorConfig,
    ) -> Self {
        Self {
            backend,
            wal,
            config,
            hidden_entries: Mutex::new(BTreeMap::new()),
            latest_plan_id: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            stage_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Records the newest `plan_id` immediately on submission so any older in-flight async plan
    /// knows it has been superseded and skips stale Stage B hides / Stage C warps.
    pub fn mark_latest_plan_id(&self, plan_id: u64) {
        self.latest_plan_id.fetch_max(plan_id, Ordering::AcqRel);
    }

    /// Snapshot of currently hidden recovery entries (used for clean-shutdown restoration).
    #[must_use]
    pub fn current_recovery_entries(&self) -> Vec<RecoveryEntry> {
        self.hidden_entries
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Removes destroyed or unmanaged handles from the active WAL map.
    pub fn forget_handle(&self, handle: PlatformWindowHandle) {
        if let Ok(mut guard) = self.hidden_entries.lock() {
            let _ = guard.remove(&handle);
        }
    }

    /// Remaps an active recovery entry handle (e.g., native tab `CGWindowID` remap) and persists
    /// the updated WAL if that handle was hidden.
    pub fn remap_handle(
        &self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) {
        let updated = {
            let Ok(mut guard) = self.hidden_entries.lock() else {
                return;
            };
            if let Some(mut entry) = guard.remove(&old_handle) {
                entry.handle = new_handle;
                guard.insert(new_handle, entry);
                Some(guard.values().cloned().collect::<Vec<_>>())
            } else {
                None
            }
        };
        if let Some(entries) = updated {
            self.write_pruned_snapshot(entries, wal_seq, monitors, now_ms);
        }
    }

    /// Prunes all tracked hidden entries and writes an empty WAL (used by `enable off`).
    pub fn prune_all_hidden(&self, wal_seq: u64, monitors: Vec<WalMonitorEntry>, now_ms: u64) {
        let had_any = {
            let Ok(mut guard) = self.hidden_entries.lock() else {
                return;
            };
            let was_non_empty = !guard.is_empty();
            guard.clear();
            was_non_empty
        };
        if had_any {
            self.write_pruned_snapshot(Vec::new(), wal_seq, monitors, now_ms);
        }
    }

    /// Marks the coordinator shutting down and awaits completion of any currently staged async
    /// plan (`stage_lock`) so clean shutdown cannot race an in-flight or queued Stage B hide (`C4`, `H1`).
    pub async fn wait_in_flight_idle(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let _guard = self.stage_lock.lock().await;
    }

    /// Dispatches a deferred native window-state RPC strictly AFTER any in-flight Stage A/B plan
    /// finishes holding `stage_lock` (`H1`).
    pub async fn dispatch_native_window_state_serialized(
        &self,
        token: aero_platform::CommandToken,
        handle: PlatformWindowHandle,
        op: aero_platform::NativeWindowStateOp,
    ) {
        let _guard = self.stage_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.backend
            .set_native_window_state_async(token, handle, op);
    }

    /// Clean-shutdown synchronous restore (`TDD.md §10.2` Layer 3).
    #[must_use]
    pub fn restore_all_windows_blocking(&self, timeout: Duration) -> RestoreSummary {
        let entries = self.current_recovery_entries();
        if entries.is_empty() {
            return RestoreSummary {
                restored: 0,
                failed: 0,
            };
        }
        self.backend.restore_all_windows_blocking(&entries, timeout)
    }

    /// Deterministic synchronous staging for L4 `SimClock` tests (zero wall-clock sleeps).
    pub fn execute_plan_sync(
        &self,
        plan: DesiredLayoutPlan,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) -> Vec<ApplyOutcome> {
        let mut outcomes = Vec::new();
        let has_hides = !plan.hides.is_empty();
        let unhidden_handles = collect_unhidden_handles(&plan);

        // Stage A: Show/Move dispatches immediately!
        if !plan.show_and_move.is_empty() {
            self.backend
                .dispatch_show_and_move(plan.plan_id, plan.show_and_move);
        }

        // Phase-1 WAL gate BEFORE Stage B Hides (fail-safe: abort hides if WAL fails!).
        let hides_allowed = if has_hides {
            match self.commit_wal_with_new_hides(
                plan.wal_seq,
                &plan.recovery_entries,
                &monitors,
                now_ms,
            ) {
                Ok(()) => true,
                Err(reason) => {
                    outcomes.push(ApplyOutcome::WalFailed {
                        plan_id: plan.plan_id,
                        wal_seq: plan.wal_seq,
                        reason,
                    });
                    false
                }
            }
        } else {
            true
        };

        // Stage B: Hides (only when WAL confirmed!) + Focus.
        if hides_allowed {
            if has_hides || plan.focus.is_some() {
                self.backend
                    .dispatch_hide_and_focus(plan.plan_id, plan.hides, plan.focus);
            }
        } else if let Some(focus) = plan.focus {
            // Even when hides abort fail-safe on WAL error, never starve focus dispatch.
            self.backend
                .dispatch_hide_and_focus(plan.plan_id, Vec::new(), Some(focus));
        }

        // Stage C: Pointer warp after target frame/focus dispatch.
        if let Some(point) = plan.warp_pointer {
            self.backend.dispatch_warp_pointer(plan.plan_id, point);
        }

        // Phase-2 follow-up WAL prune removing newly unhidden windows (non-fatal if prune fails).
        if !unhidden_handles.is_empty() {
            self.prune_handles_and_write(&unhidden_handles, plan.wal_seq, monitors, now_ms);
        }

        outcomes
    }

    /// Real off-Brain Tokio async plan staging (`TDD.md §6.2.3`).
    ///
    /// Serialized via `stage_lock` and guarded by `latest_plan_id` so concurrent workspace switches
    /// can NEVER overtake each other, hide newly visible windows, or write stale WAL sequences.
    pub async fn execute_plan_async(
        self: Arc<Self>,
        plan: DesiredLayoutPlan,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) -> Vec<ApplyOutcome> {
        self.mark_latest_plan_id(plan.plan_id);
        let _stage_guard = self.stage_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst)
            || self.latest_plan_id.load(Ordering::Acquire) > plan.plan_id
        {
            return Vec::new();
        }

        let mut outcomes = Vec::new();
        let has_shows = !plan.show_and_move.is_empty();
        let has_hides = !plan.hides.is_empty();
        let unhidden_handles = collect_unhidden_handles(&plan);

        let wal_cancelled = Arc::new(AtomicBool::new(false));
        let wal_future = if has_hides {
            let wal_doc = self.prepare_wal_doc_with_hides(
                plan.wal_seq,
                &plan.recovery_entries,
                &monitors,
                now_ms,
            );
            let wal = Arc::clone(&self.wal);
            let cancelled = Arc::clone(&wal_cancelled);
            Some(tokio::task::spawn_blocking(move || {
                if cancelled.load(Ordering::Acquire) {
                    return Err("WAL commit cancelled after timeout".to_owned());
                }
                let doc = wal_doc?;
                if cancelled.load(Ordering::Acquire) {
                    return Err("WAL commit cancelled after timeout".to_owned());
                }
                wal.write_wal(&doc).map_err(|e| e.to_string())?;
                Ok::<WalDocument, String>(doc)
            }))
        } else {
            None
        };

        if has_shows {
            self.backend
                .dispatch_show_and_move(plan.plan_id, plan.show_and_move);
        }

        if has_shows
            && has_hides
            && !self.config.arrival_barrier.is_zero()
            && self.latest_plan_id.load(Ordering::Acquire) == plan.plan_id
        {
            tokio::time::sleep(self.config.arrival_barrier).await;
        }

        let superseded = self.shutting_down.load(Ordering::SeqCst)
            || self.latest_plan_id.load(Ordering::Acquire) > plan.plan_id;
        let hides_allowed = self
            .await_wal_stage_async(
                wal_future,
                &wal_cancelled,
                superseded,
                (plan.plan_id, plan.wal_seq),
                &plan.recovery_entries,
                &mut outcomes,
            )
            .await;

        if !superseded
            && !self.shutting_down.load(Ordering::SeqCst)
            && self.latest_plan_id.load(Ordering::Acquire) == plan.plan_id
        {
            if hides_allowed {
                if has_hides || plan.focus.is_some() {
                    self.backend
                        .dispatch_hide_and_focus(plan.plan_id, plan.hides, plan.focus);
                }
            } else if let Some(focus) = plan.focus {
                self.backend
                    .dispatch_hide_and_focus(plan.plan_id, Vec::new(), Some(focus));
            }

            if let Some(point) = plan.warp_pointer {
                self.backend.dispatch_warp_pointer(plan.plan_id, point);
            }
        }

        if !unhidden_handles.is_empty() && !self.shutting_down.load(Ordering::SeqCst) {
            let this = Arc::clone(&self);
            let wal_seq = plan.wal_seq;
            let _ = tokio::task::spawn_blocking(move || {
                this.prune_handles_and_write(&unhidden_handles, wal_seq, monitors, now_ms);
            })
            .await;
        }

        outcomes
    }

    async fn await_wal_stage_async(
        &self,
        wal_future: Option<tokio::task::JoinHandle<Result<WalDocument, String>>>,
        wal_cancelled: &AtomicBool,
        superseded: bool,
        (plan_id, wal_seq): (u64, u64),
        recovery_entries: &[RecoveryEntry],
        outcomes: &mut Vec<ApplyOutcome>,
    ) -> bool {
        match wal_future {
            None => !superseded,
            Some(_) if superseded => {
                wal_cancelled.store(true, Ordering::Release);
                false
            }
            Some(handle) => match tokio::time::timeout(self.config.wal_timeout, handle).await {
                Ok(Ok(Ok(_doc))) => {
                    if self.latest_plan_id.load(Ordering::Acquire) > plan_id {
                        false
                    } else {
                        self.commit_hidden_entries_in_memory(recovery_entries);
                        true
                    }
                }
                Ok(Ok(Err(reason))) => {
                    outcomes.push(ApplyOutcome::WalFailed {
                        plan_id,
                        wal_seq,
                        reason,
                    });
                    false
                }
                Ok(Err(join_err)) => {
                    outcomes.push(ApplyOutcome::WalFailed {
                        plan_id,
                        wal_seq,
                        reason: format!("WAL worker panicked/cancelled: {join_err}"),
                    });
                    false
                }
                Err(_elapsed) => {
                    wal_cancelled.store(true, Ordering::Release);
                    outcomes.push(ApplyOutcome::WalFailed {
                        plan_id,
                        wal_seq,
                        reason: format!(
                            "WAL commit exceeded bounded timeout ({}ms)",
                            self.config.wal_timeout.as_millis()
                        ),
                    });
                    false
                }
            },
        }
    }

    fn prepare_wal_doc_with_hides(
        &self,
        wal_seq: u64,
        new_entries: &[RecoveryEntry],
        monitors: &[WalMonitorEntry],
        now_ms: u64,
    ) -> Result<WalDocument, String> {
        let mut merged = self
            .hidden_entries
            .lock()
            .map(|g| g.clone())
            .map_err(|_| "hidden_entries mutex poisoned".to_owned())?;
        for entry in new_entries {
            merged.insert(entry.handle, entry.clone());
        }
        let payload = WalPayload {
            schema_version: WAL_SCHEMA_VERSION,
            daemon_pid: self.config.daemon_pid,
            os_boot_id: self.config.os_boot_id.clone(),
            wal_seq,
            updated_at_ms: now_ms,
            monitors: monitors.to_vec(),
            entries: merged.into_values().collect(),
        };
        WalDocument::seal(payload).map_err(|e| e.to_string())
    }

    fn commit_hidden_entries_in_memory(&self, new_entries: &[RecoveryEntry]) {
        if let Ok(mut guard) = self.hidden_entries.lock() {
            for entry in new_entries {
                guard.insert(entry.handle, entry.clone());
            }
        }
    }

    fn commit_wal_with_new_hides(
        &self,
        wal_seq: u64,
        new_entries: &[RecoveryEntry],
        monitors: &[WalMonitorEntry],
        now_ms: u64,
    ) -> Result<(), String> {
        let doc = self.prepare_wal_doc_with_hides(wal_seq, new_entries, monitors, now_ms)?;
        self.wal.write_wal(&doc).map_err(|e| e.to_string())?;
        self.commit_hidden_entries_in_memory(new_entries);
        Ok(())
    }

    fn prune_handles_and_write(
        &self,
        handles: &[PlatformWindowHandle],
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) {
        let Ok(mut guard) = self.hidden_entries.lock() else {
            return;
        };
        let mut changed = false;
        for h in handles {
            if guard.remove(h).is_some() {
                changed = true;
            }
        }
        if !changed {
            return;
        }
        let entries: Vec<RecoveryEntry> = guard.values().cloned().collect();
        drop(guard);
        self.write_pruned_snapshot(entries, wal_seq, monitors, now_ms);
    }

    fn write_pruned_snapshot(
        &self,
        entries: Vec<RecoveryEntry>,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) {
        let payload = WalPayload {
            schema_version: WAL_SCHEMA_VERSION,
            daemon_pid: self.config.daemon_pid,
            os_boot_id: self.config.os_boot_id.clone(),
            wal_seq,
            updated_at_ms: now_ms,
            monitors,
            entries,
        };
        if let Ok(doc) = WalDocument::seal(payload) {
            let _ = self.wal.prune_wal(&doc);
        }
    }
}

fn collect_unhidden_handles(plan: &DesiredLayoutPlan) -> Vec<PlatformWindowHandle> {
    plan.show_and_move
        .iter()
        .filter(|op| op.unhide)
        .map(|op| op.handle)
        .collect()
}
