//! Optional, local observations only. Writers run under the bridge lock, then
//! take the registry and one delivery at a time. Registration never enters
//! the bridge. Brain only reads the atomic serial or tries one delivery lock.

use super::{KWinBridgeEvent, KWinBridgeState, KWinCommand, KWinHandleBijection};
use aero_platform::{PlatformWindowHandle, WindowHideOp};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Default)]
pub struct KwinWalTrace {
    epoch: AtomicU64,
    recent: Mutex<VecDeque<Arc<KwinDelivery>>>,
}

#[derive(Debug)]
pub struct KwinDelivery {
    plan_id: u64,
    submitted: Instant,
    data: Mutex<Delivery>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Delivery {
    epoch: u64,
    dispatch_epoch: Option<u64>,
    total: u64,
    translated: Option<u64>,
    queued_us: Option<u64>,
    seq: Option<u64>,
    poll: Option<u64>,
    offered_us: Option<u64>,
    ack_us: Option<u64>,
    evicted_us: Option<u64>,
    replays: u64,
    targets: Vec<Target>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Target {
    handle: u64,
    tx_gen: u64,
    inserted: bool,
    superseded_us: Option<u64>,
    retired_us: Option<u64>,
    receipt_us: Option<u64>,
    batch: Option<u64>,
    receipt: Option<&'static str>,
    #[serde(skip)]
    collision: bool,
    // A destroyed UUID can be re-registered under another handle. An old
    // receipt then has no way to distinguish a reused generation.
    #[serde(skip)]
    uuid: Option<Arc<str>>,
}

impl KwinDelivery {
    #[doc(hidden)]
    #[must_use]
    pub fn try_snapshot(&self) -> Option<impl Serialize + use<>> {
        Some(self.data.try_lock().ok()?.clone())
    }
}

impl KwinWalTrace {
    #[doc(hidden)]
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn begin(
        &self,
        plan_id: u64,
        epoch: u64,
        submitted: Instant,
        hides: &[WindowHideOp],
    ) -> Arc<KwinDelivery> {
        let delivery = Arc::new(KwinDelivery {
            plan_id,
            submitted,
            data: Mutex::new(Delivery {
                epoch,
                total: hides.len() as u64,
                targets: hides
                    .iter()
                    .take(8)
                    .map(|op| Target {
                        handle: op.handle.0,
                        tx_gen: op.tx_gen,
                        ..Target::default()
                    })
                    .collect(),
                ..Delivery::default()
            }),
        });
        let mut recent = self
            .recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recent.len() == 6 {
            recent.pop_front();
        }
        recent.push_back(delivery.clone());
        delivery
    }

    fn visit(&self, mut f: impl FnMut(u64, &mut Delivery, u64)) {
        let now = Instant::now();
        let recent = self
            .recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in recent.iter() {
            let us =
                u64::try_from(now.duration_since(entry.submitted).as_micros()).unwrap_or(u64::MAX);
            if let Ok(mut data) = entry.data.lock() {
                f(entry.plan_id, &mut data, us);
            }
        }
    }

    pub(super) fn handshake(&self) {
        self.retire(|_| true);
        self.epoch.fetch_add(1, Ordering::Release);
    }

    pub(super) fn dispatch(
        &self,
        state: &KWinBridgeState,
        plan_id: u64,
        input: &[WindowHideOp],
        translated: usize,
    ) {
        let epoch = self.epoch();
        let mut prior = Vec::new();
        self.visit(|_, data, _| {
            if data.dispatch_epoch == Some(epoch) {
                prior.extend(
                    data.targets
                        .iter()
                        .filter_map(|t| Some((t.uuid.clone()?, t.tx_gen))),
                );
            }
        });
        self.visit(|id, data, us| {
            if id != plan_id
                || data.dispatch_epoch.is_some()
                || data.total != input.len() as u64
                || data
                    .targets
                    .iter()
                    .zip(input)
                    .any(|(t, op)| t.handle != op.handle.0 || t.tx_gen != op.tx_gen)
            {
                return;
            }
            data.dispatch_epoch = Some(epoch);
            data.translated = Some(translated as u64);
            if translated == 0 {
                return;
            }
            let Some((seq, KWinCommand::HideAndFocus { hides, .. })) = state.replay_buffer.back()
            else {
                return;
            };
            data.seq = Some(*seq);
            data.queued_us = Some(us);
            for t in &mut data.targets {
                let Some(uuid) = state.handles.uuid_for(PlatformWindowHandle(t.handle)) else {
                    continue;
                };
                let mut matches = hides
                    .iter()
                    .filter(|h| h.internal_id == uuid && h.tx_gen == t.tx_gen);
                t.inserted = matches.next().is_some();
                // Real KWin IDs are UUIDs. Never retain arbitrarily long
                // bridge strings; an unsupported identity gets no receipt.
                if t.inserted && uuid.len() <= 128 {
                    t.uuid = Some(Arc::from(uuid));
                    t.collision = matches.next().is_some()
                        || prior
                            .iter()
                            .any(|(id, generation)| id.as_ref() == uuid && *generation == t.tx_gen);
                }
            }
        });
    }

    pub(super) fn evict(&self, seq: u64) {
        self.visit(|_, data, us| {
            if data.seq == Some(seq) && data.dispatch_epoch == Some(self.epoch()) {
                data.evicted_us = Some(us);
            }
        });
    }

    pub(super) fn poll(&self, state: &KWinBridgeState, ack: u64) {
        let epoch = self.epoch();
        self.visit(|_, data, us| {
            let Some(seq) = data.seq else { return };
            if epoch == 0 || data.epoch != epoch || data.dispatch_epoch != Some(epoch) {
                return;
            }
            if seq <= ack {
                if data.offered_us.is_some() {
                    data.ack_us.get_or_insert(us);
                }
            } else if state.replay_buffer.iter().any(|(s, _)| *s == seq) {
                if data.offered_us.is_some() {
                    data.replays = data.replays.saturating_add(1);
                } else {
                    data.offered_us = Some(us);
                    data.poll = Some(state.poll_generation);
                }
            }
        });
    }

    fn live(&self, mut f: impl FnMut(&mut Target, u64, bool)) {
        let epoch = self.epoch();
        self.visit(|_, data, us| {
            if epoch != 0 && data.dispatch_epoch == Some(epoch) && data.epoch == epoch {
                for t in &mut data.targets {
                    if t.inserted && t.retired_us.is_none() {
                        f(t, us, data.offered_us.is_some());
                    }
                }
            }
        });
    }

    pub(super) fn supersede(&self, handle: PlatformWindowHandle, tx_gen: u64) {
        self.live(|t, us, _| {
            if t.handle == handle.0 {
                t.superseded_us.get_or_insert(us);
                t.collision |= t.tx_gen == tx_gen;
            }
        });
    }

    pub(super) fn retire(&self, removed: impl Fn(PlatformWindowHandle) -> bool) {
        self.live(|t, us, _| {
            if removed(PlatformWindowHandle(t.handle)) {
                t.retired_us = Some(us);
            }
        });
    }

    pub(super) fn receipt(
        &self,
        handles: &KWinHandleBijection,
        event: &KWinBridgeEvent,
        batch: Option<u64>,
    ) {
        let (uuid, generation, kind) = match event {
            KWinBridgeEvent::WindowHidden {
                internal_id,
                tx_gen,
            } => (internal_id, *tx_gen, "hidden"),
            KWinBridgeEvent::WindowGone {
                internal_id,
                tx_gen,
            } => (internal_id, *tx_gen, "gone"),
            _ => return,
        };
        let Some(handle) = handles.handle_for(uuid) else {
            return;
        };
        self.live(|t, us, offered| {
            if offered
                && t.handle == handle.0
                && t.tx_gen == generation
                && t.uuid.as_deref() == Some(uuid.as_str())
            {
                t.receipt_us.get_or_insert(us);
                if t.receipt.is_none() {
                    t.batch = batch;
                }
                t.receipt = Some(
                    if t.collision || t.receipt.is_some_and(|previous| previous != kind) {
                        "ambiguous"
                    } else {
                        kind
                    },
                );
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use aero_platform::{HideMethod, Rect};

    #[test]
    fn bounded_owned_nonblocking_snapshot_and_unconnected_serial() {
        let trace = KwinWalTrace::default();
        let hides: Vec<_> = (1..=10)
            .map(|i| WindowHideOp {
                handle: PlatformWindowHandle(i),
                tx_gen: i,
                topology_epoch: 1,
                method: HideMethod::WaylandMinimize,
                corner_attempt: None,
                park_position: None,
                resize_park: None,
                restore_rect: Rect::new(0, 0, 100, 100),
            })
            .collect();
        for plan in 1..=6 {
            let _ = trace.begin(plan, 0, Instant::now(), &hides);
        }
        let entry = trace.begin(7, 0, Instant::now(), &hides);
        assert_eq!(trace.recent.lock().unwrap().front().unwrap().plan_id, 2);
        let snapshot = entry.try_snapshot().unwrap();
        {
            let mut data = entry.data.lock().unwrap();
            assert!(entry.try_snapshot().is_none());
            data.dispatch_epoch = Some(0);
            data.seq = Some(1);
        }
        let mut state = KWinBridgeState::default();
        state.push_command(KWinCommand::RequestFullRefresh { epoch: 1 });
        trace.poll(&state, 0);
        assert!(entry.data.lock().unwrap().offered_us.is_none());
        let data = serde_json::to_value(snapshot).unwrap();
        assert!(data["dispatch_epoch"].is_null());
        assert_eq!(data["total"], 10);
        assert_eq!(data["targets"].as_array().unwrap().len(), 8);
        assert_eq!(
            data["targets"][7],
            serde_json::json!({
                "handle":8, "tx_gen":8, "inserted":false, "superseded_us":null,
                "retired_us":null, "receipt_us":null, "batch":null, "receipt":null
            })
        );
    }
}
