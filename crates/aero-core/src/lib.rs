#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Pure deterministic window-management core engine (TDD.md §3).
//!
//! Enforces zero `unsafe`, zero OS FFI, zero syscalls, and zero wall-clock reads
//! (mechanically enforced by `crates/aero-core/clippy.toml` and `cargo xtask verify-deps`).

use aero_cli_args::LogicalWorkspaceName;
use aero_config::{SynthesizedConfig, TargetProfile};
use aero_platform::{BackendCapabilities, SimInstant};

/// Pure core bootstrap state (expanded with full `SlotMap` `WorldState`, invariants `I1`-`I10`,
/// 3-subpass normalization, proportional layout, and Dual Echo FSMs in Slice 2).
#[derive(Debug, Clone)]
pub struct CoreContext {
    pub profile: TargetProfile,
    pub capabilities: BackendCapabilities,
    pub config: SynthesizedConfig,
    pub started_at: SimInstant,
}

impl CoreContext {
    pub fn new(profile: TargetProfile, config: SynthesizedConfig, started_at: SimInstant) -> Self {
        Self {
            capabilities: profile.default_capabilities(),
            profile,
            config,
            started_at,
        }
    }

    pub fn has_persistent_workspace(&self, name: &LogicalWorkspaceName) -> bool {
        self.config.persistent_workspaces.contains(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_context_uses_injected_sim_instant_and_profile_capabilities() {
        let ws = LogicalWorkspaceName::parse("1").ok();
        assert!(ws.is_some());
        let Some(ws) = ws else {
            return;
        };
        let cfg = SynthesizedConfig {
            persistent_workspaces: vec![ws.clone()],
            ..SynthesizedConfig::default()
        };
        let ctx = CoreContext::new(TargetProfile::MacOs, cfg, SimInstant(42_000));
        assert_eq!(ctx.started_at, SimInstant(42_000));
        assert!(
            ctx.capabilities
                .contains(BackendCapabilities::MODAL_SINGLE_KEYS)
        );
        assert!(ctx.has_persistent_workspace(&ws));
    }
}
