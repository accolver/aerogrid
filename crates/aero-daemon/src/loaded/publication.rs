use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use aero_platform::DesiredLayoutPlan;
use tokio::sync::oneshot;

#[cfg(any(target_os = "linux", test))]
use super::{ATTEMPTS, INTENTS};
use super::{Actor, Records, TRANSACTIONS};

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
    // Taken once, before spawning the actor. Never locked in the actor loop.
    sender: Mutex<Option<oneshot::Sender<Records>>>,
    pub(super) closed: Arc<AtomicBool>,
    pub(super) intents: Vec<OnceLock<Intent>>,
    pub(super) attempts: Vec<OnceLock<Arc<Attempt>>>,
    pub(super) intent_count: AtomicUsize,
    pub(super) attempt_count: AtomicUsize,
}

impl Store {
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn new() -> (Arc<Self>, oneshot::Receiver<Records>) {
        let (tx, rx) = oneshot::channel();
        (
            Arc::new(Self {
                x11_origin: OnceLock::new(),
                sender: Mutex::new(Some(tx)),
                closed: Arc::new(AtomicBool::new(false)),
                intents: (0..INTENTS).map(|_| OnceLock::new()).collect(),
                attempts: (0..ATTEMPTS).map(|_| OnceLock::new()).collect(),
                intent_count: AtomicUsize::new(0),
                attempt_count: AtomicUsize::new(0),
            }),
            rx,
        )
    }

    pub(crate) fn actor(&self) -> Option<Box<Actor>> {
        Some(Box::new(Actor {
            sender: self.sender.lock().ok()?.take()?,
            records: Records {
                transactions: Vec::with_capacity(TRANSACTIONS),
                ..Records::default()
            },
            active: None,
            started: None,
            continuation: false,
        }))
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
