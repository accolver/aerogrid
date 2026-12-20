//! Private loaded-fixture measurements (TDD §12.2). No control or recovery
//! decision may depend on this observer, including when its storage fills.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use aero_cli_args::{CmdArgs, Shell, WorkspaceTarget};
use aero_platform::{DesiredLayoutPlan, PlatformEvent};
use serde::Serialize;
use tokio::sync::oneshot;

use crate::brain::{QueuedTransaction, TransactionOrigin};

mod publication;
pub(crate) use publication::{AdmitState, Attempt, DispatchCounts, GnomeDispatch, Store};

const TRANSACTIONS: usize = 1024;
#[cfg(any(target_os = "linux", test))]
const INTENTS: usize = 2048;
#[cfg(any(target_os = "linux", test))]
const ATTEMPTS: usize = 2048;
#[cfg(any(target_os = "linux", test))]
const DISPATCHES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HotkeyEpoch {
    #[default]
    Unchecked,
    Valid(u64),
    Invalid,
}

#[derive(Serialize)]
struct Transaction {
    #[serde(skip_serializing_if = "Option::is_none")]
    ingress_us: Option<u64>,
    ordinal: usize,
    origin: &'static str,
    target: u8,
    outcome: &'static str,
    ns: Option<u128>,
    kind: &'static str,
    plan: u64,
    seq: u64,
    hides: usize,
    shows: usize,
}

#[derive(Default)]
pub(crate) struct Records {
    transactions: Vec<Transaction>,
    overflow: usize,
    suspended: usize,
    resumed: usize,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    hellos: usize,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    cancellations: usize,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    unexpected_packets: usize,
}

pub(crate) struct Actor {
    records: Records,
    sender: oneshot::Sender<Records>,
    active: Option<Transaction>,
    started: Option<Instant>,
    continuation: bool,
    gnome_chords: bool,
    invalid: Arc<AtomicBool>,
    intake_epoch: Option<u64>,
    pending_hellos: usize,
    active_enqueue_epoch: Option<u64>,
    first_hotkey_epoch: Option<u64>,
    track_unexpected: bool,
}

impl Actor {
    pub(crate) fn observe_intake(&mut self, event: &PlatformEvent) {
        if !self.gnome_chords {
            return;
        }
        match event {
            PlatformEvent::BridgeReconnected {
                gnome: Some(snapshot),
                ..
            } => {
                self.records.hellos += 1;
                self.pending_hellos += 1;
                self.intake_epoch = Some(snapshot.epoch);
            }
            PlatformEvent::BridgeDragCancelled { .. } => {
                self.records.cancellations += 1;
            }
            _ => {}
        }
    }

    pub(crate) fn hello_reduced(&mut self) {
        if self.gnome_chords {
            self.pending_hellos = self.pending_hellos.saturating_sub(1);
        }
    }

    pub(crate) fn capture_hotkey_epoch(&self, brain_epoch: Option<u64>) -> HotkeyEpoch {
        if !self.gnome_chords {
            return HotkeyEpoch::Unchecked;
        }
        if self.pending_hellos > 0 {
            return HotkeyEpoch::Invalid;
        }
        match (self.intake_epoch, brain_epoch) {
            (Some(intake), Some(brain)) if intake != 0 && intake == brain => {
                HotkeyEpoch::Valid(intake)
            }
            _ => HotkeyEpoch::Invalid,
        }
    }

    fn note_hotkey_epoch(&mut self, epoch: u64) {
        if epoch == 0 {
            self.invalid.store(true, Ordering::Release);
            return;
        }
        if self.first_hotkey_epoch.is_some_and(|first| first != epoch) {
            self.invalid.store(true, Ordering::Release);
        } else {
            self.first_hotkey_epoch.get_or_insert(epoch);
        }
    }

