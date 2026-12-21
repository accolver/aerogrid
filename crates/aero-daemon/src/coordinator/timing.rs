//! Opt-in Linux debug-windows evidence. Offsets are microseconds from submission
//! to `spawn_blocking`, not durations to sum: the arrival barrier overlaps I/O.
use std::collections::VecDeque;
use std::fmt::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::wal::WalPublication;
#[cfg(target_os = "linux")]
use aero_backend_linux_wayland::kde::{KwinDelivery, KwinWalTrace};
use aero_platform::{DesiredLayoutPlan, PlatformWindowHandle};

const HISTORY: usize = 6;
const DECISIONS: usize = 8;

struct Hide {
    plan: u64,
    seq: u64,
    epoch: Option<u64>,
    hides: usize,
    decision: OnceLock<&'static str>,
}

#[derive(Default)]
pub(super) struct Decision(Option<Arc<Hide>>);

#[cfg(all(test, target_os = "linux"))]
#[test]
fn kwin_busy_and_eviction_are_explicit() -> Result<(), Box<dyn std::error::Error>> {
    let history = History::kwin(Arc::default());
    for plan_id in 1..=7 {
        let plan = DesiredLayoutPlan {
            plan_id,
            ..Default::default()
        };
        history.begin(&plan, 0).ok_or("missing submission")?;
    }
    let snapshot: serde_json::Value =
        serde_json::from_str(&history.kwin_snapshot().ok_or("missing snapshot")?)?;
    assert_eq!(snapshot["evicted"], true);
    let rows = snapshot["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0]["plan"], 2);
    assert_eq!(rows[5]["plan"], 7);
    let _guard = history.recent.lock().map_err(|_| "lock")?;
    assert_eq!(history.kwin_snapshot().as_deref(), Some("busy"));
    Ok(())
}

#[cfg(all(test, target_os = "linux", debug_assertions))]
#[test]
fn gnome_open_sample_is_opt_in_and_finishes_before_write() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::wal::{
        DiskWalWriter, WalDocument, WalWriter, read_and_verify_wal, tests::sample_payload,
    };

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("state/recovery.json");
    let writer = DiskWalWriter::new(path.clone());
    let history = History::gnome();
    for (seq, writer) in [
        (1, &writer),
        (
            2,
            &DiskWalWriter::new(path.clone()).with_gnome_open_scheduler(),
        ),
    ] {
        let attempt = Arc::new(Attempt {
            seq,
            disk: WalPublication {
                gnome: Some(crate::wal::GnomePreparation::default()),
                ..Default::default()
            },
            ..Default::default()
        });
        let _ = attempt.submitted.set(Instant::now());
        let doc = WalDocument::seal(sample_payload(seq))?;
        writer.write_observed(&doc, &attempt.disk)?;
        assert_eq!(read_and_verify_wal(&path)?, Some(doc));
        history
            .recent
            .lock()
            .unwrap_or_else(|e| panic!("{e}"))
            .push_back(attempt);
    }
    let mut out = String::new();
    history.append(None, &mut out);
    let lines: Vec<_> = out.trim().lines().collect();
    assert_eq!(lines.len(), 2);
    for line in &lines {
        assert!(line.contains(" opening=Some(") && line.contains(" opened=Some("));
        assert!(!line.contains(" sched="));
    }
    assert!(!lines[0].contains("open_sched="));
    assert!(lines[1].contains(" open_sched=complete pre_ns="));
    Ok(())
}

#[cfg(all(test, target_os = "linux", debug_assertions))]
#[test]
fn in_flight_scheduler_sample_is_not_a_zero_delta() {
    let history = History::default();
    let attempt = Arc::new(Attempt::default());
    let _ = attempt.submitted.set(Instant::now());
    let _ = attempt.disk.scheduler.set(OnceLock::new());
    let _ = attempt.disk.rename.set(Instant::now());
    let _ = attempt.disk.result.set((Instant::now(), true));
    history
        .recent
        .lock()
        .unwrap_or_else(|e| panic!("{e}"))
        .push_back(attempt);
    let mut out = String::new();
    history.append(Some(PlatformWindowHandle(1)), &mut out);
    assert!(out.contains("renamed=Some(("));
    assert!(out.ends_with(" sched=incomplete"));
    assert!(!out.contains("cpu_ns="));
}

