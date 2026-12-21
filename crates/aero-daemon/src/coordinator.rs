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

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod timing;

#[cfg(test)]
mod loaded_x11;

struct WalJob {
    handle: tokio::task::JoinHandle<Result<WalDocument, String>>,
    trace: Option<Arc<timing::Attempt>>,
    sample: Option<Arc<crate::loaded::Attempt>>,
}

struct ActiveDispatch {
    slot: Arc<crate::loaded::DispatchSlot>,
    counts: crate::loaded::DispatchCounts,
}

impl ActiveDispatch {
    fn kwin_return(&self, current: impl FnOnce() -> bool) {
        let end = Instant::now();
        self.slot.finish_kwin_return(self.counts, end, current());
    }

    fn observe(
        active: Option<&Self>,
        admit: impl Fn() -> bool,
        dispatch: impl FnOnce(&dyn Fn() -> bool) -> bool,
        current: impl FnOnce() -> bool,
    ) -> bool {
        let Some(active) = active else {
            return dispatch(&admit);
        };
        // The backend borrows the callback only for this synchronous call.
        let witness = std::cell::Cell::new(None);
        let accepted = dispatch(&|| {
            let ok = admit();
            if witness.replace(Some(ok)).is_some() {
                active.slot.invalidate();
            }
            ok
        });
        let end = Instant::now();
        let current = current();
        let admit = crate::loaded::AdmitState {
            called: witness.get().is_some(),
            ok: witness.get() == Some(true),
        };
        active
            .slot
            .finish_return(active.counts, admit, accepted, current, end);
        accepted
    }
}

#[test]
fn disabled_dispatch_observer_forwards_admission_without_sampling_authority() {
    for allowed in [true, false] {
        let result = ActiveDispatch::observe(
            None,
            || allowed,
            |admit| admit(),
            || panic!("disabled probe read return authority"),
        );
        assert_eq!(result, allowed);
    }
}

#[test]
fn inconsistent_admission_invalidates_the_probe_without_changing_backend_results() {
    for (calls, accepted) in [(2, true), (1, false), (0, true)] {
        let (store, _) = crate::loaded::Store::with_gnome_chords(true);
        assert!(store.wayland_origin.set(Instant::now()).is_ok());
        let active = ActiveDispatch {
            slot: store
                .reserve_dispatch(206, 1, 1, 1)
                .unwrap_or_else(|| panic!("slot")),
            counts: crate::loaded::DispatchCounts {
                hides: 50,
                ..Default::default()
            },
        };
        let result = ActiveDispatch::observe(
            Some(&active),
            || true,
            |admit| {
                for _ in 0..calls {
                    assert!(admit());
                }
                accepted
            },
            || true,
        );
        assert_eq!(result, accepted);
        assert!(store.is_invalid(), "calls={calls} accepted={accepted}");
    }
}

enum StageDispatch {
    None,
    Show(ActiveDispatch),
    Hide(ActiveDispatch),
}

impl StageDispatch {
    fn show(&self) -> Option<&ActiveDispatch> {
        match self {
            Self::Show(active) => Some(active),
            Self::None | Self::Hide(_) => None,
        }
    }

    fn hide(&self) -> Option<&ActiveDispatch> {
        match self {
            Self::Hide(active) => Some(active),
            Self::None | Self::Show(_) => None,
        }
    }
}

#[derive(Clone, Copy)]
struct FinishTelemetry<'a> {
    trace: Option<&'a timing::Attempt>,
    sample: Option<&'a crate::loaded::Attempt>,
    hide_dispatch: Option<&'a ActiveDispatch>,
}

struct StagedPlanState {
    plan: DesiredLayoutPlan,
    gnome_epoch: Option<u64>,
    focus_lifetime: Option<[u32; 4]>,
    monitors: Vec<WalMonitorEntry>,
    now_ms: u64,
    unhidden_handles: Vec<PlatformWindowHandle>,
    staged_dispatch: StageDispatch,
}

use aero_platform::{
    ApplyOutcome, DesiredLayoutPlan, HideMethod, PlatformBackend, PlatformWindowHandle,
    RecoveryEntry, RestoreSummary,
};

use crate::wal::{WAL_SCHEMA_VERSION, WalDocument, WalMonitorEntry, WalPayload, WalWriter};
use aero_platform::backend::WalFailure;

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

#[derive(Clone)]
struct TrackedEntry {
    entry: RecoveryEntry,
    park_seq: u64,
    // A handle remap retires receipts, not the obligation to restore.
    gnome_admitted: bool,
    pending_hide: Option<(u64, u64)>,
    pending_show: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Copy)]
pub enum ShowEvidence {
    KWinRestored {
        hide_gen: u64,
        pid: u32,
        start: u64,
    },
    GnomeFrame {
        pid: u32,
        start: u64,
    },
    Minimized,
    Corner(aero_platform::Rect),
    X11Viewable {
        pid: u32,
        start: u64,
        lifetime: Option<[u32; 4]>,
    },
}

/// A candidate release. Revalidated after preceding FIFO operations complete.
#[derive(Debug, Clone)]
pub struct ShowReceipt {
    pub handle: PlatformWindowHandle,
    pub tx_gen: u64,
    pub topology_epoch: u64,
    pub evidence: ShowEvidence,
    pub monitors: Vec<WalMonitorEntry>,
    pub wal_seq: u64,
    pub now_ms: u64,
}

#[derive(Debug, Clone)]
pub struct RetirementReceipt {
    pub lifetime: Option<[u32; 4]>,
    pub handle: PlatformWindowHandle,
    pub pid: u32,
    pub start: u64,
    pub wal_seq: u64,
    pub monitors: Vec<WalMonitorEntry>,
    pub now_ms: u64,
}

/// Off-Brain plan stager & active recovery-entry tracker (`TDD.md §6.2.3`, `§10.2`).
///
/// Serializes async plan staging via an internal async mutex and tracks `latest_plan_id` so
/// rapid workspace switches can NEVER overtake each other, hide a newly visible window, or
/// overwrite `recovery.json` with a stale `wal_seq`.
pub struct PlanCoordinator {
    pub(crate) loaded: Option<Arc<crate::loaded::Store>>,
    timings: Option<timing::History>,
    backend: Arc<dyn PlatformBackend>,
    wal: Arc<dyn WalWriter>,
    config: PlanCoordinatorConfig,
    /// Authoritative set of currently hidden windows persisted to `recovery.json`.
    hidden_entries: Mutex<BTreeMap<PlatformWindowHandle, TrackedEntry>>,
    /// Bounded ring of recent native-tab handle remaps `(watermark_plan_id, old, new)` applied
    /// strictly to queued plans where `plan.plan_id <= watermark_plan_id` (`C5`, Review #2 `H2`).
    recent_remaps: Mutex<VecDeque<(u64, PlatformWindowHandle, PlatformWindowHandle)>>,
    /// Highest `plan_id` accepted by the Brain; supersedes older queued plans.
    latest_plan_id: AtomicU64,
    last_gnome_flush: AtomicU64,
    /// Set once clean shutdown begins so queued/in-flight `execute_plan_async` tasks abort cleanly
    /// instead of racing Step-5 recovery or WAL deletion (`H1`).
    shutting_down: AtomicBool,
    /// Serializes off-Brain async plan staging so Stage B/C never reorder across plans.
    stage_lock: Arc<tokio::sync::Mutex<()>>,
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
            loaded: None,
            timings: None,
            backend,
            wal,
            config,
            hidden_entries: Mutex::new(BTreeMap::new()),
            recent_remaps: Mutex::new(VecDeque::new()),
            latest_plan_id: AtomicU64::new(0),
            last_gnome_flush: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            stage_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    #[must_use]
    pub fn with_wal_timings(mut self) -> Self {
        self.timings = Some(timing::History::default());
        self
    }