    pub(crate) fn activate(&mut self, queued: &QueuedTransaction) {
        self.continuation = false;
        self.active = None;
        self.active_enqueue_epoch = None;
        let Shell::Cmd(CmdArgs::Workspace {
            target: WorkspaceTarget::Direct(name),
            auto_back_and_forth: false,
            wrap_around: false,
            fail_if_noop: false,
            explicit_stdin: None,
        }) = &queued.shell
        else {
            return;
        };
        if queued.anchor_window.is_some() || queued.anchor_workspace.is_some() {
            return;
        }
        let origin = match queued.origin {
            TransactionOrigin::Ipc { .. } => "ipc",
            TransactionOrigin::Hotkey { .. } => "hotkey",
            _ => return,
        };
        let target = match name.as_str() {
            "1" => 1,
            "2" => 2,
            _ => return,
        };
        let ordinal = self.records.transactions.len() + self.records.overflow + 1;
        if self.gnome_chords {
            if ordinal >= 2 {
                self.track_unexpected = true;
            }
            if origin == "hotkey" {
                match queued.gnome_epoch {
                    HotkeyEpoch::Valid(ep) if ep != 0 && self.pending_hellos == 0 => {
                        self.active_enqueue_epoch = Some(ep);
                        self.note_hotkey_epoch(ep);
                    }
                    _ => {
                        self.invalid.store(true, Ordering::Release);
                    }
                }
            }
        }
        self.active = Some(Transaction {
            ingress_us: queued.hotkey_at.map(|at| at.0),
            ordinal,
            origin,
            target,
            outcome: "ok",
            ns: None,
            kind: "none",
            plan: 0,
            seq: 0,
            hides: 0,
            shows: 0,
        });
    }

    pub(crate) fn enter(&mut self) {
        if self.continuation {
            self.records.resumed += 1;
        } else if self.active.is_some() {
            self.started = Some(Instant::now());
        }
    }

    pub(crate) fn packet(
        &mut self,
        plan: &DesiredLayoutPlan,
        store: Option<&Store>,
        gnome_epoch: Option<u64>,
        async_plan: bool,
    ) -> Option<Arc<GnomeDispatch>> {
        let Some(tx) = &mut self.active else {
            if self.gnome_chords && self.track_unexpected {
                self.records.unexpected_packets += 1;
            }
            return None;
        };
        if tx.kind != "none" {
            tx.kind = "multiple";
            if self.gnome_chords {
                if self.track_unexpected {
                    self.records.unexpected_packets += 1;
                }
                if tx.origin == "hotkey" {
                    self.invalid.store(true, Ordering::Release);
                }
            }
            return None;
        }
        tx.plan = plan.plan_id;
        tx.seq = plan.wal_seq;
        tx.hides = plan.hides.len();
        tx.shows = plan.show_and_move.len();
        tx.kind = if tx.hides > 0 {
            "hide"
        } else if tx.shows > 0 {
            "show"
        } else {
            "other"
        };
        let is_hotkey = tx.origin == "hotkey";
        let ordinal = tx.ordinal;
        if self.gnome_chords && is_hotkey && async_plan {
            let matches_enqueue = self
                .active_enqueue_epoch
                .is_some_and(|ep| ep != 0 && Some(ep) == gnome_epoch);
            if self.pending_hellos > 0 || !matches_enqueue {
                self.invalid.store(true, Ordering::Release);
            }
            if let Some(ep) = gnome_epoch {
                self.note_hotkey_epoch(ep);
            } else {
                self.invalid.store(true, Ordering::Release);
            }
            return store.and_then(|s| {
                s.reserve_gnome_dispatch(
                    ordinal,
                    plan.plan_id,
                    plan.wal_seq,
                    gnome_epoch.unwrap_or(0),
                )
            });
        }
        None
    }

    pub(crate) fn finish(&mut self, exit: Option<i32>) {
        let Some(start) = self.started.take() else {
            return;
        };
        let ns = start.elapsed().as_nanos();
        self.active_enqueue_epoch = None;
        let Some(mut tx) = self.active.take() else {
            return;
        };
        if let Some(code) = exit {
            tx.outcome = if code == 0 { "ok" } else { "error" };
            tx.ns = Some(ns);
        } else {
            tx.outcome = "suspended";
            self.records.suspended += 1;
            self.continuation = true;
        }
        if self.records.transactions.len() == TRANSACTIONS {
            self.records.overflow += 1;
        } else {
            self.records.transactions.push(tx);
        }
    }

    pub(crate) fn handoff(self) {
        let _ = self.sender.send(self.records);
    }
}

#[cfg(any(target_os = "linux", test))]
mod export;
#[cfg(target_os = "linux")]
pub use export::configure_loaded_probe;