#[derive(Default)]
pub(super) struct History {
    recent: Mutex<VecDeque<Arc<Attempt>>>,
    gnome: bool,
    #[cfg(target_os = "linux")]
    kwin: Option<Arc<KwinWalTrace>>,
    #[cfg(target_os = "linux")]
    pub enabled: std::sync::atomic::AtomicBool,
    hides: Mutex<VecDeque<Arc<Hide>>>,
}

#[cfg(test)]
#[test]
fn gnome_snapshot_never_waits_for_either_history() {
    let history = History::gnome();
    let hide = Arc::new(Hide {
        plan: 4,
        seq: 3,
        epoch: Some(1),
        hides: 2,
        decision: OnceLock::new(),
    });
    let mut out = String::new();
    {
        let mut guard = history.hides.lock().unwrap_or_else(|e| panic!("{e}"));
        guard.push_back(hide.clone());
        history.append_decisions(&mut out);
        assert_eq!(out, "\ngnome_hide: busy");
    }
    let _guard = history.recent.lock().unwrap_or_else(|e| panic!("{e}"));
    out.clear();
    history.append(None, &mut out);
    history.append_decisions(&mut out);
    assert!(out.starts_with("\ngnome_wal_us: busy\ngnome_hide: "));
    assert!(out.ends_with("decision=pending"));
    Decision(Some(hide)).finish("submitted");
    out.clear();
    history.append_decisions(&mut out);
    assert!(out.ends_with("decision=submitted"));
}

