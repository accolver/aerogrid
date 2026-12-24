//! Pure Windows shell build-gating, hide-strategy selection, and COM client state (`TDD.md §9.4`).
//!
//! Zero `unsafe` and zero Win32 imports so this module compiles and unit-tests on every OS.

/// Parsed Windows version triple from `RtlGetVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsBuildVersion {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
}

/// Result of checking whether a Windows build is on the verified `IApplicationView::SetCloak` allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloakBuildStatus {
    /// Build/interface pair is explicitly verified for undocumented cloak vtable dispatch.
    VerifiedSupported,
    /// Build is not on the explicitly verified allowlist.
    UnsupportedBuild,
    /// Build is supported in principle, but the startup dummy-HWND self-probe failed.
    ProbeFailed,
}

/// Explicitly verified Windows 10/11 build numbers for `IApplicationView::SetCloak`.
const VERIFIED_CLOAK_BUILDS: &[u32] = &[
    19045, // Windows 10 22H2
    22000, // Windows 11 21H2
    22621, // Windows 11 22H2
    22631, // Windows 11 23H2
    26100, // Windows 11 24H2
];

/// Checks `version` against the conservative `IApplicationView::SetCloak` allowlist.
///
/// Per `TDD.md §9.4`, undocumented vtable dispatch is forbidden on any build not explicitly
/// verified in this allowlist; a startup probe alone is insufficient.
#[must_use]
pub fn check_cloak_build_support(version: WindowsBuildVersion) -> CloakBuildStatus {
    if version.major == 10 && version.minor == 0 && VERIFIED_CLOAK_BUILDS.contains(&version.build) {
        CloakBuildStatus::VerifiedSupported
    } else {
        CloakBuildStatus::UnsupportedBuild
    }
}

/// Hide strategy selected for a workspace hide request.
///
/// Never silently aliases a `minimize` fallback as `Win32Cloak`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HideStrategy {
    Win32Cloak,
    SkipUnverified,
}

/// Selects whether a window hide may use `Win32Cloak` or must be skipped.
///
/// Requires an explicitly verified build, a passing startup self-probe, an active watchdog,
/// journal support, and verified window identity.
#[must_use]
#[allow(clippy::fn_params_excessive_bools)]
pub const fn select_hide_strategy(
    status: CloakBuildStatus,
    probe_ok: bool,
    watchdog_ready: bool,
    has_journal: bool,
    identity_verified: bool,
) -> HideStrategy {
    if matches!(status, CloakBuildStatus::VerifiedSupported)
        && probe_ok
        && watchdog_ready
        && has_journal
        && identity_verified
    {
        HideStrategy::Win32Cloak
    } else {
        HideStrategy::SkipUnverified
    }
}

/// Lifecycle state for the STA COM shell clients (`IApplicationViewCollection`, `ITaskbarList2`,
/// `IVirtualDesktopManager`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComShellClientsState {
    pub view_collection_ready: bool,
    pub taskbar_list2_ready: bool,
    pub virtual_desktop_manager_ready: bool,
    pub ignore_cloak_count: u64,
    pub ignore_hide_count: u64,
    pub generation: u64,
}

