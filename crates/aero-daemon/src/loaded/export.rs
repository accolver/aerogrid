use std::ffi::OsStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::publication::DispatchOutcome;
use super::{ATTEMPTS, DISPATCHES, INTENTS, Records, Store, TRANSACTIONS};

#[cfg(test)]
mod tests;

struct Owner {
    store: Arc<Store>,
    receiver: oneshot::Receiver<Records>,
    backend: &'static str,
}

impl Owner {
    fn snapshot(mut self, restored: bool) -> Value {
        self.store.closed.store(true, Ordering::SeqCst);
        let handoff = self.receiver.try_recv().ok();
        let received = handoff.is_some();
        let records = handoff.unwrap_or_default();
        let store = self.store;
        let intents = store
            .intents
            .iter()
            .filter_map(std::sync::OnceLock::get)
            .map(|i| {
                json!({
                    "plan":i.plan, "seq":i.seq, "hides":i.hides,
                    "disposition":i.disposition.get().copied().unwrap_or("unfinished")
                })
            })
            .collect::<Vec<_>>();
        let attempts = store
            .attempts
            .iter()
            .filter_map(std::sync::OnceLock::get)
            .enumerate()
            .map(|(idx, a)| {
                let (worker, ns) = a.completion();
                let mut row = json!({
                    "ordinal":idx+1, "plan":a.plan, "seq":a.seq, "worker":worker, "ns":ns,
                    "verdict":a.verdict.get().copied().unwrap_or("unfinished"),
                    "admission":a.admission.get().copied().unwrap_or("unfinished")
                });
                if let Some(times) = &a.x11 {
                    row["show_us"] = json!(times.show.get());
                    row["hide_us"] = json!(times.hide.get());
                    row["invalid"] = json!(times.invalid.load(Ordering::Acquire));
                }
                row
            })
            .collect::<Vec<_>>();
        let mut out = json!({
            "version":1, "backend":self.backend, "pid":std::process::id(), "restored":restored,
            "handoff":received, "suspended":records.suspended, "resumed":records.resumed,
            "capacities":{"transactions":TRANSACTIONS,"intents":INTENTS,"attempts":ATTEMPTS},
            "overflow":{"transactions":records.overflow,
                "intents":store.intent_count.load(Ordering::Relaxed).saturating_sub(intents.len()),
                "attempts":store.attempt_count.load(Ordering::Relaxed).saturating_sub(attempts.len())},
            "transactions":records.transactions, "intents":intents, "attempts":attempts
        });
        if store.gnome_chords_enabled() {
            let mut any_unfinished = false;
            let dispatches = store
                .dispatches
                .iter()
                .filter_map(|d| d.identity().map(|id| (d, id)))
                .map(|(d, id)| {
                    let row = d.outcome().unwrap_or_else(|| {
                        any_unfinished = true;
                        DispatchOutcome::unfinished()
                    });
                    json!({
                        "ordinal": id.ordinal,
                        "plan": id.plan,
                        "seq": id.seq,
                        "epoch": id.epoch,
                        "shows": row.counts.shows,
                        "unhides": row.counts.unhides,
                        "hides": row.counts.hides,
                        "admit_called": row.admit.called,
                        "admit_ok": row.admit.ok,
                        "accepted": row.accepted,
                        "current": row.current,
                        "status": row.status,
                        "return_us": row.return_us,
                    })
                })
                .collect::<Vec<_>>();
            let dispatch_overflow = store
                .dispatch_count
                .load(Ordering::Relaxed)
                .saturating_sub(dispatches.len());
            let invalid = store.invalid.load(Ordering::Acquire) || any_unfinished;
            out["version"] = json!(2);
            out["capacities"]["dispatches"] = json!(DISPATCHES);
            out["overflow"]["dispatches"] = json!(dispatch_overflow);
            out["hellos"] = json!(records.hellos);
            out["cancellations"] = json!(records.cancellations);
            out["unexpected_packets"] = json!(records.unexpected_packets);
            out["invalid"] = json!(invalid);
            out["dispatches"] = json!(dispatches);
        }
        out
    }
}

fn gnome_chords_opt_in(profile: aero_config::TargetProfile, chord_flag: Option<&OsStr>) -> bool {
    profile == aero_config::TargetProfile::LinuxGnome && chord_flag.is_some_and(|v| v == "1")
}

#[cfg(target_os = "linux")]
fn write(path: &std::path::Path, data: &Value) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&serde_json::to_vec(data)?)
}

/// Binary wiring only. The returned owner outlives the actor and coordinator.
#[cfg(target_os = "linux")]
pub fn configure_loaded_probe(
    coordinator: &mut crate::PlanCoordinator,
    profile: aero_config::TargetProfile,
) -> Option<impl FnOnce(bool) + use<>> {
    use aero_config::TargetProfile;
    let path = std::path::PathBuf::from(std::env::var_os("AEROGRID_LOADED_TIMINGS")?);
    if !path.is_absolute() {
        return None;
    }
    let backend = match profile {
        TargetProfile::LinuxX11 => "x11",
        TargetProfile::LinuxGnome => "gnome",
        TargetProfile::LinuxKde => "kde",
        _ => return None,
    };
    let chord_flag = std::env::var_os("AEROGRID_GNOME_CHORD_TIMINGS");
    let gnome_chords = gnome_chords_opt_in(profile, chord_flag.as_deref());
    let (store, receiver) = Store::with_gnome_chords(gnome_chords);
    coordinator.loaded = Some(Arc::clone(&store));
    let owner = Owner {
        store,
        receiver,
        backend,
    };
    Some(move |restored| {
        if write(&path, &owner.snapshot(restored)).is_err() {
            eprintln!("loaded timing export failed");
        }
    })
}