    #[must_use]
    pub fn with_gnome_wal_timings(mut self) -> Self {
        self.timings = Some(timing::History::gnome());
        self
    }

    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn with_kwin_wal_timings(
        mut self,
        trace: Arc<aero_backend_linux_wayland::kde::KwinWalTrace>,
    ) -> Self {
        self.timings = Some(timing::History::kwin(trace));
        self
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn kwin_trace_epoch(&self) -> u64 {
        self.timings.as_ref().map_or(0, timing::History::epoch)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn kwin_debug_enabled(&self) -> Option<&AtomicBool> {
        self.timings
            .as_ref()
            .filter(|h| h.is_kwin())
            .map(|h| &h.enabled)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn kwin_wal_timings(&self) -> Option<String> {
        self.timings.as_ref()?.kwin_snapshot()
    }

    pub(crate) fn append_wal_timings(&self, handle: PlatformWindowHandle, out: &mut String) {
        if let Some(history) = &self.timings {
            history.append(Some(handle), out);
        }
    }

    pub(crate) fn gnome_wal_timings(&self) -> Option<String> {
        let mut snapshot = String::new();
        let history = self.timings.as_ref()?;
        history.append(None, &mut snapshot);
        history.append_decisions(&mut snapshot);
        Some(snapshot)
    }

    /// Records the newest `plan_id` immediately on submission so any older in-flight async plan
    /// knows it has been superseded and skips stale Stage B hides / Stage C warps.
    pub fn mark_latest_plan_id(&self, plan_id: u64) {
        self.latest_plan_id.fetch_max(plan_id, Ordering::AcqRel);
    }

    fn admit_plan(&self, plan_id: u64) -> bool {
        !self.shutting_down.load(Ordering::Acquire)
            && self
                .latest_plan_id
                .compare_exchange(plan_id, plan_id, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    pub async fn query_gnome_pointer(
        &self,
        epoch: u64,
        plan_id: u64,
        flushed: bool,
        token: aero_platform::CommandToken,
    ) -> bool {
        let _guard = self.stage_lock.lock().await;
        self.current_plan(plan_id)
            && (!flushed || self.last_gnome_flush.load(Ordering::Acquire) == plan_id)
            && self.backend.query_gnome_pointer(epoch, token)
    }

    // Linearize admission against the Brain's fetch_max after the backend
    // has locked the matching sender and reserved an infallible queue slot.
    fn admit_gnome(
        &self,
        plan_id: u64,
        epoch: u64,
        generations: &[(PlatformWindowHandle, u64)],
        show: bool,
    ) -> bool {
        let Ok(mut entries) = self.hidden_entries.lock() else {
            return false;
        };
        if !self.admit_plan(plan_id) {
            return false;
        }
        // Until admission, the previous accepted operation can still reply.
        // Replace its generation only when publication is irrevocable.
        for &(handle, tx_gen) in generations {
            if let Some(t) = entries.get_mut(&handle) {
                if show {
                    t.pending_show = Some((tx_gen, epoch));
                } else {
                    t.gnome_admitted = true;
                    t.pending_hide = Some((tx_gen, epoch));
                    t.pending_show = None;
                }
            }
        }
        true
    }

    /// A staged intent alone is not evidence of a previous committed park.
    pub(crate) fn owns_park(&self, handle: PlatformWindowHandle, pid: u32, start: u64) -> bool {
        self.hidden_entries.lock().is_ok_and(|g| {
            g.get(&handle).is_some_and(|tracked| {
                let e = &tracked.entry;
                matches!(
                    e.hide_method,
                    HideMethod::CornerPark
                        | HideMethod::MacMinimized
                        | HideMethod::MacMinimizePending
                ) && (e.pid, e.process_start_time) == (pid, start)
            })
        })
    }

    /// A superseded Stage A leaves this ownership intact.
    pub(crate) fn tracks_wayland_hide(
        &self,
        handle: PlatformWindowHandle,
        pid: u32,
        start: u64,
    ) -> bool {
        self.hidden_entries.lock().is_ok_and(|entries| {
            entries.get(&handle).is_some_and(|tracked| {
                let entry = &tracked.entry;
                entry.hide_method == HideMethod::WaylandMinimize
                    && tracked.gnome_admitted
                    && (entry.pid, entry.process_start_time) == (pid, start)
            })
        })
    }

    pub(crate) fn gnome_hide_generation(
        &self,
        handle: PlatformWindowHandle,
        epoch: u64,
    ) -> Option<u64> {
        let entries = self.hidden_entries.lock().ok()?;
        let t = entries.get(&handle)?;
        t.pending_hide
            .filter(|&(_, stream)| {
                stream == epoch && t.entry.hide_method == HideMethod::WaylandMinimize
            })
            .map(|(tx, _)| tx)
    }

    /// Snapshot of currently hidden recovery entries (used for clean-shutdown restoration).
    #[must_use]
    pub fn current_recovery_entries(&self) -> Vec<RecoveryEntry> {
        self.hidden_entries
            .lock()
            .map(|g| g.values().map(|t| t.entry.clone()).collect())
            .unwrap_or_default()
    }

    /// Removes destroyed or unmanaged handles from the active WAL map.
    pub fn forget_handle(&self, handle: PlatformWindowHandle) {
        if let Ok(mut guard) = self.hidden_entries.lock() {
            let _ = guard.remove(&handle);
        }
    }

    /// Synchronous remap for deterministic L4 `SimClock` (`sync_plan_execution = true`) tests only.
    pub fn remap_handle_sync(
        &self,
        watermark_plan_id: u64,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) {
        self.record_recent_remap(watermark_plan_id, old_handle, new_handle);
        if let Some(entries) = self.apply_remap_in_hidden_entries(old_handle, new_handle) {
            self.write_pruned_snapshot(entries, wal_seq, monitors, now_ms);
        }
    }

    /// Off-Brain async handle remap serialized strictly under `stage_lock` (`C5`, `AGENTS.md §1.2`).
    ///
    /// Never performs filesystem I/O on the Brain actor thread and guarantees monotonic WAL
    /// ordering against concurrent `execute_plan_async` Stage A/B writes.
    pub async fn remap_handle_async(
        self: Arc<Self>,
        watermark_plan_id: u64,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) {
        let _stage_guard = self.stage_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.record_recent_remap(watermark_plan_id, old_handle, new_handle);
        if let Some(entries) = self.apply_remap_in_hidden_entries(old_handle, new_handle) {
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
                let wal = Arc::clone(&self.wal);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = wal.prune_wal(&doc);
                })
                .await;
            }
        }
    }

    fn record_recent_remap(
        &self,
        watermark_plan_id: u64,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) {
        if let Ok(mut guard) = self.recent_remaps.lock() {
            if guard.len() >= 64 {
                let _ = guard.pop_front();
            }
            guard.push_back((watermark_plan_id, old_handle, new_handle));
        }
    }

    fn apply_remap_in_hidden_entries(
        &self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) -> Option<Vec<RecoveryEntry>> {
        let mut guard = self.hidden_entries.lock().ok()?;
        let mut entry = guard.remove(&old_handle)?;
        if entry.entry.hide_method == HideMethod::MacMinimized {
            entry.entry.hide_method = HideMethod::MacMinimizePending;
        }
        entry.pending_hide = None;
        entry.entry.handle = new_handle;
        entry.pending_show = None;
        guard.insert(new_handle, entry);
        Some(guard.values().map(|t| t.entry.clone()).collect())
    }

    fn rewrite_plan_for_recent_remaps(&self, plan: &mut DesiredLayoutPlan) {
        let remaps: Vec<(u64, PlatformWindowHandle, PlatformWindowHandle)> = self
            .recent_remaps
            .lock()
            .map(|g| g.iter().copied().collect())
            .unwrap_or_default();
        if remaps.is_empty() {
            return;
        }
        let plan_id = plan.plan_id;
        // Only apply remaps recorded AFTER or AT `plan_id` (i.e. `plan_id <= watermark_plan_id`)
        // so brand-new plans referencing a detached/reused native tab `CGWindowID` are NEVER hijacked (`H2`)!
        let resolve = |mut h: PlatformWindowHandle| {
            for &(watermark_plan_id, old, new) in &remaps {
                if plan_id <= watermark_plan_id && h == old {
                    h = new;
                }
            }
            h
        };
        for op in &mut plan.show_and_move {
            op.handle = resolve(op.handle);
        }
        for hide in &mut plan.hides {
            hide.handle = resolve(hide.handle);
        }
        for entry in &mut plan.recovery_entries {
            entry.handle = resolve(entry.handle);
        }
        if let Some(focus) = plan.focus.as_mut() {
            if let Some(t) = focus.target {
                focus.target = Some(resolve(t));
            }
        }
        for h in &mut plan.suppress_focus_from_hiding {
            *h = resolve(*h);
        }
    }

    pub(crate) fn kwin_receipts(&self) -> bool {
        self.backend
            .capabilities()
            .contains(aero_platform::BackendCapabilities::KWIN_SHOW_RECEIPTS)
    }

    pub(crate) fn kwin_identity(&self, handle: PlatformWindowHandle) -> Option<(u32, u64)> {
        let g = self.hidden_entries.lock().ok()?;
        let e = &g.get(&handle)?.entry;
        (e.hide_method == HideMethod::WaylandMinimize).then_some((e.pid, e.process_start_time))
    }

    fn requires_receipt(&self, method: HideMethod) -> bool {
        matches!(
            method,
            HideMethod::CornerPark
                | HideMethod::MacMinimized
                | HideMethod::MacMinimizePending
                | HideMethod::X11Unmap
                | HideMethod::X11UnmapMarked(_)
        ) || (method == HideMethod::WaylandMinimize && self.kwin_receipts())
    }

    /// Bulk pruning is never evidence of successful native restoration.
    pub fn prune_all_hidden(&self, wal_seq: u64, monitors: Vec<WalMonitorEntry>, now_ms: u64) {
        let handles = self
            .current_recovery_entries()
            .into_iter()
            .filter(|e| !self.requires_receipt(e.hide_method))
            .map(|e| e.handle)
            .collect::<Vec<_>>();
        self.prune_handles_and_write(&handles, wal_seq, monitors, now_ms);
    }

    /// Off-Brain async `prune_all_hidden` serialized under `stage_lock` (zero Brain disk I/O, `M1`).
    pub async fn prune_all_hidden_async(
        self: Arc<Self>,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
        retain_gnome: Option<std::collections::BTreeSet<PlatformWindowHandle>>,
    ) {
        let _stage_guard = self.stage_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let this = Arc::clone(&self);
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(keep) = retain_gnome {
                let Ok(entries) = this.hidden_entries.lock() else {
                    return;
                };
                // Publish the fence even when no in-memory entry changed:
                // a superseded Stage B may still finish its disk write.
                let mut retained = Vec::new();
                let mut retire = Vec::new();
                for (&h, t) in entries.iter() {
                    if t.entry.hide_method == HideMethod::WaylandMinimize
                        && t.park_seq < wal_seq
                        && !keep.contains(&h)
                    {
                        retire.push(h);
                    } else {
                        retained.push(t.entry.clone());
                    }
                }
                drop(entries);
                if this.write_pruned_snapshot(retained, wal_seq, monitors, now_ms) {
                    for handle in retire {
                        this.forget_handle(handle);
                    }
                }
            } else {
                this.prune_all_hidden(wal_seq, monitors, now_ms);
            }
        })
        .await;
    }

