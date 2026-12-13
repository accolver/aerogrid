//! 2-second TTL `CGWindowLayer` cache (`TDD.md §7.3.1`, `H2`).
//!
//! Enforces the macOS No-Screen-Recording invariant at the type level: snapshot entries carry
//! strictly `(cg_window_id: u32, layer: i32)` — never window titles or owner names.

use std::collections::{BTreeMap, BTreeSet};

use aero_platform::SimInstant;

/// Upstream `CGWindowListCopyWindowInfo` cache TTL (`2 s`, `TDD.md §7.3.1`).
pub const LAYER_CACHE_TTL_US: u64 = 2_000_000;
/// Bounded negative-miss cache cap preventing unbounded memory growth (`H5`).
pub const MAX_NEGATIVE_MISSES: usize = 256;

/// Result of a non-blocking cache probe (`lookup_if_fresh`) so callers can fetch
/// `CGWindowListCopyWindowInfo` strictly outside any mutex (`H3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCacheProbe {
    Hit(Option<i32>),
    NeedsRefresh { clear_negatives: bool },
}

/// Cached `(cg_window_id -> kCGWindowLayer)` table with negative-miss tracking and immediate
/// `WindowDestroyed` eviction (`H2`).
#[derive(Debug, Default)]
pub struct WindowLayerCache {
    layers: BTreeMap<u32, i32>,
    negative_misses: BTreeSet<u32>,
    last_refreshed_at: Option<SimInstant>,
}

