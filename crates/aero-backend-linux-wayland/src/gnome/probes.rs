//! Connection-local liveness lane for legacy `WindowGone` (#109, #119).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::protocol::GnomeTitleEntryWire;

// Reserve the upper half of JS's exact positive integers across all sessions.
pub(super) const PROBE_TOKEN_BASE: u64 = 1 << 52;
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(PROBE_TOKEN_BASE);
const MAX_IDS: usize = 4096;
const MAX_ACTIVE: usize = 256;
const TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy)]
enum Attempt {
    Initial,
    Retry,
    Final,
}

struct Probe {
    id: u64,
    attempt: Attempt,
    deadline: Option<Instant>,
    dirty: bool,
}

#[derive(Default)]
struct State {
    queue: VecDeque<(u64, Attempt)>,
    active: BTreeMap<u64, Probe>,
    // An expired retry takes no active slot. Its late reply can demonstrate
    // transport progress, but cannot by itself confirm absence.
    late: BTreeMap<u64, u64>,
}

impl State {
    fn start(&mut self) -> Option<(u64, u64)> {
        if self.active.len() >= MAX_ACTIVE || self.queue.is_empty() {
            return None;
        }
        if NEXT_TOKEN.load(Ordering::Relaxed) >= 2 * PROBE_TOKEN_BASE {
            return None;
        }
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if token >= 2 * PROBE_TOKEN_BASE {
            return None;
        }
        let (id, attempt) = self.queue.pop_front()?;
        self.active.insert(
            token,
            Probe {
                id,
                attempt,
                deadline: None,
                dirty: false,
            },
        );
        Some((token, id))
    }

    fn expire(&mut self, now: Instant) {
        // Only one writer, so token order is also deadline order.
        while let Some((&token, probe)) = self.active.first_key_value() {
            if probe.deadline.is_none_or(|deadline| deadline > now) {
                break;
            }
            let id = probe.id;
            match probe.attempt {
                _ if probe.dirty => self.queue.push_back((id, Attempt::Initial)),
                Attempt::Initial => self.queue.push_back((id, Attempt::Retry)),
                Attempt::Retry => {
                    self.late.insert(token, id);
                }
                Attempt::Final => {}
            }
            self.active.remove(&token);
        }
    }
}

#[derive(Default)]
pub(super) struct GoneProbes {
    state: Mutex<State>,
    changed: Notify,
}

impl GoneProbes {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn request(&self, id: u64) {
        let mut s = self.lock();
        if let Some(p) = s.active.values_mut().find(|p| p.id == id) {
            p.dirty = true;
            return;
        }
        if s.queue.iter().any(|&(queued, _)| queued == id) {
            return;
        }
        s.late.retain(|_, old| *old != id);
        if s.queue.len() + s.active.len() + s.late.len() >= MAX_IDS {
            eprintln!("WARN: GNOME liveness capacity reached; deferring to lifecycle refresh");
            return;
        }
        s.queue.push_back((id, Attempt::Initial));
        self.changed.notify_one();
    }

    pub(super) fn clear(&self) {
        *self.lock() = State::default();
        self.changed.notify_one();
    }

    pub(super) fn cancel(&self, id: u64) {
        let mut s = self.lock();
        s.queue.retain(|&(queued, _)| queued != id);
        s.active.retain(|_, p| p.id != id);
        s.late.retain(|_, old| *old != id);
        self.changed.notify_one();
    }

    pub(super) async fn next(&self) -> (u64, u64) {
        loop {
            let deadline = {
                let mut s = self.lock();
                s.expire(Instant::now());
                if let Some(probe) = s.start() {
                    return probe;
                }
                s.active.first_key_value().and_then(|(_, p)| p.deadline)
            };
            if let Some(at) = deadline {
                let _ = tokio::time::timeout_at(at, self.changed.notified()).await;
            } else {
                self.changed.notified().await;
            }
        }
    }

    pub(super) fn sent(&self, token: u64) {
        if let Some(p) = self.lock().active.get_mut(&token) {
            p.deadline = Some(Instant::now() + TIMEOUT);
        }
    }

    pub(super) fn confirm(&self, token: u64, entries: &[GnomeTitleEntryWire]) -> Option<u64> {
        let [entry] = entries else { return None };
        let id = entry.window_id;
        let mut s = self.lock();
        s.expire(Instant::now());
        self.changed.notify_one();
        if s.late.get(&token) == Some(&id) {
            s.late.remove(&token);
            if entry.title.is_none() {
                s.queue.push_back((id, Attempt::Final));
            }
            return None;
        }
        let p = s.active.get(&token)?;
        if p.id != id || p.deadline.is_none() {
            return None;
        }
        let p = s.active.remove(&token)?;
        if entry.title.is_none() {
            return Some(id);
        }
        if p.dirty {
            s.queue.push_back((id, Attempt::Initial));
        }
        None
    }
}
