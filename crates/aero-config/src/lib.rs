#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Configuration schema, 5-profile `[os.*]` layering, and diagnostics (TDD.md §4).

use aero_cli_args::LogicalWorkspaceName;
use aero_platform::{BackendCapabilities, CompiledKeymap};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Supported upstream `config-version` values (TDD.md §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ConfigVersion {
    #[default]
    V1,
    V2,
}

/// All 5 synthesized validation profiles validated on every OS (TDD.md §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetProfile {
    MacOs,
    LinuxX11,
    LinuxGnome,
    LinuxKde,
    Windows,
}

impl TargetProfile {
    pub const ALL: [Self; 5] = [
        Self::MacOs,
        Self::LinuxX11,
        Self::LinuxGnome,
        Self::LinuxKde,
        Self::Windows,
    ];

    /// Canonical capability matrix for static profile validation (TDD.md §3, §6.1, §8.3, §9).
    pub const fn default_capabilities(self) -> BackendCapabilities {
        match self {
            Self::MacOs => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::VOLUME_CONTROL),
            Self::LinuxX11 => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL),
            Self::LinuxGnome => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::MODAL_SWALLOWS_UNBOUND)
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::ASYNC_CONFIGURE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL),
            Self::LinuxKde => BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
                .union(BackendCapabilities::ASYNC_CONFIGURE)
                .union(BackendCapabilities::NATIVE_FULLSCREEN)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL),
            Self::Windows => BackendCapabilities::MODAL_SINGLE_KEYS
                .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
                .union(BackendCapabilities::POINTER_WARP)
                .union(BackendCapabilities::POINTER_QUERY)
                .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
                .union(BackendCapabilities::ASYNC_CONFIGURE)
                .union(BackendCapabilities::NATIVE_MINIMIZE)
                .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
                .union(BackendCapabilities::VOLUME_CONTROL),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("[{severity:?}] {backtrace}: {message}")]
pub struct ConfigDiagnostic {
    pub severity: DiagnosticSeverity,
    pub backtrace: String,
    pub message: String,
    pub prevent_reload: bool,
}

/// Core synthesized configuration placeholder (expanded with full 26-key TOML parser in Slice 3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesizedConfig {
    pub version: ConfigVersion,
    pub persistent_workspaces: Vec<LogicalWorkspaceName>,
    pub keymaps: Vec<CompiledKeymap>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_profile_capabilities_match_canonical_55_cell_tdd_matrix() {
        use BackendCapabilities as Cap;

        assert_eq!(TargetProfile::ALL.len(), 5);

        let all_bits = [
            Cap::MODAL_SINGLE_KEYS,
            Cap::MODAL_SWALLOWS_UNBOUND,
            Cap::DYNAMIC_HOTKEY_RELOAD,
            Cap::POINTER_WARP,
            Cap::POINTER_QUERY,
            Cap::FOCUS_FOLLOWS_MOUSE,
            Cap::ASYNC_CONFIGURE,
            Cap::NATIVE_FULLSCREEN,
            Cap::NATIVE_MINIMIZE,
            Cap::WORKSPACE_CLEAN_UNMAP,
            Cap::VOLUME_CONTROL,
        ];
        assert_eq!(all_bits.len(), 11);

        // Matches TDD.md §6.1 Canonical 5-Profile BackendCapabilities Matrix row-by-row.
        let expected: [(TargetProfile, [bool; 11]); 5] = [
            (
                TargetProfile::MacOs,
                [
                    true, false, true, true, true, true, false, true, true, false, true,
                ],
            ),
            (
                TargetProfile::LinuxX11,
                [
                    true, false, true, true, true, true, false, true, true, true, true,
                ],
            ),
            (
                TargetProfile::LinuxGnome,
                [
                    true, true, true, true, true, false, true, true, true, true, true,
                ],
            ),
            (
                TargetProfile::LinuxKde,
                [
                    false, false, true, false, false, false, true, true, true, true, true,
                ],
            ),
            (
                TargetProfile::Windows,
                [
                    true, false, true, true, true, true, true, false, true, true, true,
                ],
            ),
        ];

        for (profile, flags) in expected {
            let actual = profile.default_capabilities();
            for (bit, should_be_set) in all_bits.into_iter().zip(flags) {
                assert_eq!(
                    actual.contains(bit),
                    should_be_set,
                    "capability mismatch for {profile:?} bit {bit:?}"
                );
            }
        }
    }
}
