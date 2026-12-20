use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use aero_platform::DesiredLayoutPlan;
use tokio::sync::oneshot;

#[cfg(any(target_os = "linux", test))]
use super::{ATTEMPTS, DISPATCHES, INTENTS};
use super::{Actor, Records, TRANSACTIONS};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AdmitState {
    pub called: bool,
    pub ok: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DispatchCounts {
    pub shows: usize,
    pub unhides: usize,
    pub hides: usize,
}

impl DispatchCounts {
    pub(crate) fn from_plan(plan: &DesiredLayoutPlan) -> Self {
        Self {
            shows: plan.show_and_move.len(),
            unhides: plan.show_and_move.iter().filter(|op| op.unhide).count(),
            hides: plan.hides.len(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(super) struct DispatchIdentity {
    pub ordinal: usize,
    pub plan: u64,
    pub seq: u64,
    pub epoch: u64,
    pub origin: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(super) struct DispatchOutcome {
    pub counts: DispatchCounts,
    pub admit: AdmitState,
    pub accepted: bool,
    #[cfg(target_os = "linux")]
    pub dispatched: bool,
    pub current: bool,
    pub status: &'static str,
    pub return_us: Option<u64>,
}

#[cfg(any(target_os = "linux", test))]
impl DispatchOutcome {
    pub(super) const fn unfinished() -> Self {
        Self {
            counts: DispatchCounts {
                shows: 0,
                unhides: 0,
                hides: 0,
            },
            admit: AdmitState {
                called: false,
                ok: false,
            },
            accepted: false,
            #[cfg(target_os = "linux")]
            dispatched: false,
            current: false,
            status: "unfinished",
            return_us: None,
        }
    }
}

// Preallocated, single-assignment, never recycled. Mirrors Attempt's
// closed/published linearization so snapshot readers never see partial outcomes.
#[derive(Debug)]
pub(crate) struct DispatchSlot {
    identity: OnceLock<DispatchIdentity>,
    closed: Arc<AtomicBool>,
    invalid: Arc<AtomicBool>,
    outcome: OnceLock<DispatchOutcome>,
    published: AtomicBool,
}

impl DispatchSlot {
    pub(crate) fn invalidate(&self) {
        self.invalid.store(true, Ordering::Release);
    }

    #[cfg(any(target_os = "linux", test))]
    fn preallocated(closed: Arc<AtomicBool>, invalid: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            identity: OnceLock::new(),
            closed,
            invalid,
            outcome: OnceLock::new(),
            published: AtomicBool::new(false),
        })
    }

    fn bind(&self, identity: DispatchIdentity) -> Result<(), DispatchIdentity> {
        self.identity.set(identity)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn identity(&self) -> Option<DispatchIdentity> {
        self.identity.get().copied()
    }

    fn publish(&self, outcome: DispatchOutcome) {
        if self.outcome.set(outcome).is_err() {
            self.invalid.store(true, Ordering::Release);
            return;
        }
        if self.closed.load(Ordering::SeqCst) {
            self.invalid.store(true, Ordering::Release);
            return;
        }
        self.published.store(true, Ordering::Release);
    }

    pub(crate) fn finish_early(&self, status: &'static str, counts: DispatchCounts) {
        self.publish(DispatchOutcome {
            counts,
            admit: AdmitState::default(),
            accepted: false,
            #[cfg(target_os = "linux")]
            dispatched: false,
            current: false,
            status,
            return_us: None,
        });
    }

    fn elapsed_us(&self, end: Instant) -> Option<u64> {
        self.identity
            .get()?
            .origin
            .and_then(|start| end.checked_duration_since(start))
            .and_then(|elapsed| u64::try_from(elapsed.as_micros()).ok())
    }

    // KDE returns void. Record the call, not a fabricated admission. The
    // immutable translated counts are joined by slot at export.
    pub(crate) fn finish_kwin_return(&self, counts: DispatchCounts, end: Instant, current: bool) {
        let (status, return_us) = match (current, self.elapsed_us(end)) {
            (false, _) => ("superseded", None),
            (true, None) => ("clock_error", None),
            (true, Some(us)) => ("returned", Some(us)),
        };
        if return_us.is_none() {
            self.invalidate();
        }
        self.publish(DispatchOutcome {
            counts,
            admit: AdmitState::default(),
            accepted: false,
            #[cfg(target_os = "linux")]
            dispatched: true,
            current,
            status,
            return_us,
        });
    }

    pub(crate) fn finish_return(
        &self,
        counts: DispatchCounts,
        admit: AdmitState,
        accepted: bool,
        current: bool,
        end: Instant,
    ) {
        let checked_us = self.elapsed_us(end);
        // A successful admission commits the send, and vice versa.
        if accepted != (admit.called && admit.ok) || (accepted && checked_us.is_none()) {
            self.invalidate();
        }
        let (status, return_us) = if admit.called && admit.ok && accepted && current {
            if let Some(us) = checked_us {
                ("ok", Some(us))
            } else {
                ("clock_error", None)
            }
        } else if admit.called && admit.ok && accepted {
            ("superseded", None)
        } else if admit.called && !admit.ok {
            ("admit_failed", None)
        } else if !admit.called && accepted {
            ("admit_missing", None)
        } else {
            ("rejected", None)
        };
        self.publish(DispatchOutcome {
            counts,
            admit,
            accepted,
            #[cfg(target_os = "linux")]
            dispatched: false,
            current,
            status,
            return_us,
        });
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn outcome(&self) -> Option<DispatchOutcome> {
        if self.published.load(Ordering::Acquire) {
            return self.outcome.get().copied();
        }
        None
    }
}

pub(crate) struct Returns {
    origin: Instant,
    pub(super) show: OnceLock<u64>,
    pub(crate) hide: OnceLock<u64>,
    pub(super) invalid: AtomicBool,
}

impl Returns {
    fn record(&self, slot: &OnceLock<u64>, end: Instant, current: bool) {
        let us = end
            .checked_duration_since(self.origin)
            .and_then(|elapsed| u64::try_from(elapsed.as_micros()).ok());
        if !current || us.is_none_or(|value| slot.set(value).is_err()) {
            self.invalid.store(true, Ordering::Release);
        }
    }

    pub(crate) fn returned(&self, show: bool, current: impl FnOnce() -> bool) {
        let end = Instant::now();
        self.record(if show { &self.show } else { &self.hide }, end, current());
    }
}

#[test]
fn invalid_return_cannot_be_repaired_by_a_later_observation() {
    let (store, _) = Store::new();
    let start = Instant::now();
    let origin = start + std::time::Duration::from_micros(1);
    assert!(store.x11_origin.set(origin).is_ok());
    for (end, current) in [(start, true), (origin, false), (origin, true)] {
        let attempt = store
            .reserve(&DesiredLayoutPlan::default())
            .unwrap_or_else(|| panic!("slot"));
        let times = attempt.x11.as_ref().unwrap_or_else(|| panic!("x11"));
        times.record(&times.show, end, current);
        times.record(&times.show, origin, true);
        assert!(times.invalid.load(Ordering::Acquire));
    }
}

#[test]
fn gnome_dispatch_slots_are_preallocated_and_reused_by_arc_pointer() {
    let (store, _) = Store::with_gnome_chords(true);
    assert_eq!(store.dispatches.len(), DISPATCHES);
    assert_eq!(store.dispatches.capacity(), DISPATCHES);
    let preallocated_ptrs: Vec<*const DispatchSlot> =
        store.dispatches.iter().map(Arc::as_ptr).collect();
    assert!(
        store
            .dispatches
            .iter()
            .all(|slot| slot.identity().is_none())
    );

    let origin = Instant::now();
    assert!(store.wayland_origin.set(origin).is_ok());
    for i in 0..4 {
        let ordinal = 206 + i;
        let plan = 10 + i as u64;
        let seq = 5 + i as u64;
        let reserved = store
            .reserve_dispatch(ordinal, plan, seq, 7)
            .unwrap_or_else(|| panic!("slot {i}"));
        assert!(Arc::ptr_eq(&reserved, &store.dispatches[i]));
        assert_eq!(Arc::as_ptr(&reserved), preallocated_ptrs[i]);
        let id = reserved
            .identity()
            .unwrap_or_else(|| panic!("identity {i}"));
        assert_eq!(
            (id.ordinal, id.plan, id.seq, id.epoch),
            (ordinal, plan, seq, 7)
        );
        assert_eq!(id.origin, Some(origin));
        // Identity is strictly single-assignment.
        assert!(
            reserved
                .bind(DispatchIdentity {
                    ordinal: 999,
                    plan: 999,
                    seq: 999,
                    epoch: 999,
                    origin: None,
                })
                .is_err()
        );
        let after = reserved
            .identity()
            .unwrap_or_else(|| panic!("identity {i}"));
        assert_eq!(after.ordinal, ordinal);
    }
    assert!(store.dispatches[4].identity().is_none());
}

#[test]
fn disabled_gnome_chords_allocates_no_dispatch_storage_or_clock() {
    let (store, _) = Store::new();
    assert!(!store.gnome_chords_enabled());
    assert!(store.dispatches.is_empty());
    assert_eq!(store.dispatches.capacity(), 0);
    assert!(store.wayland_origin.get().is_none());
    assert!(store.reserve_dispatch(206, 1, 1, 1).is_none());
    assert_eq!(store.dispatch_count.load(Ordering::Relaxed), 0);
    assert!(!store.invalid.load(Ordering::Acquire));
}

#[test]
fn gnome_dispatch_duplicate_reversed_clock_and_post_close_stay_invalid() {
    let (store, _) = Store::with_gnome_chords(true);
    let before = Instant::now();
    let origin = before + std::time::Duration::from_micros(5);
    assert!(store.wayland_origin.set(origin).is_ok());

    let d1 = store
        .reserve_dispatch(206, 10, 5, 1)
        .unwrap_or_else(|| panic!("slot 1"));
    d1.finish_return(
        DispatchCounts {
            shows: 0,
            unhides: 0,
            hides: 50,
        },
        AdmitState {
            called: true,
            ok: true,
        },
        true,
        true,
        before,
    );
    let out1 = d1.outcome().unwrap_or_else(|| panic!("outcome 1"));
    assert_eq!(out1.status, "clock_error");
    assert!(out1.return_us.is_none());
    assert!(store.invalid.load(Ordering::Acquire));

    // A later valid dispatch cannot clear sticky invalid, and duplicate
    // publication must never overwrite the first outcome.
    let d2 = store
        .reserve_dispatch(207, 11, 5, 1)
        .unwrap_or_else(|| panic!("slot 2"));
    d2.finish_return(
        DispatchCounts {
            shows: 50,
            unhides: 50,
            hides: 0,
        },
        AdmitState {
            called: true,
            ok: true,
        },
        true,
        true,
        origin + std::time::Duration::from_micros(25),
    );
    d2.finish_early("superseded", DispatchCounts::default());
    let out2 = d2.outcome().unwrap_or_else(|| panic!("outcome 2"));
    assert_eq!(out2.status, "ok");
    assert_eq!(out2.return_us, Some(25));
    assert!(store.invalid.load(Ordering::Acquire));

    // Publication after store.closed remains unpublished for snapshots.
    let d3 = store
        .reserve_dispatch(208, 12, 6, 1)
        .unwrap_or_else(|| panic!("slot 3"));
    store.closed.store(true, Ordering::SeqCst);
    d3.finish_return(
        DispatchCounts {
            shows: 0,
            unhides: 0,
            hides: 50,
        },
        AdmitState {
            called: true,
            ok: true,
        },
        true,
        true,
        origin + std::time::Duration::from_micros(40),
    );
    assert!(d3.outcome().is_none());
}

// Single-assignment, never recycled. A timeout may drop the JoinHandle
// before the worker has even begun. Only the worker publishes completion.
pub(crate) struct Attempt {
    pub(crate) x11: Option<Returns>,
    #[cfg(any(target_os = "linux", test))]
    pub(super) plan: u64,
    #[cfg(any(target_os = "linux", test))]
    pub(super) seq: u64,
    worker: OnceLock<(&'static str, Option<u128>)>,
    closed: Arc<AtomicBool>,
    published: AtomicBool,
    pub(super) verdict: OnceLock<&'static str>,
    pub(super) admission: OnceLock<&'static str>,
}

impl Attempt {
    #[cfg(test)]
    pub(crate) fn admission_status(&self) -> Option<&'static str> {
        self.admission.get().copied()
    }

    pub(crate) fn admit(
        &self,
        current: bool,
        authorized: bool,
        admitted: bool,
        epoch: Option<u64>,
    ) {
        let status = if !current || (!authorized && self.verdict.get() == Some(&"ack")) {
            "superseded"
        } else if !authorized {
            "blocked"
        } else if !admitted {
            "rejected"
        } else if epoch.is_some() {
            "accepted"
        } else {
            "dispatched"
        };
        let _ = self.admission.set(status);
    }

    pub(crate) fn complete(&self, status: &'static str, ns: Option<u128>) {
        // Eligibility linearizes at the closed load, after the immutable
        // result is complete. A concurrent snapshot may conservatively report
        // unfinished if it observes the slot before the release store.
        if self.worker.set((status, ns)).is_ok() && !self.closed.load(Ordering::SeqCst) {
            self.published.store(true, Ordering::Release);
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn completion(&self) -> (&'static str, Option<u128>) {
        if self.published.load(Ordering::Acquire) {
            return self.worker.get().copied().unwrap_or(("unfinished", None));
        }
        ("unfinished", None)
    }

    pub(crate) fn verdict(&self, status: &'static str) {
        let _ = self.verdict.set(status);
    }
}

pub(crate) struct Intent {
    pub(super) plan: u64,
    pub(super) seq: u64,
    #[cfg(any(target_os = "linux", test))]
    pub(super) hides: usize,
    pub(super) disposition: OnceLock<&'static str>,
}

impl Intent {
    pub(crate) fn finish(&self, status: &'static str) {
        let _ = self.disposition.set(status);
    }
}

pub(crate) struct Store {
    pub(crate) x11_origin: OnceLock<Instant>,
    pub(crate) wayland_origin: OnceLock<Instant>,
    gnome_chords: bool,
    #[cfg(target_os = "linux")]
    pub(super) kwin: Option<Arc<super::KdeServiceWitness>>,
    #[cfg(target_os = "linux")]
    pub(super) releases: Option<Box<super::releases::Releases>>,
    // Taken once, before spawning the actor. Never locked in the actor loop.
    sender: Mutex<Option<oneshot::Sender<Records>>>,
    pub(super) closed: Arc<AtomicBool>,
    pub(super) invalid: Arc<AtomicBool>,
    pub(super) intents: Vec<OnceLock<Intent>>,
    pub(super) attempts: Vec<OnceLock<Arc<Attempt>>>,
    pub(super) dispatches: Vec<Arc<DispatchSlot>>,
    pub(super) intent_count: AtomicUsize,
    pub(super) attempt_count: AtomicUsize,
    pub(super) dispatch_count: AtomicUsize,
}

impl Store {
    #[cfg(test)]
    pub(crate) fn new() -> (Arc<Self>, oneshot::Receiver<Records>) {
        Self::with_gnome_chords(false)
    }

    #[cfg(test)]
    pub(crate) fn with_gnome_chords(gnome_chords: bool) -> (Arc<Self>, oneshot::Receiver<Records>) {
        Self::with_probes(
            gnome_chords,
            #[cfg(target_os = "linux")]
            None,
        )
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn with_probes(
        gnome_chords: bool,
        #[cfg(target_os = "linux")] kwin: Option<Arc<super::KdeServiceWitness>>,
    ) -> (Arc<Self>, oneshot::Receiver<Records>) {
        let (tx, rx) = oneshot::channel();
        let closed = Arc::new(AtomicBool::new(false));
        let invalid = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let enabled = gnome_chords || kwin.is_some();
        #[cfg(not(target_os = "linux"))]
        let enabled = gnome_chords;
        let dispatches = if enabled {
            (0..DISPATCHES)
                .map(|_| DispatchSlot::preallocated(Arc::clone(&closed), Arc::clone(&invalid)))
                .collect()
        } else {
            Vec::new()
        };
        (
            Arc::new(Self {
                x11_origin: OnceLock::new(),
                wayland_origin: OnceLock::new(),
                gnome_chords,
                #[cfg(target_os = "linux")]
                releases: kwin.as_ref().map(|_| Box::default()),
                #[cfg(target_os = "linux")]
                kwin,
                sender: Mutex::new(Some(tx)),
                closed,
                invalid,
                intents: (0..INTENTS).map(|_| OnceLock::new()).collect(),
                attempts: (0..ATTEMPTS).map(|_| OnceLock::new()).collect(),
                dispatches,
                intent_count: AtomicUsize::new(0),
                attempt_count: AtomicUsize::new(0),
                dispatch_count: AtomicUsize::new(0),
            }),
            rx,
        )
    }

    pub(crate) const fn gnome_chords_enabled(&self) -> bool {
        self.gnome_chords
    }

    pub(crate) fn dispatch_enabled(&self) -> bool {
        !self.dispatches.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn is_invalid(&self) -> bool {
        self.invalid.load(Ordering::Acquire)
    }

    pub(crate) fn mark_invalid(&self) {
        self.invalid.store(true, Ordering::Release);
    }

    pub(crate) fn actor(self: &Arc<Self>) -> Option<Box<Actor>> {
        Some(Box::new(Actor {
            sender: self.sender.lock().ok()?.take()?,
            records: Records {
                transactions: Vec::with_capacity(TRANSACTIONS),
                ..Records::default()
            },
            active: None,
            started: None,
            continuation: false,
            store: Arc::clone(self),
            intake_epoch: None,
            pending_hellos: 0,
            active_enqueue_epoch: None,
            first_hotkey_epoch: None,
            track_unexpected: false,
        }))
    }

    pub(crate) fn reserve_dispatch(
        &self,
        ordinal: usize,
        plan: u64,
        seq: u64,
        epoch: u64,
    ) -> Option<Arc<DispatchSlot>> {
        if !self.dispatch_enabled() {
            return None;
        }
        let index = self.dispatch_count.fetch_add(1, Ordering::Relaxed);
        let Some(slot) = self.dispatches.get(index) else {
            self.mark_invalid();
            return None;
        };
        #[cfg(target_os = "linux")]
        if let Some(witness) = &self.kwin {
            if !witness.reserve(index, plan, epoch) {
                self.mark_invalid();
            }
        }
        if slot
            .bind(DispatchIdentity {
                ordinal,
                plan,
                seq,
                epoch,
                origin: self.wayland_origin.get().copied(),
            })
            .is_err()
        {
            self.mark_invalid();
            return None;
        }
        Some(Arc::clone(slot))
    }

    pub(crate) fn record(&self, plan: &DesiredLayoutPlan) {
        if !plan.hides.is_empty() {
            let index = self.intent_count.fetch_add(1, Ordering::Relaxed);
            if let Some(slot) = self.intents.get(index) {
                let _ = slot.set(Intent {
                    plan: plan.plan_id,
                    seq: plan.wal_seq,
                    #[cfg(any(target_os = "linux", test))]
                    hides: plan.hides.len(),
                    disposition: OnceLock::new(),
                });
            }
        }
    }

    pub(crate) fn intent(&self, plan: &DesiredLayoutPlan) -> Option<&Intent> {
        if plan.hides.is_empty() {
            return None;
        }
        let end = self
            .intent_count
            .load(Ordering::Relaxed)
            .min(self.intents.len());
        self.intents[..end]
            .iter()
            .rev()
            .filter_map(OnceLock::get)
            .find(|i| (i.plan, i.seq) == (plan.plan_id, plan.wal_seq))
    }

    pub(crate) fn reserve(&self, plan: &DesiredLayoutPlan) -> Option<Arc<Attempt>> {
        let index = self.attempt_count.fetch_add(1, Ordering::Relaxed);
        let slot = self.attempts.get(index);
        if let Some(intent) = self.intent(plan) {
            intent.finish(if slot.is_some() {
                "submitted"
            } else {
                "overflow"
            });
        }
        let slot = slot?;
        let attempt = Arc::new(Attempt {
            x11: self.x11_origin.get().map(|&origin| Returns {
                origin,
                show: OnceLock::new(),
                hide: OnceLock::new(),
                invalid: AtomicBool::new(false),
            }),
            #[cfg(any(target_os = "linux", test))]
            plan: plan.plan_id,
            #[cfg(any(target_os = "linux", test))]
            seq: plan.wal_seq,
            worker: OnceLock::new(),
            closed: Arc::clone(&self.closed),
            published: AtomicBool::new(false),
            verdict: OnceLock::new(),
            admission: OnceLock::new(),
        });
        let _ = slot.set(Arc::clone(&attempt));
        Some(attempt)
    }
}
