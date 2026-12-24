//! Private, one-run `KWin` registered-service evidence (TDD §12.2).

use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;

use futures_lite::StreamExt;
use zbus::{MatchRule, MessageStream};

use super::{
    Arc, AtomicBool, AtomicU64, Connection, KWinBridgeState, Ordering, PlatformWindowHandle,
    SimInstant,
};

const CAPACITY: usize = 256;
const FIXTURE: usize = 50;
const SERVICE_PACKETS: usize = 200;

pub(super) const POLL: u64 = 1;
pub(super) const REPLAY: u64 = 2;
pub(super) const BATCH: u64 = 4;
pub(super) const TRANSLATION: u64 = 8;
pub(super) const AUTHORITY: u64 = 16;
const STREAM: u64 = 32;
const INGRESS: u64 = 64;
const SLOT: u64 = 128;
const INCOMPLETE: u64 = 256;
// The seal and in-flight count share one modification order with all faults.
// A guard still live at freeze remains counted forever, even if it later exits.
const ACTIVE: u64 = 1 << 32;
const SEALED: u64 = 1 << 63;

#[derive(Debug, Default)]
struct Dispatch {
    identity: OnceLock<(u64, u64)>,
    counts: OnceLock<(usize, usize, usize)>,
    invalid: AtomicBool,
}

#[derive(Debug)]
struct Authority {
    epoch: u64,
    bridge: String,
    handles: [PlatformWindowHandle; FIXTURE],
}

#[doc(hidden)]
#[derive(Debug)]
pub struct KdeServiceWitness {
    state: AtomicU64,
    snapshots: AtomicU64,
    authority: OnceLock<Authority>,
    parked: AtomicBool,
    ingress: [OnceLock<(u32, SimInstant, u64)>; CAPACITY],
    produced: AtomicUsize,
    consumed: AtomicUsize,
    dispatches: [Dispatch; CAPACITY],
    reserved: AtomicUsize,
}

pub(crate) struct Observation<'a>(&'a KdeServiceWitness);

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        self.0.update(|state| state - ACTIVE);
    }
}

impl Default for KdeServiceWitness {
    fn default() -> Self {
        Self::new()
    }
}

impl KdeServiceWitness {
    pub fn new() -> Self {
        Self {
            state: AtomicU64::default(),
            snapshots: AtomicU64::default(),
            authority: OnceLock::new(),
            parked: AtomicBool::default(),
            ingress: [const { OnceLock::new() }; CAPACITY],
            produced: AtomicUsize::default(),
            consumed: AtomicUsize::default(),
            dispatches: std::array::from_fn(|_| Dispatch::default()),
            reserved: AtomicUsize::default(),
        }
    }

    fn update(&self, f: impl Fn(u64) -> u64) -> bool {
        let mut state = self.state.load(Ordering::Acquire);
        while state & SEALED == 0 {
            match self.state.compare_exchange_weak(
                state,
                f(state),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => state = actual,
            }
        }
        false
    }

