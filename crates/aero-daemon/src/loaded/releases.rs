//! Receipt publications are FIFO under the coordinator stage lock. Only a
//! complete set advances the prefix; a broken chain cannot be repaired.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use aero_platform::{PlatformWindowHandle, WindowCreationInfo};

use super::Store;

const WINDOWS: usize = 50;
const PAIRS: usize = 202;
const FULL: u64 = (1 << WINDOWS) - 1;
const ACTIVE: u64 = 1 << 62;
const SEALED: u64 = 1 << 63;

#[derive(Default)]
pub(super) struct Releases {
    handles: OnceLock<[PlatformWindowHandle; WINDOWS]>,
    // Low 50 bits: successful distinct handles of the current hide.
    // Above them: number of fully published restores, then ACTIVE and SEALED.
    state: AtomicU64,
}

impl Releases {
    pub(super) fn snapshot(&self, windows: &[WindowCreationInfo]) {
        if windows.len() == WINDOWS {
            let mut handles = std::array::from_fn(|i| windows[i].handle);
            handles.sort_unstable();
            if handles.windows(2).all(|pair| pair[0] != pair[1]) {
                let _ = self.handles.set(handles);
            }
        }
    }

    pub(super) fn freeze(&self) -> bool {
        self.state.fetch_or(SEALED, Ordering::AcqRel) == (PAIRS as u64) << WINDOWS
    }

    pub(super) fn count(&self, index: usize) -> u32 {
        let state = self.state.load(Ordering::Acquire);
        let completed = usize::try_from((state & !(ACTIVE | SEALED)) >> WINDOWS).unwrap_or(0);
        match index.cmp(&completed) {
            std::cmp::Ordering::Less => FULL.count_ones(),
            std::cmp::Ordering::Equal => (state & FULL).count_ones(),
            std::cmp::Ordering::Greater => 0,
        }
    }
}

pub(crate) struct Release<'a> {
    store: &'a Store,
    releases: &'a Releases,
    before: u64,
    handle: PlatformWindowHandle,
    seq: u64,
}

impl Store {
    pub(crate) fn begin_release(
        &self,
        handle: PlatformWindowHandle,
        seq: u64,
        kwin: bool,
    ) -> Option<Release<'_>> {
        let releases = self.releases.as_ref()?;
        let before = releases.state.load(Ordering::Acquire);
        if !kwin
            || before & (ACTIVE | SEALED) != 0
            || releases
                .state
                .compare_exchange(before, before | ACTIVE, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            self.mark_invalid();
            return None;
        }
        // Rejected verification, cancellation or panic leaves ACTIVE latched.
        Some(Release {
            store: self,
            releases,
            before,
            handle,
            seq,
        })
    }
}

impl Release<'_> {
    fn next(&self, park_seq: u64) -> Option<u64> {
        let completed = self.before >> WINDOWS;
        let index = usize::try_from(completed).ok()?;
        let attempt = self.store.attempts.get(index)?.get()?;
        let mask = self.before & FULL;
        if index >= PAIRS
            || attempt.seq != park_seq
            || park_seq != 2 + completed * (1 + WINDOWS as u64)
            || self.seq != park_seq + 1 + u64::from(mask.count_ones())
            || attempt.completion().0 != "ok"
            || attempt.verdict.get() != Some(&"ack")
            || attempt.admission.get() != Some(&"dispatched")
        {
            return None;
        }
        let bit = 1_u64
            << self
                .releases
                .handles
                .get()?
                .binary_search(&self.handle)
                .ok()?;
        if mask & bit != 0 {
            return None;
        }
        Some(if mask | bit == FULL {
            (completed + 1) << WINDOWS
        } else {
            self.before | bit
        })
    }

    pub(crate) fn finish(self, park_seq: u64, published: bool) {
        // Never publish across the actor's freeze, even if the disk write
        // completed before teardown and the blocking worker returned later.
        if !published
            || !self.next(park_seq).is_some_and(|next| {
                self.releases
                    .state
                    .compare_exchange(
                        self.before | ACTIVE,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            })
        {
            self.store.mark_invalid();
        }
    }
}
