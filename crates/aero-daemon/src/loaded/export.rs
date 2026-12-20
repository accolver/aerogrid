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
                #[cfg(target_os = "linux")]
                if let Some(releases) = &store.releases {
                    row["release_prunes"] = json!(releases.count(idx));
                }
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
        if store.dispatch_enabled() {
            Self::add_dispatches(&mut out, &store, &records, received);
        }
        out
    }

    fn add_dispatches(out: &mut Value, store: &Store, records: &Records, received: bool) {
        let mut any_unfinished = false;
        let dispatches = store
            .dispatches
            .iter()
            .enumerate()
            .filter_map(|(index, d)| d.identity().map(|id| (index, d, id)))
            .map(|(index, d, id)| {
                #[cfg(not(target_os = "linux"))]
                let _ = index;
                let row = d.outcome().unwrap_or_else(|| {
                    any_unfinished = true;
                    DispatchOutcome::unfinished()
                });
                #[cfg(target_os = "linux")]
                if let Some(witness) = &store.kwin {
                    let batch = witness.batch(index);
                    let (shows, unhides, hides) = batch.unwrap_or_default();
                    if batch.is_none()
                        || (shows, unhides, hides)
                            != (row.counts.shows, row.counts.unhides, row.counts.hides)
                        || !matches!((shows, unhides, hides), (50, 50, 0) | (0, 0, 50))
                        || row.status != "returned"
                    {
                        store.mark_invalid();
                    }
                    return json!({
                        "ordinal":id.ordinal, "plan":id.plan, "seq":id.seq, "bridge_gen":id.epoch,
                        "shows":shows, "unhides":unhides, "hides":hides,
                        "dispatched":row.dispatched,
                        "current":row.current, "status":row.status, "return_us":row.return_us,
                    });
                }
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
        out["version"] = json!(2);
        out["capacities"]["dispatches"] = json!(DISPATCHES);
        out["overflow"]["dispatches"] = json!(dispatch_overflow);
        if store.gnome_chords_enabled() {
            out["hellos"] = json!(records.hellos);
            out["cancellations"] = json!(records.cancellations);
        }
        #[cfg(target_os = "linux")]
        if let Some(witness) = &store.kwin {
            let (snapshots, faults) = witness.summary();
            out["snapshots"] = json!(snapshots);
            out["continuity_faults"] = json!(faults);
            if !received
                || snapshots != 1
                || faults != 0
                || records.unexpected_packets != 0
                || dispatches.len() != 200
                || dispatch_overflow != 0
            {
                store.mark_invalid();
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = received;
        out["unexpected_packets"] = json!(records.unexpected_packets);
        out["invalid"] = json!(store.invalid.load(Ordering::Acquire) || any_unfinished);
        out["dispatches"] = json!(dispatches);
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
    Some(LoadedProbe::from_env(profile)?.attach(coordinator))
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct LoadedProbe {
    path: std::path::PathBuf,
    backend: &'static str,
    gnome_chords: bool,
    kwin: Option<Arc<super::KdeServiceWitness>>,
}

#[cfg(target_os = "linux")]
fn private_destination(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        return false;
    };
    path.is_absolute()
        && parent.symlink_metadata().is_ok_and(|m| {
            m.is_dir()
                && m.mode().trailing_zeros() >= 6 // no group or other permissions
                && std::fs::metadata("/proc/self").is_ok_and(|proc| proc.uid() == m.uid())
        })
        && path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(target_os = "linux")]
impl LoadedProbe {
    /// Resolve selection once, before the first backend snapshot.
    #[must_use]
    pub fn from_env(profile: aero_config::TargetProfile) -> Option<Self> {
        Self::select(
            profile,
            std::env::var_os("AEROGRID_LOADED_TIMINGS")?.into(),
            std::env::var_os("AEROGRID_GNOME_CHORD_TIMINGS").as_deref(),
            std::env::var_os("AEROGRID_KWIN_SERVICE_TIMINGS").as_deref(),
        )
    }

    fn select(
        profile: aero_config::TargetProfile,
        path: std::path::PathBuf,
        chord_flag: Option<&OsStr>,
        service_flag: Option<&OsStr>,
    ) -> Option<Self> {
        use aero_config::TargetProfile;
        if !path.is_absolute() {
            return None;
        }
        let backend = match profile {
            TargetProfile::LinuxX11 => "x11",
            TargetProfile::LinuxGnome => "gnome",
            TargetProfile::LinuxKde => "kde",
            _ => return None,
        };
        let gnome_chords = gnome_chords_opt_in(profile, chord_flag);
        let kwin = if profile == TargetProfile::LinuxKde && service_flag == Some(OsStr::new("1")) {
            if !private_destination(&path) {
                return None;
            }
            Some(Arc::new(super::KdeServiceWitness::new()))
        } else {
            None
        };
        Some(Self {
            path,
            backend,
            gnome_chords,
            kwin,
        })
    }

    #[must_use]
    pub fn kwin_witness(&self) -> Option<Arc<super::KdeServiceWitness>> {
        self.kwin.clone()
    }

    pub fn attach(self, coordinator: &mut crate::PlanCoordinator) -> impl FnOnce(bool) + use<> {
        let Self {
            path,
            backend,
            gnome_chords,
            kwin,
        } = self;
        let (store, receiver) = Store::with_probes(gnome_chords, kwin);
        coordinator.loaded = Some(Arc::clone(&store));
        let owner = Owner {
            store,
            receiver,
            backend,
        };
        move |restored| {
            if write(&path, &owner.snapshot(restored)).is_err() {
                eprintln!("loaded timing export failed");
            }
        }
    }
}
