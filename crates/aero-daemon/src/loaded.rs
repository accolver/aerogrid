//! Private loaded-fixture measurements (TDD §12.2). No control or recovery
//! decision may depend on this observer, including when its storage fills.
use std::time::Instant;

use aero_cli_args::{CmdArgs, Shell, WorkspaceTarget};
use aero_platform::DesiredLayoutPlan;
use serde::Serialize;
use tokio::sync::oneshot;

use crate::brain::{QueuedTransaction, TransactionOrigin};

mod publication;
pub(crate) use publication::{Attempt, Store};

const TRANSACTIONS: usize = 1024;
#[cfg(any(target_os = "linux", test))]
const INTENTS: usize = 2048;
#[cfg(any(target_os = "linux", test))]
const ATTEMPTS: usize = 2048;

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
}

pub(crate) struct Actor {
    records: Records,
    sender: oneshot::Sender<Records>,
    active: Option<Transaction>,
    started: Option<Instant>,
    continuation: bool,
}

impl Actor {
    pub(crate) fn activate(&mut self, queued: &QueuedTransaction) {
        self.continuation = false;
        self.active = None;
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
        self.active = Some(Transaction {
            ingress_us: queued.hotkey_at.map(|at| at.0),
            ordinal: self.records.transactions.len() + 1,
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

    pub(crate) fn packet(&mut self, plan: &DesiredLayoutPlan) {
        let Some(tx) = &mut self.active else { return };
        if tx.kind != "none" {
            tx.kind = "multiple";
            return;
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
    }

    pub(crate) fn finish(&mut self, exit: Option<i32>) {
        let Some(start) = self.started.take() else {
            return;
        };
        let ns = start.elapsed().as_nanos();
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