#[derive(Default)]
pub(super) struct Attempt {
    plan: u64,
    seq: u64,
    targets: Vec<PlatformWindowHandle>,
    pub submitted: OnceLock<Instant>,
    pub worker: OnceLock<Instant>,
    pub disk: WalPublication,
    pub returned: OnceLock<(Instant, &'static str)>,
    pub wait: OnceLock<Instant>,
    pub verdict: OnceLock<(Instant, &'static str)>,
    pub dispatch: OnceLock<Instant>,
    #[cfg(target_os = "linux")]
    pub delivery: Option<Arc<KwinDelivery>>,
    #[cfg(target_os = "linux")]
    pub stage: OnceLock<(Instant, bool, bool)>,
    #[cfg(target_os = "linux")]
    pub hide_return: OnceLock<(Instant, bool)>,
    #[cfg(target_os = "linux")]
    evicted: bool,
}

#[cfg(target_os = "linux")]
impl History {
    pub fn is_kwin(&self) -> bool {
        self.kwin.is_some()
    }

    pub fn kwin(trace: Arc<KwinWalTrace>) -> Self {
        Self {
            kwin: Some(trace),
            enabled: std::sync::atomic::AtomicBool::new(true),
            ..Self::default()
        }
    }

    pub fn epoch(&self) -> u64 {
        self.kwin.as_ref().map_or(0, |trace| trace.epoch())
    }

    pub fn kwin_snapshot(&self) -> Option<String> {
        self.kwin.as_ref()?;
        Some(self.snapshot_json().unwrap_or_else(|| "busy".to_owned()))
    }

    fn snapshot_json(&self) -> Option<String> {
        let snapshot = self.recent.try_lock().ok()?.clone();
        let mut origin = None;
        let mut attempts = Vec::with_capacity(snapshot.len());
        for t in &snapshot {
            let start = *t.submitted.get()?;
            let us = |at: &Instant| at.duration_since(start).as_micros();
            // Read dependents first. Delivery can race the synchronous dispatch
            // return; neither is a prerequisite for the other.
            let dispatch = t.hide_return.get();
            let delivery = t.delivery.as_ref()?.try_snapshot()?;
            let dispatch_entry = t.dispatch.get();
            let stage = t.stage.get();
            let verdict = t.verdict.get();
            let returned = t.returned.get();
            let renamed = t.disk.result.get();
            let rename = t.disk.rename.get();
            let locked = t.disk.locked.get();
            attempts.push(serde_json::json!({
                "plan": t.plan, "wal_seq": t.seq,
                "submitted_us": start.duration_since(*origin.get_or_insert(start)).as_micros(),
                "worker_us": t.worker.get().map(us),
                "locked_us": locked.map(us), "rename_us": rename.map(us),
                "renamed_us": renamed.map(|v| us(&v.0)), "published": renamed.map(|v| v.1),
                "returned_us": returned.map(|v| us(&v.0)), "writer": returned.map(|v| v.1),
                "wait_us": t.wait.get().map(us),
                "verdict_us": verdict.map(|v| us(&v.0)), "verdict": verdict.map(|v| v.1),
                "stage_us": stage.map(|v| us(&v.0)), "current": stage.map(|v| v.1),
                "authorized": stage.map(|v| v.2),
                "dispatch_us": dispatch_entry.map(us),
                "dispatch_return_us": dispatch.map(|v| us(&v.0)),
                "current_on_return": dispatch.map(|v| v.1), "delivery": delivery,
            }));
        }
        Some(
            serde_json::json!({
                "pid": std::process::id(),
                "evicted": snapshot.back().is_some_and(|t| t.evicted),
                "attempts": attempts
            })
            .to_string(),
        )
    }
}

impl Decision {
    pub fn enter(history: Option<&History>, packet: &crate::DispatchedPlanPacket) -> Self {
        let Some(history) = history else {
            return Self::default();
        };
        if !history.gnome
            || packet.plan.hides.is_empty()
            || !(packet.requires_gnome_hello || packet.gnome_epoch.is_some())
        {
            return Decision::default();
        }
        let Ok(mut hides) = history.hides.lock() else {
            return Decision::default();
        };
        if hides.len() == DECISIONS {
            hides.pop_front();
        }
        let hide = Arc::new(Hide {
            plan: packet.plan.plan_id,
            seq: packet.plan.wal_seq,
            epoch: packet.gnome_epoch,
            hides: packet.plan.hides.len(),
            decision: OnceLock::new(),
        });
        hides.push_back(hide.clone());
        Self(Some(hide))
    }

    pub fn finish(self, reason: &'static str) {
        if let Some(slot) = self.0 {
            let _ = slot.decision.set(reason);
        }
    }
}

impl History {
    pub fn append_decisions(&self, out: &mut String) {
        let Ok(hides) = self.hides.try_lock() else {
            out.push_str("\ngnome_hide: busy");
            return;
        };
        let snapshot = hides.clone();
        drop(hides);
        for h in snapshot {
            let reason = h.decision.get().copied().unwrap_or("pending");
            let _ = write!(
                out,
                "\ngnome_hide: plan={} seq={} epoch={:?} hides={} decision={reason}",
                h.plan, h.seq, h.epoch, h.hides
            );
        }
    }

    pub fn gnome() -> Self {
        Self {
            gnome: true,
            ..Self::default()
        }
    }

    pub fn begin(
        &self,
        plan: &DesiredLayoutPlan,
        #[cfg(target_os = "linux")] epoch: u64,
    ) -> Option<Arc<Attempt>> {
        let mut recent = self.recent.lock().ok()?;
        let submitted = Instant::now();
        let attempt = Arc::new(Attempt {
            plan: plan.plan_id,
            seq: plan.wal_seq,
            disk: WalPublication {
                gnome: self.gnome.then(Default::default),
                ..WalPublication::default()
            },
            targets: plan.hides.iter().take(32).map(|e| e.handle).collect(),
            #[cfg(target_os = "linux")]
            delivery: self
                .kwin
                .as_ref()
                .map(|trace| trace.begin(plan.plan_id, epoch, submitted, &plan.hides)),
            #[cfg(target_os = "linux")]
            evicted: recent.len() == HISTORY,
            ..Attempt::default()
        });
        if recent.len() == HISTORY {
            recent.pop_front();
        }
        recent.push_back(attempt.clone());
        // Publish the origin before a reader can see this attempt.
        let _ = attempt.submitted.set(submitted);
        Some(attempt)
    }

    pub fn append(&self, handle: Option<PlatformWindowHandle>, out: &mut String) {
        let label = if handle.is_some() {
            "x11_wal_us"
        } else {
            "gnome_wal_us"
        };
        let Ok(recent) = self.recent.try_lock() else {
            let _ = write!(out, "\n{label}: busy");
            return;
        };
        let snapshot = recent.clone();
        drop(recent);
        // One monotonic origin for this snapshot, even after ring eviction.
        let mut origin = None;
        for t in snapshot {
            let Some(start) = t.submitted.get() else {
                continue;
            };
            let us = |at: &Instant| at.duration_since(*start).as_micros();
            // Sample dependents first: a concurrent completion must not show an
            // ACK without its writer return, or a dispatch without its ACK.
            let dispatch = t.dispatch.get().map(us);
            let verdict = t.verdict.get().map(|(at, kind)| (us(at), kind));
            let wait = t.wait.get().map(us);
            let returned = t.returned.get().map(|(at, kind)| (us(at), kind));
            #[cfg(all(target_os = "linux", debug_assertions))]
            let sample = t.disk.scheduler.get().and_then(OnceLock::get);
            let renamed = t.disk.result.get().map(|(at, ok)| (us(at), ok));
            let rename = t.disk.rename.get().map(us);
            #[cfg(all(target_os = "linux", debug_assertions))]
            let mut open_sample = None;
            #[cfg(all(target_os = "linux", debug_assertions))]
            let mut opening = None;
            let preparation = t.disk.gnome.as_ref().map(|p| {
                let closed = p.closed.get().map(us);
                let write_done = p.write_done.get().map(us);
                #[cfg(all(target_os = "linux", debug_assertions))]
                {
                    open_sample = p.open_scheduler.get().map(OnceLock::get);
                }
                let opened = p.opened.get().map(us);
                #[cfg(all(target_os = "linux", debug_assertions))]
                {
                    opening = p.opening.get().map(us);
                }
                let encoded = p.encoded.get().map(us);
                let dir_ready = p.dir_ready.get().map(us);
                (dir_ready, encoded, opened, write_done, closed)
            });
            let locked = t.disk.locked.get().map(us);
            let queue = t.worker.get().map(us);
            let _ = write!(out, "\n{label}: plan={}", t.plan);
            if handle.is_none() {
                let submitted = start.duration_since(*origin.get_or_insert(*start));
                let _ = write!(out, " submitted_us={}", submitted.as_micros());
            }
            let _ = write!(out, " seq={}", t.seq);
            if let Some(handle) = handle {
                let _ = write!(out, " in_first32={}", t.targets.contains(&handle));
                if let Some(reused) = t.disk.reused.get() {
                    let _ = write!(out, " reused={reused}");
                }
            }
            let _ = write!(out, " queue={queue:?} locked={locked:?}");
            if let Some((dir_ready, encoded, opened, write_done, closed)) = preparation {
                let _ = write!(out, " dir_ready={dir_ready:?} encoded={encoded:?}");
                #[cfg(all(target_os = "linux", debug_assertions))]
                let _ = write!(out, " opening={opening:?}");
                let _ = write!(
                    out,
                    " opened={opened:?} write_done={write_done:?} closed={closed:?}"
                );
            }
            let _ = write!(
                out,
                " rename={rename:?} renamed={renamed:?} returned={returned:?} wait={wait:?} verdict={verdict:?} hide_dispatch={dispatch:?}"
            );
            #[cfg(all(target_os = "linux", debug_assertions))]
            if let Some(report) = sample {
                report.append(out, "sched");
            } else if t.disk.scheduler.get().is_some() {
                // Never re-read the completion after sampling rename/result.
                out.push_str(" sched=incomplete");
            }
            #[cfg(all(target_os = "linux", debug_assertions))]
            match open_sample {
                Some(Some(report)) => report.append(out, "open_sched"),
                Some(None) => out.push_str(" open_sched=incomplete"),
                None => {}
            }
        }
    }
}