impl ComShellClientsState {
    /// Creates an uninitialized shell-client state at generation `0`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            view_collection_ready: false,
            taskbar_list2_ready: false,
            virtual_desktop_manager_ready: false,
            ignore_cloak_count: 0,
            ignore_hide_count: 0,
            generation: 0,
        }
    }

    /// Marks all COM shell interfaces invalid after `TaskbarCreated` / Explorer restart.
    pub const fn invalidate_on_explorer_restart(&mut self) {
        self.view_collection_ready = false;
        self.taskbar_list2_ready = false;
        self.virtual_desktop_manager_ready = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Records the result of an atomic COM shell-client rebuild.
    pub const fn mark_rebuilt(
        &mut self,
        view_collection_ready: bool,
        taskbar_list2_ready: bool,
        virtual_desktop_manager_ready: bool,
    ) {
        self.view_collection_ready = view_collection_ready;
        self.taskbar_list2_ready = taskbar_list2_ready;
        self.virtual_desktop_manager_ready = virtual_desktop_manager_ready;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Increments the counter tracking ignored cloak operations.
    pub const fn record_ignore_cloak(&mut self) {
        self.ignore_cloak_count = self.ignore_cloak_count.saturating_add(1);
    }

    /// Increments the counter tracking ignored hide operations.
    pub const fn record_ignore_hide(&mut self) {
        self.ignore_hide_count = self.ignore_hide_count.saturating_add(1);
    }

    /// Returns `true` only when all three shell COM interfaces are ready.
    #[must_use]
    pub const fn is_fully_ready(&self) -> bool {
        self.view_collection_ready && self.taskbar_list2_ready && self.virtual_desktop_manager_ready
    }

    /// Fail-open policy for `IVirtualDesktopManager::IsWindowOnCurrentVirtualDesktop`:
    /// only a definitive `Ok(FALSE)` excludes a window during discovery.
    #[must_use]
    pub const fn should_fail_open_vdm_query(&self, is_ok_false: bool) -> bool {
        !is_ok_false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloak_build_allowlist_is_conservative() {
        for build in [19045, 22000, 22621, 22631, 26100] {
            assert_eq!(
                check_cloak_build_support(WindowsBuildVersion {
                    major: 10,
                    minor: 0,
                    build,
                }),
                CloakBuildStatus::VerifiedSupported
            );
        }

        // Unverified future or legacy builds must be rejected.
        for version in [
            WindowsBuildVersion {
                major: 6,
                minor: 3,
                build: 9600,
            },
            WindowsBuildVersion {
                major: 10,
                minor: 0,
                build: 17763,
            },
            WindowsBuildVersion {
                major: 10,
                minor: 0,
                build: 27700,
            },
            WindowsBuildVersion {
                major: 11,
                minor: 0,
                build: 26100,
            },
        ] {
            assert_eq!(
                check_cloak_build_support(version),
                CloakBuildStatus::UnsupportedBuild
            );
        }
    }

    #[test]
    fn select_hide_strategy_requires_every_safety_gate() {
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::VerifiedSupported, true, true, true, true),
            HideStrategy::Win32Cloak
        );
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::UnsupportedBuild, true, true, true, true),
            HideStrategy::SkipUnverified
        );
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::ProbeFailed, true, true, true, true),
            HideStrategy::SkipUnverified
        );
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::VerifiedSupported, false, true, true, true),
            HideStrategy::SkipUnverified
        );
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::VerifiedSupported, true, false, true, true),
            HideStrategy::SkipUnverified
        );
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::VerifiedSupported, true, true, false, true),
            HideStrategy::SkipUnverified
        );
        assert_eq!(
            select_hide_strategy(CloakBuildStatus::VerifiedSupported, true, true, true, false),
            HideStrategy::SkipUnverified
        );
    }

    #[test]
    fn com_shell_clients_state_tracks_rebuilds_counters_and_vdm_fail_open() {
        let mut state = ComShellClientsState::new();
        assert!(!state.is_fully_ready());
        assert_eq!(state.generation, 0);

        state.mark_rebuilt(true, true, true);
        assert!(state.is_fully_ready());
        assert_eq!(state.generation, 1);

        state.record_ignore_cloak();
        state.record_ignore_hide();
        assert_eq!(state.ignore_cloak_count, 1);
        assert_eq!(state.ignore_hide_count, 1);

        state.invalidate_on_explorer_restart();
        assert!(!state.is_fully_ready());
        assert_eq!(state.generation, 2);

        assert!(state.should_fail_open_vdm_query(false));
        assert!(!state.should_fail_open_vdm_query(true));
    }
}