    pub(crate) fn begin(&self) -> Option<Observation<'_>> {
        self.update(|s| s + ACTIVE).then(|| Observation(self))
    }

    pub(crate) fn fault(&self, bit: u64) {
        self.update(|s| s | bit);
    }

    // Called under the bridge lock. A signalled waiter may no longer have
    // a sender in bridge state but still be awaiting its generation check.
    pub(super) fn admit_poll(&self, parked: bool) {
        if self.parked.swap(parked, Ordering::Relaxed) {
            self.fault(POLL);
        }
    }

    pub(super) fn wake_poll(&self) {
        self.parked.store(false, Ordering::Relaxed);
    }

    pub(super) fn snapshot(
        &self,
        g: &KWinBridgeState,
        windows: &[aero_platform::WindowCreationInfo],
    ) {
        if self.snapshots.fetch_add(1, Ordering::AcqRel) != 0 || windows.len() != FIXTURE {
            self.fault(AUTHORITY);
            return;
        }
        let mut handles = std::array::from_fn(|i| windows[i].handle);
        handles.sort_unstable();
        let Some(bridge) = g.active_bridge_id.clone() else {
            self.fault(AUTHORITY);
            return;
        };
        if handles.windows(2).any(|pair| pair[0] == pair[1])
            || self
                .authority
                .set(Authority {
                    epoch: g.daemon_epoch,
                    bridge,
                    handles,
                })
                .is_err()
        {
            self.fault(AUTHORITY);
        }
    }

    pub(crate) fn ingress(&self, binding: u32, at: SimInstant) {
        let generation = self.snapshots.load(Ordering::Acquire);
        let i = self.produced.fetch_add(1, Ordering::AcqRel);
        if generation != 1
            || self.authority.get().is_none()
            || self
                .ingress
                .get(i)
                .is_none_or(|cell| cell.set((binding, at, generation)).is_err())
        {
            self.fault(INGRESS);
        }
    }

    pub fn consume_ingress(&self, binding_id: u32, at: SimInstant) -> Option<u64> {
        let _guard = self.begin()?;
        let i = self.consumed.fetch_add(1, Ordering::AcqRel);
        if let Some(&(binding, time, generation)) = self.ingress.get(i).and_then(OnceLock::get) {
            if (binding, time) == (binding_id, at)
                && generation == self.snapshots.load(Ordering::Acquire)
            {
                return Some(generation);
            }
        }
        self.fault(INGRESS);
        None
    }

    pub fn reserve(&self, index: usize, plan: u64, bridge_gen: u64) -> bool {
        let Some(_guard) = self.begin() else {
            return false;
        };
        // Only the Brain writes identities. Publish the immutable slot before
        // increasing the dispatch-visible prefix and before packet enqueue.
        if index >= CAPACITY
            || index != self.reserved.load(Ordering::Acquire)
            || index >= self.consumed.load(Ordering::Acquire)
            || bridge_gen != 1
            || self.snapshots.load(Ordering::Acquire) != bridge_gen
            || self.dispatches[..index]
                .iter()
                .any(|slot| slot.identity.get().is_some_and(|&(id, _)| id == plan))
            || self.dispatches[index]
                .identity
                .set((plan, bridge_gen))
                .is_err()
        {
            self.fault(SLOT);
            return false;
        }
        self.reserved.store(index + 1, Ordering::Release);
        true
    }

    pub(super) fn translated<'a>(
        &self,
        g: &KWinBridgeState,
        plan: u64,
        ids: impl Iterator<Item = &'a str>,
        counts: (usize, usize, usize),
        missing: bool,
    ) {
        if missing {
            self.fault(TRANSLATION);
        }
        let slots = &self.dispatches[..self.reserved.load(Ordering::Acquire)];
        let Some((index, slot)) = slots
            .iter()
            .enumerate()
            .rev()
            .find(|(_, slot)| slot.identity.get().is_some_and(|&(id, _)| id == plan))
        else {
            return; // IPC and adoption have no dispatch slot.
        };
        let Some(authority) = self.authority.get() else {
            self.fault(AUTHORITY);
            return;
        };
        if g.active_bridge_id.as_ref() != Some(&authority.bridge)
            || g.daemon_epoch != authority.epoch
            || slot.identity.get() != Some(&(plan, self.snapshots.load(Ordering::Acquire)))
        {
            self.fault(AUTHORITY);
            return;
        }
        let expected = if index % 2 == 0 {
            (0, 0, FIXTURE)
        } else {
            (FIXTURE, FIXTURE, 0)
        };
        // The live UUID↔handle bijection and non-recycled snapshot handles
        // let us check the exact original fixture without retaining UUIDs.
        let mut seen = 0_u64;
        for id in ids {
            if let Some(i) = g
                .handles
                .handle_for(id)
                .and_then(|h| authority.handles.binary_search(&h).ok())
            {
                seen |= 1 << i;
            }
        }
        if missing || counts != expected || seen != (1 << FIXTURE) - 1 {
            slot.invalid.store(true, Ordering::Release);
            self.fault(TRANSLATION);
        } else if slot.counts.set(counts).is_err() {
            slot.invalid.store(true, Ordering::Release);
            self.fault(SLOT);
        }
    }

    pub fn batch(&self, index: usize) -> Option<(usize, usize, usize)> {
        let slot = self.dispatches.get(index)?;
        if slot.invalid.load(Ordering::Acquire) {
            return None;
        }
        slot.counts.get().copied()
    }

    pub fn freeze(&self) {
        self.state.fetch_or(SEALED, Ordering::AcqRel);
    }

    pub fn summary(&self) -> (u64, u64) {
        let state = self.state.load(Ordering::Acquire);
        let mut faults = state & (ACTIVE - 1);
        let snapshots = self.snapshots.load(Ordering::Acquire);
        if state & !(ACTIVE - 1) != SEALED
            || snapshots != 1
            || self.produced.load(Ordering::Acquire) != SERVICE_PACKETS
            || self.consumed.load(Ordering::Acquire) != SERVICE_PACKETS
            || self.reserved.load(Ordering::Acquire) != SERVICE_PACKETS
            || self.dispatches[..SERVICE_PACKETS]
                .iter()
                .any(|slot| slot.counts.get().is_none())
        {
            faults |= INCOMPLETE;
        }
        (snapshots, faults)
    }
}

pub(crate) struct StreamGuard(pub(crate) Arc<KdeServiceWitness>);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.fault(STREAM);
    }
}

// Install before exporting the bridge. Observe both names even when they
// currently belong to the same connection; reacquisition cannot erase loss.
pub(super) async fn watch_owner(
    conn: &Connection,
    name: &str,
    guard: StreamGuard,
) -> zbus::Result<impl Future<Output = ()> + Send + use<>> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, name.to_owned())
        .build()?;
    let mut stream =
        MessageStream::for_match_rule(rule, conn, std::num::NonZeroUsize::new(CAPACITY)).await?;
    Ok(async move {
        // Any matching change, read error, EOF or cancellation is terminal.
        let _ = stream.next().await;
        drop(guard);
    })
}