    fn stage_shows(&self, plan: &mut DesiredLayoutPlan) -> Vec<PlatformWindowHandle> {
        let Ok(mut tracked) = self.hidden_entries.lock() else {
            return Vec::new();
        };
        let mut immediate = Vec::new();
        for op in &mut plan.show_and_move {
            if let Some(t) = tracked.get_mut(&op.handle) {
                if self.requires_receipt(t.entry.hide_method) {
                    // Renew native verification if an earlier show was superseded.
                    op.unhide |= matches!(
                        t.entry.hide_method,
                        HideMethod::X11Unmap
                            | HideMethod::WaylandMinimize
                            | HideMethod::X11UnmapMarked(_)
                            | HideMethod::MacMinimizePending
                    );
                    if t.entry.hide_method != HideMethod::WaylandMinimize {
                        t.pending_hide = None;
                    }
                    t.pending_show = Some((op.tx_gen, op.topology_epoch));
                } else if op.unhide {
                    immediate.push(op.handle);
                }
            }
        }
        immediate
    }

    pub(crate) fn awaits_show(&self, handle: PlatformWindowHandle, generation: (u64, u64)) -> bool {
        self.hidden_entries.lock().is_ok_and(|g| {
            g.get(&handle)
                .is_some_and(|t| t.pending_show == Some(generation))
        })
    }

    pub(crate) fn kwin_hide_staged(&self, handle: PlatformWindowHandle, generation: u64) -> bool {
        self.hidden_entries.lock().is_ok_and(|g| {
            g.get(&handle)
                .and_then(|t| t.pending_hide)
                .is_some_and(|(tx_gen, _)| tx_gen == generation)
        })
    }

    pub(crate) fn pending_kwin_hide(
        &self,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        epoch: u64,
    ) -> Option<u64> {
        let g = self.hidden_entries.lock().ok()?;
        let tracked = g.get(&handle)?;
        (tracked.pending_show == Some((tx_gen, epoch))).then_some(tracked.pending_hide?.0)
    }

    fn track_minimize(&self, hides: &[aero_platform::WindowHideOp]) {
        if let Ok(mut g) = self.hidden_entries.lock() {
            for op in hides {
                if op.method == HideMethod::MacMinimizePending
                    || (op.method == HideMethod::WaylandMinimize && self.kwin_receipts())
                {
                    if let Some(t) = g.get_mut(&op.handle) {
                        t.pending_hide = Some((op.tx_gen, op.topology_epoch));
                    }
                }
            }
        }
    }

