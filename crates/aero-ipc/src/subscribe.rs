//! Drop-oldest 256-slot `RingBuf + Notify` event fan-out hub (`TDD.md §5.2`, `AGENTS.md §4`).
//!
//! Explicitly avoids `tokio::sync::mpsc` (which rejects newest messages on overflow). Instead,
//! every subscriber owns an `Arc<Mutex<VecDeque<ServerEvent>>>` bounded to 256 slots paired with
//! a `tokio::sync::Notify` so Brain publishes non-blockingly in microseconds and slow readers
//! drop oldest events cleanly (emitting `ServerEvent::Lagged` on `v2` clients).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aero_cli_args::ServerEventType;
use tokio::sync::Notify;

use crate::{MAX_SUBSCRIBERS, PROTOCOL_VERSION_V2, SUBSCRIBER_RING_CAPACITY, ServerEvent};

#[derive(Debug, Default)]
struct RingState {
    queue: VecDeque<ServerEvent>,
    dropped: u64,
    closed: bool,
}

/// Per-subscriber 256-slot drop-oldest ring buffer paired with a `tokio::sync::Notify`.
#[derive(Debug)]
pub struct SubscriberQueue {
    filter: BTreeSet<ServerEventType>,
    negotiated_version: u32,
    state: Mutex<RingState>,
    notify: Notify,
}

impl SubscriberQueue {
    fn new(events: &[ServerEventType], negotiated_version: u32) -> Self {
        Self {
            filter: events.iter().copied().collect(),
            negotiated_version,
            state: Mutex::new(RingState {
                queue: VecDeque::with_capacity(SUBSCRIBER_RING_CAPACITY),
                dropped: 0,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    /// Pushes an event if it matches this subscriber's filter, dropping the oldest queued event
    /// when full (`SUBSCRIBER_RING_CAPACITY == 256`).
    pub fn push_if_subscribed(&self, event: &ServerEvent) {
        if let Some(ev_type) = event.event_type() {
            if !self.filter.contains(&ev_type) {
                return;
            }
        } else if self.negotiated_version < PROTOCOL_VERSION_V2 {
            return;
        }
        self.push_unfiltered(event.clone());
    }

    /// Pushes an initial snapshot event directly into the subscriber queue.
    pub fn push_initial(&self, event: ServerEvent) {
        if event.is_v2_only() && self.negotiated_version < PROTOCOL_VERSION_V2 {
            return;
        }
        self.push_unfiltered(event);
    }

    fn push_unfiltered(&self, event: ServerEvent) {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.closed {
            return;
        }
        if guard.queue.len() >= SUBSCRIBER_RING_CAPACITY {
            let _ = guard.queue.pop_front();
            guard.dropped = guard.dropped.saturating_add(1);
        }
        guard.queue.push_back(event);
        drop(guard);
        self.notify.notify_one();
    }

    /// Marks the queue closed and wakes the subscriber writer task cleanly.
    pub fn close(&self) {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.closed = true;
        drop(guard);
        // `notify_one()` stores a permit even if the consumer hasn't polled `notified()` yet,
        // eliminating any lost-wakeup deadlock on shutdown alongside `enable()`.
        self.notify.notify_one();
        self.notify.notify_waiters();
    }

    /// Waits asynchronously for the next batch of events to write to the client socket.
    ///
    /// Returns an empty `Vec` once the subscriber queue has been closed and fully drained.
    pub async fn next_batch(&self) -> Vec<ServerEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register waiter BEFORE acquiring `state` lock to prevent missed wakeups on `close()`.
            notified.as_mut().enable();
            {
                let mut guard = match self.state.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if guard.dropped > 0 || !guard.queue.is_empty() {
                    let mut out = Vec::with_capacity(guard.queue.len() + 1);
                    if guard.dropped > 0 {
                        let dropped = guard.dropped;
                        guard.dropped = 0;
                        if self.negotiated_version >= PROTOCOL_VERSION_V2 {
                            out.push(ServerEvent::Lagged { dropped });
                        }
                    }
                    out.extend(guard.queue.drain(..));
                    return out;
                }
                if guard.closed {
                    return Vec::new();
                }
            }
            notified.await;
        }
    }
}

/// Active subscription handle that automatically unregisters from [`SubscriberHub`] on drop.
#[derive(Debug)]
pub struct SubscriberHandle {
    id: u64,
    queue: Arc<SubscriberQueue>,
    hub: Arc<SubscriberHub>,
}

impl SubscriberHandle {
    pub fn queue(&self) -> &Arc<SubscriberQueue> {
        &self.queue
    }
}

impl Drop for SubscriberHandle {
    fn drop(&mut self) {
        self.hub.unregister(self.id);
    }
}

/// Thread-safe, non-blocking fan-out hub holding up to `MAX_SUBSCRIBERS = 128` subscribers.
#[derive(Debug, Default)]
pub struct SubscriberHub {
    next_id: AtomicU64,
    subscribers: Mutex<BTreeMap<u64, Arc<SubscriberQueue>>>,
}

impl SubscriberHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Registers a new subscriber if below [`MAX_SUBSCRIBERS`], preloading `initial_events`.
    pub fn register(
        self: &Arc<Self>,
        events: &[ServerEventType],
        negotiated_version: u32,
        initial_events: Vec<ServerEvent>,
    ) -> Result<SubscriberHandle, &'static str> {
        let queue = Arc::new(SubscriberQueue::new(events, negotiated_version));
        for ev in initial_events {
            queue.push_initial(ev);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut map = match self.subscribers.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if map.len() >= MAX_SUBSCRIBERS {
                return Err("maximum concurrent subscribers (128) reached");
            }
            map.insert(id, Arc::clone(&queue));
        }
        Ok(SubscriberHandle {
            id,
            queue,
            hub: Arc::clone(self),
        })
    }

    /// Publishes an event non-blockingly to all matching subscribers (safe to invoke from Brain).
    pub fn publish(&self, event: &ServerEvent) {
        let targets: Vec<Arc<SubscriberQueue>> = {
            let map = match self.subscribers.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().cloned().collect()
        };
        for q in targets {
            q.push_if_subscribed(event);
        }
    }

    /// Closes all active subscribers cleanly (used on daemon shutdown).
    pub fn close_all(&self) {
        let targets: Vec<Arc<SubscriberQueue>> = {
            let mut map = match self.subscribers.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values()
                .cloned()
                .collect::<Vec<_>>()
                .tap_clear(&mut map)
        };
        for q in targets {
            q.close();
        }
    }

    pub fn active_count(&self) -> usize {
        let map = match self.subscribers.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.len()
    }

    fn unregister(&self, id: u64) {
        let removed = {
            let mut map = match self.subscribers.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.remove(&id)
        };
        if let Some(q) = removed {
            q.close();
        }
    }
}

trait TapClear {
    fn tap_clear(self, map: &mut BTreeMap<u64, Arc<SubscriberQueue>>) -> Self;
}

impl TapClear for Vec<Arc<SubscriberQueue>> {
    fn tap_clear(self, map: &mut BTreeMap<u64, Arc<SubscriberQueue>>) -> Self {
        map.clear();
        self
    }
}
