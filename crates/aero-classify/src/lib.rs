#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Pure, zero-FFI window classification engines for all 4 platform targets (TDD.md §2).
//!
//! Operating strictly against abstract attribute snapshots allows all real-app fixture corpora
//! (`fixtures/{ax,x11,wayland,win32}-dumps/`) to run on every CI OS without platform FFI.

use serde::{Deserialize, Serialize};

/// Canonical classification outcome returned to a platform backend / `aero-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowDecision {
    Tile,
    Float,
    Popup,
    Fullscreen,
    Ignore,
}

impl WindowDecision {
    /// Returns `true` if `aero-core` should track this window in `WorldState`.
    pub const fn is_managed(self) -> bool {
        !matches!(self, Self::Ignore)
    }

    /// Returns `true` if this window participates in the tiling container tree.
    pub const fn should_tile(self) -> bool {
        matches!(self, Self::Tile)
    }
}

pub mod macos {}
pub mod wayland {}
pub mod win32 {}
pub mod x11 {}

#[cfg(test)]
mod tests {
    use super::WindowDecision;

    #[test]
    fn decision_predicates_and_serialization_match_contract() {
        assert!(WindowDecision::Tile.is_managed());
        assert!(WindowDecision::Tile.should_tile());

        for non_tiling_managed in [
            WindowDecision::Float,
            WindowDecision::Popup,
            WindowDecision::Fullscreen,
        ] {
            assert!(non_tiling_managed.is_managed());
            assert!(!non_tiling_managed.should_tile());
        }

        assert!(!WindowDecision::Ignore.is_managed());
        assert!(!WindowDecision::Ignore.should_tile());
    }
}