    fn confirm_minimized(&self, r: &ShowReceipt) {
        let Ok(g) = self.hidden_entries.lock() else {
            return;
        };
        let Some(t) = g.get(&r.handle) else { return };
        if t.pending_hide != Some((r.tx_gen, r.topology_epoch))
            || t.pending_show.is_some()
            || t.park_seq >= r.wal_seq
            || t.entry.hide_method != HideMethod::MacMinimizePending
        {
            eprintln!(
                "rejected stale minimize confirmation for generation {}",
                r.tx_gen
            );
            return;
        }
        let mut e = t.entry.clone();
        drop(g);
        e.hide_method = HideMethod::MacMinimized;
        for _ in 0..2 {
            match self.commit_wal_with_new_hides(
                r.wal_seq,
                std::slice::from_ref(&e),
                &r.monitors,
                r.now_ms,
            ) {
                Ok(()) => return,
                Err(reason) => eprintln!("cannot confirm minimized window in WAL: {reason}"),
            }
        }
    }

    fn minimize_wal_failure(plan: &DesiredLayoutPlan) -> ApplyOutcome {
        ApplyOutcome::WalFailed {
            kind: WalFailure::Write,
            plan_id: plan.plan_id,
            wal_seq: plan.wal_seq,
            reason: "cannot consume minimize ownership".into(),
        }
    }

    fn consume_minimized(
        &self,
        plan: &DesiredLayoutPlan,
        monitors: &[WalMonitorEntry],
        now: u64,
    ) -> bool {
        let Ok(g) = self.hidden_entries.lock() else {
            return false;
        };
        let mut entries = Vec::new();
        for op in &plan.show_and_move {
            if let Some(t) = g
                .get(&op.handle)
                .filter(|t| t.entry.hide_method == HideMethod::MacMinimized)
            {
                let mut e = t.entry.clone();
                e.hide_method = HideMethod::MacMinimizePending;
                entries.push(e);
            }
        }
        drop(g);
        entries.is_empty()
            || self
                .commit_wal_with_new_hides(plan.wal_seq, &entries, monitors, now)
                .is_ok()
    }

