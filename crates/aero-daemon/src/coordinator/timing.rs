//! Opt-in X11 and GNOME debug-windows evidence. Offsets are microseconds from submission
//! to `spawn_blocking`, not durations to sum: the arrival barrier overlaps I/O.
use std::collections::VecDeque;
use std::fmt::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::wal::WalPublication;
use aero_platform::{DesiredLayoutPlan, PlatformWindowHandle};

const HISTORY: usize = 6;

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
}

impl History {
    pub fn gnome() -> Self {
        Self {
            gnome: true,
            ..Self::default()
        }
    }

    pub fn begin(&self, plan: &DesiredLayoutPlan) -> Option<Arc<Attempt>> {
        let attempt = Arc::new(Attempt {
            plan: plan.plan_id,
            seq: plan.wal_seq,
            disk: WalPublication {
                gnome: self.gnome.then(Default::default),
                ..WalPublication::default()
            },
            targets: plan.hides.iter().take(32).map(|e| e.handle).collect(),
            ..Attempt::default()
        });
        let mut recent = self.recent.lock().ok()?;
        if recent.len() == HISTORY {
            recent.pop_front();
        }
        recent.push_back(attempt.clone());
        // Publish the origin before a reader can see this attempt.
        let _ = attempt.submitted.set(Instant::now());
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