impl WindowLayerCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Non-blocking cache probe returning either a cached layer decision or instructions to fetch
    /// a fresh snapshot outside any mutex (`H3`).
    #[must_use]
    pub fn lookup_if_fresh(
        &self,
        cg_window_id: u32,
        now: SimInstant,
        bypass_cache: bool,
    ) -> LayerCacheProbe {
        if cg_window_id == 0 {
            return LayerCacheProbe::Hit(None);
        }
        let ttl_expired = self
            .last_refreshed_at
            .is_none_or(|ts| now.saturating_duration_since_us(ts) >= LAYER_CACHE_TTL_US);
        let unknown_in_gen = !self.layers.contains_key(&cg_window_id)
            && !self.negative_misses.contains(&cg_window_id);
        if bypass_cache || ttl_expired || unknown_in_gen {
            LayerCacheProbe::NeedsRefresh {
                clear_negatives: bypass_cache || ttl_expired,
            }
        } else {
            LayerCacheProbe::Hit(self.layers.get(&cg_window_id).copied())
        }
    }

    /// Commits a freshly fetched `(cg_window_id, kCGWindowLayer)` snapshot and returns `cg_window_id`'s layer.
    pub fn apply_snapshot(
        &mut self,
        cg_window_id: u32,
        now: SimInstant,
        clear_negatives: bool,
        snapshot: Vec<(u32, i32)>,
    ) -> Option<i32> {
        self.layers.clear();
        // Clear `negative_misses` ONLY on TTL expiry or explicit bypass so two alternating
        // phantom windows cannot evict each other and trigger a tight-loop CGWindowList storm (`H5`).
        if clear_negatives {
            self.negative_misses.clear();
        }
        for (wid, layer) in snapshot {
            if wid != 0 {
                self.layers.insert(wid, layer);
                self.negative_misses.remove(&wid);
            }
        }
        self.last_refreshed_at = Some(now);
        if cg_window_id != 0 && !self.layers.contains_key(&cg_window_id) {
            if self.negative_misses.len() >= MAX_NEGATIVE_MISSES {
                let _ = self.negative_misses.pop_first();
            }
            self.negative_misses.insert(cg_window_id);
        }
        self.layers.get(&cg_window_id).copied()
    }

    /// Looks up `cg_window_id`'s layer, refreshing from `fetch_snapshot` whenever:
    /// - `bypass_cache` is `true` (Stage 5 re-validation bypass), OR
    /// - the cache has never been populated or `LAYER_CACHE_TTL_US` (2 s) elapsed, OR
    /// - `cg_window_id` is absent from both `layers` and the current generation's `negative_misses`
    ///   (prevents newly created Chrome/Firefox/Slack/Finder/iTerm2 windows from being falsely
    ///   classified as popups within the 2 s TTL window, `H2`).
    pub fn lookup_or_refresh(
        &mut self,
        cg_window_id: u32,
        now: SimInstant,
        bypass_cache: bool,
        fetch_snapshot: impl FnOnce() -> Vec<(u32, i32)>,
    ) -> Option<i32> {
        match self.lookup_if_fresh(cg_window_id, now, bypass_cache) {
            LayerCacheProbe::Hit(layer) => layer,
            LayerCacheProbe::NeedsRefresh { clear_negatives } => {
                let snapshot = fetch_snapshot();
                self.apply_snapshot(cg_window_id, now, clear_negatives, snapshot)
            }
        }
    }

    /// Evicts `cg_window_id` immediately from both positive and negative caches on `WindowDestroyed`.
    pub fn on_window_destroyed(&mut self, cg_window_id: u32) {
        self.layers.remove(&cg_window_id);
        self.negative_misses.remove(&cg_window_id);
    }

    /// Clears all cached entries (e.g., on full refresh or unlock).
    pub fn invalidate_all(&mut self) {
        self.layers.clear();
        self.negative_misses.clear();
        self.last_refreshed_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_cache_refreshes_on_new_wid_avoids_phantom_tight_loop_and_evicts_on_destroy() {
        let mut cache = WindowLayerCache::new();
        let mut fetches = 0usize;

        // First lookup populates cache with window 100.
        let l1 = cache.lookup_or_refresh(100, SimInstant(1_000), false, || {
            fetches += 1;
            vec![(100, 0)]
        });
        assert_eq!(l1, Some(0));
        assert_eq!(fetches, 1);

        // Repeat lookup within 2s TTL hits cache with zero extra fetch.
        let l2 = cache.lookup_or_refresh(100, SimInstant(500_000), false, || {
            fetches += 1;
            vec![(100, 0)]
        });
        assert_eq!(l2, Some(0));
        assert_eq!(fetches, 1);

        // Brand-new Chrome window 200 created within 2s TTL triggers a fresh snapshot (`H2`)!
        let l3 = cache.lookup_or_refresh(200, SimInstant(600_000), false, || {
            fetches += 1;
            vec![(100, 0), (200, 0)]
        });
        assert_eq!(l3, Some(0));
        assert_eq!(fetches, 2);

        // Truly absent phantom window 999 refreshes once, then hits negative_misses without looping.
        let l4 = cache.lookup_or_refresh(999, SimInstant(700_000), false, || {
            fetches += 1;
            vec![(100, 0), (200, 0)]
        });
        assert_eq!(l4, None);
        assert_eq!(fetches, 3);
        let l5 = cache.lookup_or_refresh(999, SimInstant(800_000), false, || {
            fetches += 1;
            vec![(100, 0), (200, 0)]
        });
        assert_eq!(l5, None);
        assert_eq!(fetches, 3);

        // Stage-5 `bypass_cache = true` forces immediate refresh even inside TTL.
        let l6 = cache.lookup_or_refresh(200, SimInstant(900_000), true, || {
            fetches += 1;
            vec![(100, 0), (200, 3)]
        });
        assert_eq!(l6, Some(3));
        assert_eq!(fetches, 4);

        // `WindowDestroyed` evicts 200 immediately; subsequent lookup refetches.
        cache.on_window_destroyed(200);
        let l7 = cache.lookup_or_refresh(200, SimInstant(950_000), false, || {
            fetches += 1;
            vec![(100, 0)]
        });
        assert_eq!(l7, None);
        assert_eq!(fetches, 5);

        // After 2s TTL expires, cache refreshes cleanly.
        let l8 = cache.lookup_or_refresh(100, SimInstant(3_000_000), false, || {
            fetches += 1;
            vec![(100, 0)]
        });
        assert_eq!(l8, Some(0));
        assert_eq!(fetches, 6);
    }

    #[test]
    fn layer_cache_two_alternating_phantoms_do_not_trigger_tight_loop() {
        let mut cache = WindowLayerCache::new();
        let mut fetches = 0usize;
        let snap = || vec![(100, 0)];

        assert_eq!(
            cache.lookup_or_refresh(9001, SimInstant(1_000), false, || {
                fetches += 1;
                snap()
            }),
            None
        );
        assert_eq!(
            cache.lookup_or_refresh(9002, SimInstant(2_000), false, || {
                fetches += 1;
                snap()
            }),
            None
        );
        assert_eq!(fetches, 2);

        // Alternating lookups inside the 2s TTL MUST hit `negative_misses` with zero extra fetches (`H5`).
        for i in 0..10u64 {
            let wid = if i % 2 == 0 { 9001 } else { 9002 };
            assert_eq!(
                cache.lookup_or_refresh(wid, SimInstant(3_000 + i * 1_000), false, || {
                    fetches += 1;
                    snap()
                }),
                None
            );
        }
        assert_eq!(fetches, 2);
    }
}