    pub(crate) fn confirm_show(&self, receipt: ShowReceipt) {
        if matches!(receipt.evidence, ShowEvidence::Minimized) {
            self.confirm_minimized(&receipt);
            return;
        }
        #[cfg(target_os = "linux")]
        let release = self.loaded.as_ref().and_then(|store| {
            store.begin_release(
                receipt.handle,
                receipt.wal_seq,
                matches!(receipt.evidence, ShowEvidence::KWinRestored { .. }),
            )
        });
        let (entries, park_seq) = {
            let Ok(g) = self.hidden_entries.lock() else {
                return;
            };
            let Some(t) = g.get(&receipt.handle) else {
                return;
            };
            let verified = match (t.entry.hide_method, receipt.evidence) {
                (HideMethod::WaylandMinimize, ShowEvidence::GnomeFrame { pid, start }) => {
                    !self.kwin_receipts()
                        && (pid, start) == (t.entry.pid, t.entry.process_start_time)
                }
                (
                    HideMethod::WaylandMinimize,
                    ShowEvidence::KWinRestored {
                        hide_gen,
                        pid,
                        start,
                    },
                ) => {
                    self.kwin_receipts()
                        && t.pending_hide
                            .is_some_and(|(generation, _)| generation == hide_gen)
                        && (pid, start) == (t.entry.pid, t.entry.process_start_time)
                }
                (
                    HideMethod::CornerPark | HideMethod::MacMinimizePending,
                    ShowEvidence::Corner(r),
                ) => {
                    r.width > 0
                        && r.height > 0
                        && receipt
                            .monitors
                            .iter()
                            .any(|m| m.visible_rect.contains_rect(r))
                        && !t
                            .entry
                            .parked_corner_pos
                            .is_some_and(|p| p.x.abs_diff(r.x) <= 24 && p.y.abs_diff(r.y) <= 24)
                }
                (
                    HideMethod::X11UnmapMarked(expected),
                    ShowEvidence::X11Viewable {
                        pid,
                        start,
                        lifetime: Some(actual),
                    },
                ) => {
                    expected == actual && (pid, start) == (t.entry.pid, t.entry.process_start_time)
                }
                (
                    HideMethod::X11Unmap,
                    ShowEvidence::X11Viewable {
                        pid,
                        start,
                        lifetime: None,
                    },
                ) => (pid, start) == (t.entry.pid, t.entry.process_start_time),
                _ => false,
            };
            if !verified
                || t.park_seq >= receipt.wal_seq
                || t.pending_show != Some((receipt.tx_gen, receipt.topology_epoch))
            {
                return;
            }
            let entries = g
                .values()
                .filter(|t| t.entry.handle != receipt.handle)
                .map(|t| t.entry.clone())
                .collect();
            (entries, t.park_seq)
        };
        let published =
            self.write_pruned_snapshot(entries, receipt.wal_seq, receipt.monitors, receipt.now_ms);
        if published {
            self.forget_handle(receipt.handle);
        }
        #[cfg(target_os = "linux")]
        if let Some(release) = release {
            release.finish(park_seq, published);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = park_seq;
    }

    pub async fn confirm_show_async(self: Arc<Self>, receipt: ShowReceipt) {
        let stage_guard = Arc::clone(&self.stage_lock).lock_owned().await;
        if !self.shutting_down.load(Ordering::SeqCst) {
            // Cancellation of the waiter cannot release Stage B while the
            // blocking writer is still publishing the pruned snapshot.
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = stage_guard;
                self.confirm_show(receipt);
            })
            .await;
        }
    }

    pub(crate) fn confirm_destroy(&self, receipt: RetirementReceipt) {
        self.retire(receipt, None);
    }

    /// A minimize retires only its exact marked epoch. The acknowledgement
    /// describes WAL membership, never the result of a native marker query.
    pub(crate) fn retire(&self, receipt: RetirementReceipt, ack: Option<&AtomicBool>) {
        let complete = || {
            if let Some(done) = ack {
                done.store(true, Ordering::Release);
            }
        };
        let entries = {
            let Ok(g) = self.hidden_entries.lock() else {
                return;
            };
            let Some(t) = g.get(&receipt.handle) else {
                complete();
                return;
            };
            if ack.is_some()
                && !matches!(t.entry.hide_method, HideMethod::X11UnmapMarked(token)
                    if Some(token) == receipt.lifetime)
            {
                complete();
                return;
            }
            if !self.requires_receipt(t.entry.hide_method)
                || t.park_seq >= receipt.wal_seq
                || matches!(t.entry.hide_method, HideMethod::X11UnmapMarked(token) if Some(token) != receipt.lifetime)
                || (t.entry.pid, t.entry.process_start_time) != (receipt.pid, receipt.start)
            {
                return;
            }
            g.values()
                .filter(|t| t.entry.handle != receipt.handle)
                .map(|t| t.entry.clone())
                .collect()
        };
        if self.write_pruned_snapshot(entries, receipt.wal_seq, receipt.monitors, receipt.now_ms) {
            self.forget_handle(receipt.handle);
            complete();
        }
    }

    pub async fn confirm_destroy_async(self: Arc<Self>, receipt: RetirementReceipt) {
        self.retire_async(receipt, None).await;
    }

    pub(crate) async fn retire_async(
        self: Arc<Self>,
        receipt: RetirementReceipt,
        ack: Option<Arc<AtomicBool>>,
    ) {
        let _guard = self.stage_lock.lock().await;
        if !self.shutting_down.load(Ordering::SeqCst) {
            let this = Arc::clone(&self);
            let _ = tokio::task::spawn_blocking(move || {
                #[cfg(target_os = "macos")]
                if ack.is_none()
                    && !aero_backend_macos::native::ax::window_definitely_absent(receipt.handle)
                {
                    return;
                }
                this.retire(receipt, ack.as_deref());
            })
            .await;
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
        lifetime: Option<[u32; 4]>,
    ) {
        let _guard = self.stage_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.backend
            .set_native_state_with_lifetime(token, handle, op, lifetime);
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
        mut plan: DesiredLayoutPlan,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) -> Vec<ApplyOutcome> {
        let mut outcomes = Vec::new();
        let has_hides = !plan.hides.is_empty();
        if !self.consume_minimized(&plan, &monitors, now_ms) {
            return vec![Self::minimize_wal_failure(&plan)];
        }
        let unhidden_handles = self.stage_shows(&mut plan);
        let focus_lifetime = plan.focus_lifetime();

        // Stage A: Show/Move dispatches immediately!
        if !plan.show_and_move.is_empty() {
            self.backend.dispatch_show_with_lifetimes(
                plan.plan_id,
                plan.show_and_move,
                plan.x11_show_lifetimes,
            );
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
                        kind: WalFailure::Write,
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
        self.dispatch_stage_b(
            plan.plan_id,
            plan.hides,
            plan.focus,
            focus_lifetime,
            hides_allowed,
            None,
        );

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
        #[cfg(target_os = "linux")]
        let kwin_trace_epoch = self.kwin_trace_epoch();
        self.execute_packet_async(crate::DispatchedPlanPacket {
            mac_shows: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            kwin_trace_epoch,
            x11_retry: false,
            gnome_epoch: None,
            requires_gnome_hello: false,
            restore_only: false,
            plan,
            monitors,
            now_ms,
            gnome_shows: BTreeMap::new(),
            loaded_dispatch: None,
            after_plan_native_states: Vec::new(),
        })
        .await
    }

    fn recheck_gnome_shows(&self, packet: &mut crate::DispatchedPlanPacket) {
        // A prior Stage A can run between the Brain's solve and this packet
        // acquiring stage_lock. Never unminimize a second time after its prune.
        if !packet.gnome_shows.is_empty() {
            packet.plan.show_and_move.retain_mut(|op| {
                let Some(guard) = packet.gnome_shows.get(&op.handle) else {
                    return true;
                };
                op.unhide = self.tracks_wayland_hide(op.handle, guard.pid, guard.start);
                // Admission retains the WAL, so ownership alone no longer
                // means an unchanged conditional show still needs sending.
                guard.move_required
                    || (op.unhide
                        && (packet.restore_only
                            || !packet.gnome_epoch.is_some_and(|epoch| {
                                self.awaits_show(op.handle, (op.tx_gen, epoch))
                            })))
            });
        }
    }

    fn classify_dispatch(
        &self,
        dispatch: Option<Arc<crate::loaded::DispatchSlot>>,
        plan: &DesiredLayoutPlan,
        gnome: bool,
        restore_only: bool,
    ) -> StageDispatch {
        let Some(slot) = dispatch else {
            return StageDispatch::None;
        };
        let counts = crate::loaded::DispatchCounts::from_plan(plan);
        if !gnome
            && self
                .loaded
                .as_ref()
                .is_some_and(|s| s.gnome_chords_enabled())
        {
            slot.finish_early("no_hello", counts);
            StageDispatch::None
        } else if restore_only {
            slot.finish_early("restore_only", counts);
            StageDispatch::None
        } else if counts.shows > 0 && counts.hides > 0 {
            slot.finish_early("mixed", counts);
            StageDispatch::None
        } else if (counts.shows == 0 && counts.hides == 0)
            || (counts.shows > 0 && counts.unhides == 0)
        {
            slot.finish_early("filtered", counts);
            StageDispatch::None
        } else if counts.shows > 0 && counts.unhides < counts.shows {
            slot.finish_early("partial", counts);
            StageDispatch::None
        } else if counts.shows > 0 {
            StageDispatch::Show(ActiveDispatch { slot, counts })
        } else {
            StageDispatch::Hide(ActiveDispatch { slot, counts })
        }
    }

    fn dispatch_stage_a(
        &self,
        plan: &mut DesiredLayoutPlan,
        gnome_epoch: Option<u64>,
        restore_only: bool,
        show_dispatch: Option<&ActiveDispatch>,
    ) -> bool {
        let ops = std::mem::take(&mut plan.show_and_move);
        if let Some(epoch) = gnome_epoch {
            if self.latest_plan_id.load(Ordering::Acquire) != plan.plan_id {
                if let Some(active) = show_dispatch {
                    active.slot.finish_early("superseded", active.counts);
                }
                return false;
            }
            let generations: Vec<_> = ops.iter().map(|op| (op.handle, op.tx_gen)).collect();
            return ActiveDispatch::observe(
                show_dispatch,
                || self.admit_gnome(plan.plan_id, epoch, &generations, true),
                |admit| {
                    self.backend
                        .dispatch_gnome_show(epoch, plan.plan_id, ops, restore_only, admit)
                },
                || self.current_plan(plan.plan_id),
            );
        }
        self.backend.dispatch_show_with_lifetimes(
            plan.plan_id,
            ops,
            std::mem::take(&mut plan.x11_show_lifetimes),
        );
        if let Some(active) = show_dispatch {
            active.kwin_return(|| self.current_plan(plan.plan_id));
        }
        true
    }

    fn supersession(&self, plan_id: u64) -> Option<&'static str> {
        if self.shutting_down.load(Ordering::SeqCst) {
            Some("shutdown")
        } else {
            (self.latest_plan_id.load(Ordering::Acquire) > plan_id).then_some("superseded")
        }
    }

    fn skipped_wal(&self, plan: &DesiredLayoutPlan, reason: &'static str) {
        if let Some(intent) = self.loaded.as_ref().and_then(|s| s.intent(plan)) {
            intent.finish(reason);
        }
    }

    fn handle_stage_a_abort(
        &self,
        plan: &DesiredLayoutPlan,
        gnome_epoch: Option<u64>,
        decision: timing::Decision,
        outcomes: &mut Vec<ApplyOutcome>,
    ) {
        // Only GNOME can refuse Stage A, before its writer is reserved.
        // Use the same authority decision as the actual rejection event.
        if let Some(epoch) =
            gnome_epoch.filter(|_| !plan.hides.is_empty() && self.current_plan(plan.plan_id))
        {
            decision.finish("stage_a_rejected");
            self.skipped_wal(plan, "stage_a_rejected");
            outcomes.push(ApplyOutcome::GnomeHideRejected {
                plan_id: plan.plan_id,
                epoch,
                cancelled_at_show: true,
            });
        } else {
            decision.finish("stage_a_superseded");
            self.skipped_wal(plan, "superseded");
        }
    }

    fn abort_early_dispatch(
        &self,
        plan: &DesiredLayoutPlan,
        dispatch: Option<Arc<crate::loaded::DispatchSlot>>,
        reason: &'static str,
        counts: crate::loaded::DispatchCounts,
    ) {
        self.skipped_wal(plan, reason);
        if let Some(d) = dispatch {
            d.finish_early(reason, counts);
        }
    }

    async fn finalize_wal_after_plan(
        self: Arc<Self>,
        stage_guard: tokio::sync::OwnedMutexGuard<()>,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
        rollback_gnome: bool,
        unhidden_handles: Vec<PlatformWindowHandle>,
    ) {
        if rollback_gnome {
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = stage_guard;
                self.rollback_unadmitted(wal_seq, monitors, now_ms);
            })
            .await;
            return;
        }
        if !unhidden_handles.is_empty() && !self.shutting_down.load(Ordering::SeqCst) {
            let _ = tokio::task::spawn_blocking(move || {
                self.prune_handles_and_write(&unhidden_handles, wal_seq, monitors, now_ms);
            })
            .await;
        }
    }

    async fn await_wal_and_finish_plan(
        self: Arc<Self>,
        stage_guard: tokio::sync::OwnedMutexGuard<()>,
        mut plan_state: StagedPlanState,
        wal_future: Option<WalJob>,
        wal_cancelled: &AtomicBool,
        outcomes: &mut Vec<ApplyOutcome>,
    ) {
        let gnome = plan_state.gnome_epoch.is_some();
        let has_hides = !plan_state.plan.hides.is_empty();
        // A superseded GNOME writer can still publish. Await its WAL verdict
        // and compensate any unadmitted hide under stage_lock before the next plan.
        let superseded = !gnome && self.supersession(plan_state.plan.plan_id).is_some();
        let trace = wal_future.as_ref().and_then(|job| job.trace.clone());
        let sample = wal_future.as_ref().and_then(|job| job.sample.clone());
        let hides_allowed = self
            .await_wal_stage_async(
                wal_future,
                wal_cancelled,
                superseded,
                (plan_state.plan.plan_id, plan_state.plan.wal_seq, gnome),
                &plan_state.plan.recovery_entries,
                outcomes,
            )
            .await;
        let wal_seq = plan_state.plan.wal_seq;
        let admitted = self.finish_plan(
            plan_state.plan,
            plan_state.gnome_epoch,
            plan_state.focus_lifetime,
            hides_allowed,
            FinishTelemetry {
                trace: trace.as_deref(),
                sample: sample.as_deref(),
                hide_dispatch: plan_state.staged_dispatch.hide(),
            },
            outcomes,
        );
        self.finalize_wal_after_plan(
            stage_guard,
            wal_seq,
            std::mem::take(&mut plan_state.monitors),
            plan_state.now_ms,
            !admitted && hides_allowed && has_hides && gnome,
            std::mem::take(&mut plan_state.unhidden_handles),
        )
        .await;
    }

    // Claim before consuming minimized ownership or registering a receipt.
    // A cancelled sibling must not prevent other windows from reaching Stage A.
    fn claim_mac_shows(packet: &mut crate::DispatchedPlanPacket) {
        if packet.mac_shows.is_empty() {
            return;
        }
        packet.plan.show_and_move.retain(|op| {
            if packet
                .mac_shows
                .get(&op.handle)
                .is_some_and(|claimed| claimed.swap(true, Ordering::AcqRel))
            {
                if packet.plan.focus.and_then(|f| f.target) == Some(op.handle) {
                    packet.plan.focus = None;
                }
                return false;
            }
            true
        });
    }

    pub async fn execute_packet_async(
        self: Arc<Self>,
        mut packet: crate::DispatchedPlanPacket,
    ) -> Vec<ApplyOutcome> {
        let decision = timing::Decision::enter(self.timings.as_ref(), &packet);
        let mut loaded_dispatch = packet.loaded_dispatch.take();
        if packet.requires_gnome_hello && packet.gnome_epoch.is_none() {
            decision.finish("no_hello");
            let zero = crate::loaded::DispatchCounts::default();
            self.abort_early_dispatch(&packet.plan, loaded_dispatch.take(), "no_hello", zero);
            return Vec::new();
        }
        self.mark_latest_plan_id(packet.plan.plan_id);
        let stage_guard = self.stage_lock.clone().lock_owned().await;
        if let Some(reason) = self.supersession(packet.plan.plan_id) {
            decision.finish(reason);
            let zero = crate::loaded::DispatchCounts::default();
            self.abort_early_dispatch(&packet.plan, loaded_dispatch.take(), "superseded", zero);
            return Vec::new();
        }
        self.recheck_gnome_shows(&mut packet);
        Self::claim_mac_shows(&mut packet);
        let (mut plan, monitors, now_ms) = (packet.plan, packet.monitors, packet.now_ms);
        self.rewrite_plan_for_recent_remaps(&mut plan);
        let mut outcomes = Vec::new();
        let (has_shows, has_hides) = (!plan.show_and_move.is_empty(), !plan.hides.is_empty());
        if !self.consume_minimized(&plan, &monitors, now_ms) {
            decision.finish("minimize_failed");
            let counts = loaded_dispatch
                .as_ref()
                .map(|_| crate::loaded::DispatchCounts::from_plan(&plan))
                .unwrap_or_default();
            self.abort_early_dispatch(&plan, loaded_dispatch.take(), "minimize_failed", counts);
            return vec![Self::minimize_wal_failure(&plan)];
        }
        let gnome = packet.gnome_epoch.is_some();
        let unhidden_handles = if gnome {
            Vec::new()
        } else {
            self.stage_shows(&mut plan)
        };
        let focus_lifetime = plan.focus_lifetime();
        let staged_dispatch =
            self.classify_dispatch(loaded_dispatch, &plan, gnome, packet.restore_only);
        let wal_cancelled = Arc::new(AtomicBool::new(false));
        let mut wal_future = (has_hides && !gnome).then(|| {
            self.start_wal(
                &plan,
                &monitors,
                now_ms,
                Arc::clone(&wal_cancelled),
                packet.x11_retry,
                #[cfg(target_os = "linux")]
                packet.kwin_trace_epoch,
            )
        });
        if has_shows
            && !self.dispatch_stage_a(
                &mut plan,
                packet.gnome_epoch,
                packet.restore_only,
                staged_dispatch.show(),
            )
        {
            wal_cancelled.store(true, Ordering::Release);
            self.handle_stage_a_abort(&plan, packet.gnome_epoch, decision, &mut outcomes);
            return outcomes;
        }
        self.observe_show_return(wal_future.as_ref(), plan.plan_id, has_shows);
        if has_hides && gnome {
            decision.finish("submitted");
            wal_future = Some(self.start_wal(
                &plan,
                &monitors,
                now_ms,
                Arc::clone(&wal_cancelled),
                false,
                #[cfg(target_os = "linux")]
                0,
            ));
        }
        self.wait_for_arrival(plan.plan_id, has_shows && has_hides)
            .await;
        let state = StagedPlanState {
            plan,
            gnome_epoch: packet.gnome_epoch,
            focus_lifetime,
            monitors,
            now_ms,
            unhidden_handles,
            staged_dispatch,
        };
        self.await_wal_and_finish_plan(
            stage_guard,
            state,
            wal_future,
            &wal_cancelled,
            &mut outcomes,
        )
        .await;
        outcomes
    }

    async fn wait_for_arrival(&self, plan_id: u64, mixed: bool) {
        if mixed
            && !self.config.arrival_barrier.is_zero()
            && self.latest_plan_id.load(Ordering::Acquire) == plan_id
        {
            tokio::time::sleep(self.config.arrival_barrier).await;
        }
    }

    fn observe_show_return(&self, job: Option<&WalJob>, plan_id: u64, has_shows: bool) {
        if let Some(times) = job
            .filter(|_| has_shows)
            .and_then(|job| job.sample.as_ref())
            .and_then(|sample| sample.x11.as_ref())
        {
            times.returned(true, || self.current_plan(plan_id));
        }
    }

    fn finish_plan(
        &self,
        plan: DesiredLayoutPlan,
        gnome_epoch: Option<u64>,
        focus_lifetime: Option<[u32; 4]>,
        hides_allowed: bool,
        telemetry: FinishTelemetry<'_>,
        outcomes: &mut Vec<ApplyOutcome>,
    ) -> bool {
        let FinishTelemetry {
            trace,
            sample,
            hide_dispatch,
        } = telemetry;
        let current = self.current_plan(plan.plan_id);
        #[cfg(target_os = "linux")]
        let kwin = trace.filter(|t| t.delivery.is_some());
        #[cfg(target_os = "linux")]
        if let Some(t) = kwin {
            let _ = t.stage.set((
                Instant::now(),
                current,
                current && hides_allowed && !plan.hides.is_empty(),
            ));
        }
        let admitted = if !current {
            if let Some(active) = hide_dispatch {
                active.slot.finish_early("superseded", active.counts);
            }
            false
        } else if let Some(epoch) = gnome_epoch {
            // A focus-only packet can succeed even after a WAL deadline.
            let has_authorized_hides = hides_allowed && !plan.hides.is_empty();
            let active_hide_dispatch = if has_authorized_hides {
                hide_dispatch
            } else {
                if let Some(active) = hide_dispatch {
                    active.slot.finish_early("blocked_wal", active.counts);
                }
                None
            };
            let admitted = self.dispatch_gnome_stage_b(
                (epoch, plan.plan_id),
                plan.hides,
                plan.focus,
                hides_allowed,
                active_hide_dispatch,
                outcomes,
            );
            if let Some(t) = trace.filter(|_| admitted && has_authorized_hides) {
                let _ = t.dispatch.set(Instant::now());
            }
            admitted
        } else {
            // A superseded write must not replace the prior release token.
            if !plan.hides.is_empty() && hides_allowed && self.kwin_receipts() {
                self.commit_hidden_entries_in_memory(&plan.recovery_entries, plan.wal_seq);
            }
            if let Some(t) = trace.filter(|_| hides_allowed) {
                let _ = t.dispatch.set(Instant::now());
            }
            let hide_return = sample
                .and_then(|s| s.x11.as_ref())
                .filter(|_| hides_allowed && !plan.hides.is_empty());
            self.dispatch_stage_b(
                plan.plan_id,
                plan.hides,
                plan.focus,
                focus_lifetime,
                hides_allowed,
                hide_dispatch,
            );
            #[cfg(target_os = "linux")]
            if let Some(t) = kwin.filter(|_| hides_allowed) {
                let _ = t
                    .hide_return
                    .set((Instant::now(), self.current_plan(plan.plan_id)));
            }
            if let Some(times) = hide_return {
                times.returned(false, || self.current_plan(plan.plan_id));
            }
            true
        };
        if let Some(sample) = sample {
            // GNOME can lose authority inside dispatch, after `current`.
            // Only a still-current refusal produced a rejection outcome.
            let rejected = matches!(outcomes.last(), Some(ApplyOutcome::GnomeHideRejected {
                plan_id, cancelled_at_show: false, ..
            }) if *plan_id == plan.plan_id);
            let retained = current && (!hides_allowed || admitted || rejected);
            sample.admit(retained, hides_allowed, admitted, gnome_epoch);
        }
        if admitted {
            if gnome_epoch.is_some() {
                self.last_gnome_flush.store(plan.plan_id, Ordering::Release);
            }

            if let Some(point) = plan.warp_pointer {
                if let Some(epoch) = gnome_epoch {
                    self.backend
                        .dispatch_gnome_warp(epoch, plan.plan_id, point, &|| {
                            self.admit_plan(plan.plan_id)
                        });
                } else {
                    self.backend.dispatch_warp_pointer(plan.plan_id, point);
                }
            }
        }

        admitted
    }

    fn current_plan(&self, plan_id: u64) -> bool {
        !self.shutting_down.load(Ordering::SeqCst)
            && self.latest_plan_id.load(Ordering::Acquire) == plan_id
    }

    fn start_wal(
        &self,
        plan: &DesiredLayoutPlan,
        monitors: &[WalMonitorEntry],
        now_ms: u64,
        cancelled: Arc<AtomicBool>,
        x11_retry: bool,
        #[cfg(target_os = "linux")] kwin_epoch: u64,
    ) -> WalJob {
        let doc =
            self.prepare_wal_doc_with_hides(plan.wal_seq, &plan.recovery_entries, monitors, now_ms);
        let wal = Arc::clone(&self.wal);
        let trace = self.timings.as_ref().and_then(|h| {
            h.begin(
                plan,
                #[cfg(target_os = "linux")]
                kwin_epoch,
            )
        });
        let worker = trace.clone();
        let sample = self.loaded.as_ref().and_then(|store| store.reserve(plan));
        let physical = sample.clone();
        let handle = tokio::task::spawn_blocking(move || {
            if let Some(t) = &worker {
                let _ = t.worker.set(Instant::now());
            }
            let finish = |status| {
                if let Some(t) = &worker {
                    let _ = t.returned.set((Instant::now(), status));
                }
            };
            let doc = doc.inspect_err(|_| {
                if let Some(s) = &physical {
                    s.complete("prepare_error", None);
                }
                finish("prepare_error");
            })?;
            if cancelled.load(Ordering::Acquire) {
                if let Some(s) = &physical {
                    s.complete("cancelled", None);
                }
                finish("cancelled");
                return Err("WAL commit cancelled after timeout".to_owned());
            }
            // A measured publication must still time a physical write, never a readback.
            let written = if let Some(s) = &physical {
                let start = Instant::now();
                let result = wal.write_wal(&doc);
                let ns = start.elapsed().as_nanos();
                s.complete(if result.is_ok() { "ok" } else { "write_error" }, Some(ns));
                result
            } else if x11_retry {
                wal.write_x11_retry(&doc, worker.as_ref().map(|t| &t.disk))
            } else if let Some(t) = &worker {
                wal.write_observed(&doc, &t.disk)
            } else {
                wal.write_wal(&doc)
            };
            finish(if written.is_ok() { "ok" } else { "write_error" });
            written.map_err(|e| e.to_string())?;
            Ok(doc)
        });
        WalJob {
            handle,
            trace,
            sample,
        }
    }

    fn rollback_unadmitted(&self, seq: u64, monitors: Vec<WalMonitorEntry>, now_ms: u64) {
        let Ok(entries) = self.hidden_entries.lock() else {
            return;
        };
        let handles: Vec<_> = entries
            .iter()
            .filter_map(|(&h, t)| {
                (t.park_seq == seq
                    && t.entry.hide_method == HideMethod::WaylandMinimize
                    && !t.gnome_admitted)
                    .then_some(h)
            })
            .collect();
        drop(entries);
        self.prune_handles_and_write(&handles, seq, monitors, now_ms);
    }

    fn dispatch_gnome_stage_b(
        &self,
        (epoch, plan_id): (u64, u64),
        mut hides: Vec<aero_platform::WindowHideOp>,
        focus: Option<aero_platform::FocusOp>,
        authorized: bool,
        hide_dispatch: Option<&ActiveDispatch>,
        outcomes: &mut Vec<ApplyOutcome>,
    ) -> bool {
        if !authorized {
            hides.clear();
        }
        if hides.is_empty() && focus.is_none() {
            return true;
        }
        let generations: Vec<_> = hides.iter().map(|op| (op.handle, op.tx_gen)).collect();
        let admitted = ActiveDispatch::observe(
            hide_dispatch,
            || self.admit_gnome(plan_id, epoch, &generations, false),
            |admit| {
                self.backend
                    .dispatch_gnome_hide(epoch, plan_id, hides, focus, admit)
            },
            || self.current_plan(plan_id),
        );
        if !admitted && !generations.is_empty() && self.current_plan(plan_id) {
            outcomes.push(ApplyOutcome::GnomeHideRejected {
                plan_id,
                epoch,
                cancelled_at_show: false,
            });
        }
        admitted
    }

    fn dispatch_stage_b(
        &self,
        plan_id: u64,
        mut hides: Vec<aero_platform::WindowHideOp>,
        focus: Option<aero_platform::FocusOp>,
        lifetime: Option<[u32; 4]>,
        authorized: bool,
        hide_dispatch: Option<&ActiveDispatch>,
    ) {
        // Failed WAL gates hides, but must not starve focus.
        if !authorized {
            if let Some(active) = hide_dispatch {
                active.slot.finish_early("blocked_wal", active.counts);
            }
            hides.clear();
        }
        if !hides.is_empty() || focus.is_some() {
            self.track_minimize(&hides);
            self.backend
                .dispatch_hide_with_focus_lifetime(plan_id, hides, focus, lifetime);
            if let Some(active) = hide_dispatch.filter(|_| authorized) {
                active.kwin_return(|| self.current_plan(plan_id));
            }
        }
    }

    async fn await_wal_stage_async(
        &self,
        wal_future: Option<WalJob>,
        wal_cancelled: &AtomicBool,
        superseded: bool,
        (plan_id, wal_seq, gnome): (u64, u64, bool),
        recovery_entries: &[RecoveryEntry],
        outcomes: &mut Vec<ApplyOutcome>,
    ) -> bool {
        let trace = wal_future.as_ref().and_then(|job| job.trace.clone());
        let sample = wal_future.as_ref().and_then(|job| job.sample.clone());
        let record = |kind| {
            if let Some(s) = &sample {
                s.verdict(kind);
            }
            if let Some(t) = &trace {
                let _ = t.verdict.set((Instant::now(), kind));
            }
        };
        if let Some(t) = trace.as_ref().filter(|_| !superseded) {
            let _ = t.wait.set(Instant::now());
        }
        match wal_future {
            None => !superseded,
            Some(_) if superseded => {
                wal_cancelled.store(true, Ordering::Release);
                record("superseded");
                false
            }
            Some(job) => match tokio::time::timeout(self.config.wal_timeout, job.handle).await {
                Ok(Ok(Ok(_doc))) => {
                    record("ack");
                    if !gnome && self.latest_plan_id.load(Ordering::Acquire) > plan_id {
                        false
                    } else {
                        if !self.kwin_receipts() {
                            self.commit_hidden_entries_in_memory(recovery_entries, wal_seq);
                        }
                        true
                    }
                }
                Ok(Ok(Err(reason))) => {
                    record("write_error");
                    outcomes.push(ApplyOutcome::WalFailed {
                        kind: WalFailure::Write,
                        plan_id,
                        wal_seq,
                        reason,
                    });
                    false
                }
                Ok(Err(join_err)) => {
                    record("join_error");
                    outcomes.push(ApplyOutcome::WalFailed {
                        kind: WalFailure::Worker,
                        plan_id,
                        wal_seq,
                        reason: format!("WAL worker panicked/cancelled: {join_err}"),
                    });
                    false
                }
                Err(_elapsed) => {
                    wal_cancelled.store(true, Ordering::Release);
                    record("deadline");
                    outcomes.push(ApplyOutcome::WalFailed {
                        kind: WalFailure::Deadline,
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
            .map(|g| {
                g.iter()
                    .map(|(&h, t)| (h, t.entry.clone()))
                    .collect::<BTreeMap<_, _>>()
            })
            .map_err(|_| "hidden_entries mutex poisoned".to_owned())?;
        for entry in new_entries {
            if matches!(
                entry.hide_method,
                HideMethod::CornerPark | HideMethod::MacMinimizePending | HideMethod::MacMinimized
            ) && (entry.pid == 0 || entry.process_start_time == 0)
            {
                return Err("cannot park without a verified process identity".to_owned());
            }
            if merged.get(&entry.handle).is_some_and(|old| {
                matches!(old.hide_method, HideMethod::X11UnmapMarked(_))
                    && old.hide_method != entry.hide_method
            }) {
                return Err("unresolved prior X11 lifetime".into());
            }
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

    fn commit_hidden_entries_in_memory(&self, new_entries: &[RecoveryEntry], park_seq: u64) {
        if let Ok(mut guard) = self.hidden_entries.lock() {
            for entry in new_entries {
                // GNOME commits before admission. KWin commits at dispatch,
                // so its new hide must invalidate any preceding show.
                let (pending_hide, pending_show, gnome_admitted) = guard
                    .get(&entry.handle)
                    .filter(|old| {
                        entry.hide_method == HideMethod::WaylandMinimize
                            && !self.kwin_receipts()
                            && old.entry.hide_method == entry.hide_method
                            && (old.entry.pid, old.entry.process_start_time)
                                == (entry.pid, entry.process_start_time)
                    })
                    .map(|old| (old.pending_hide, old.pending_show, old.gnome_admitted))
                    .unwrap_or_default();
                guard.insert(
                    entry.handle,
                    TrackedEntry {
                        park_seq,
                        gnome_admitted,
                        entry: entry.clone(),
                        pending_hide,
                        pending_show,
                    },
                );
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
        self.commit_hidden_entries_in_memory(new_entries, wal_seq);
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
        let entries: Vec<RecoveryEntry> = guard.values().map(|t| t.entry.clone()).collect();
        drop(guard);
        self.write_pruned_snapshot(entries, wal_seq, monitors, now_ms);
    }

    fn write_pruned_snapshot(
        &self,
        entries: Vec<RecoveryEntry>,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    ) -> bool {
        let payload = WalPayload {
            schema_version: WAL_SCHEMA_VERSION,
            daemon_pid: self.config.daemon_pid,
            os_boot_id: self.config.os_boot_id.clone(),
            wal_seq,
            updated_at_ms: now_ms,
            monitors,
            entries,
        };
        WalDocument::seal(payload).is_ok_and(|doc| self.wal.prune_wal(&doc).is_ok())
    }
}
