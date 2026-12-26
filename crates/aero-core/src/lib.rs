#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Pure deterministic window-management core engine (TDD.md §3).
//!
//! Enforces zero `unsafe`, zero OS FFI, zero syscalls, and zero wall-clock reads
//! (mechanically enforced by `crates/aero-core/clippy.toml` and `cargo xtask verify-deps`).

pub mod commands;
pub mod focus;
pub mod layout;
pub mod normalize;
pub mod world;

use aero_cli_args::LogicalWorkspaceName;
use aero_config::{SynthesizedConfig, TargetProfile};
use aero_platform::{BackendCapabilities, SimInstant};

pub use commands::{
    CommandError, FocusTarget, GapsTarget, LayoutToggleTarget, MAX_RUNTIME_GAP_PX, MonitorTarget,
    MoveBoundaries, MoveBoundariesAction, MoveOptions, SplitOrientation, SwapOptions, SwapTarget,
    ToggleMode,
};
pub use focus::{
    CardinalDirection, FloatingFocusProjection, FocusBoundaries, FocusBoundariesAction,
    FocusOptions,
};
pub use layout::{
    DragResizeSnapshot, DragSide, ResizeDimension, ResizeMode, WorkspaceLayoutOutput,
    accordion_padding_for_index, allocate_proportional_spans, apply_water_filling_resize,
    split_inner_gap_for_index,
};
pub use world::{
    ContainerKey, ContainerLifeStatus, ContainerNode, ContainerParent, CoreSettings,
    DEFAULT_MIN_TILE_LOGICAL_PX, DefaultAccordionOrientation, DefaultRootOrientation, GapConfig,
    GlobalFocus, LastClosedOrigin, LayoutKind, MIN_WEIGHT, Manageability, MonitorKey, MonitorNode,
    MruPolicy, NewWindowSpec, Orientation, PendingTransition, RestorePlacement, TilingChild,
    TitleHydrationState, UnmanageableReason, WindowId, WindowKey, WindowLifeStatus, WindowNode,
    WindowPlacement, WorkspaceKey, WorkspaceNode, WorldState,
};

/// Pure core runtime bootstrap context tying together target profile, config, and start timestamp.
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
    use aero_platform::{CoordSpace, MonitorInfo, PlatformWindowHandle, Point, Rect};

    use super::*;

    fn test_monitor(
        id: &str,
        x: i32,
        w: i32,
        h: i32,
        coord_space: CoordSpace,
        scale: f64,
        inset: u32,
    ) -> MonitorInfo {
        MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary: x == 0,
            rect: Rect::new(x, 0, w, h),
            work_area: Rect::new(x, 0, w, h),
            coord_space,
            scale_factor: scale,
            appkit_screen_index: None,
            tiling_height_inset: inset,
        }
    }

    fn make_spec(handle: u64, rect: Rect) -> NewWindowSpec {
        NewWindowSpec {
            handle: PlatformWindowHandle(handle),
            pid: 1000,
            process_start_time: 1,
            app_id: "org.test.app".to_owned(),
            app_name: "TestApp".to_owned(),
            title: format!("Window {handle}"),
            initial_rect: rect,
            detected_at: SimInstant(handle * 1_000),
        }
    }

    fn must_insert(
        world: &mut WorldState,
        handle: u64,
        rect: Rect,
        placement: WindowPlacement,
        focus: bool,
    ) -> WindowKey {
        let Some(wk) = world.insert_window(make_spec(handle, rect), placement, focus) else {
            panic!("failed to insert window {handle}");
        };
        wk
    }

    fn must_ws_name(name: &str) -> LogicalWorkspaceName {
        match LogicalWorkspaceName::parse(name) {
            Ok(parsed) => parsed,
            Err(err) => panic!("invalid workspace name '{name}': {err}"),
        }
    }

    #[test]
    fn core_context_uses_injected_sim_instant_and_profile_capabilities() {
        let ws = must_ws_name("1");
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

    #[test]
    fn pre_order_root_absorption_preserves_sole_child_layout_and_orientation() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1920,
                1080,
                CoordSpace::Logical,
                2.0,
                1,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        // Build `root(H-tiles, [c(V-accordion, [W1, W2])])` purely via public commands (`join-with` + `layout`),
        // then remove W2 and re-enable flattening -> root absorbs c's Vertical Accordion!
        world.settings.flatten_containers = false;
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root },
            false,
        );
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        assert_eq!(
            world.cmd_layout(&[LayoutToggleTarget::VAccordion]),
            Ok(true)
        );
        assert!(world.remove_window(w2));

        world.settings.flatten_containers = true;
        world.normalize_workspace(ws);
        world.assert_invariants(true, false);

        assert_eq!(world.containers()[root].orientation, Orientation::Vertical);
        assert_eq!(world.containers()[root].layout, LayoutKind::Accordion);
        assert_eq!(
            world.containers()[root].children(),
            &[TilingChild::Window(w1)]
        );
    }

    #[test]
    fn proportional_tiles_odd_gaps_and_macos_height_inset_partition_exact_pixels() {
        let settings = CoreSettings {
            gaps: GapConfig {
                inner_horizontal: 5, // odd gap: 2 + 3 == 5!
                inner_vertical: 0,
                outer_left: 10,
                outer_right: 10,
                outer_top: 10,
                outer_bottom: 10,
            },
            ..CoreSettings::default()
        };
        let mut world = WorldState::new(
            vec![test_monitor(
                "mac",
                0,
                1000,
                800,
                CoordSpace::Logical,
                2.0,
                1,
            )],
            settings,
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 300, 300),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(0, 0, 300, 300),
            WindowPlacement::Tiling { parent: root },
            false,
        );
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(0, 0, 300, 300),
            WindowPlacement::Tiling { parent: root },
            false,
        );

        world.normalize_workspace(ws);
        let out = world.layout_workspace(ws);
        world.assert_invariants(true, true);
        assert_eq!(out.window_rects.len(), 3);

        // Available width = 1000 - 20 = 980. 3 equal weights -> 327, 327, 326 (exact sum = 980).
        // Odd inner gap 5 splits (0,3), (2,3), (2,0) -> adjacent gaps are exact 5px!
        let r1 = world.windows()[w1].last_physical_rect;
        let r2 = world.windows()[w2].last_physical_rect;
        let r3 = world.windows()[w3].last_physical_rect;
        assert!(r1.is_some() && r2.is_some() && r3.is_some());
        if let (Some(r1), Some(r2), Some(r3)) = (r1, r2, r3) {
            assert_eq!(r2.x - r1.right(), 5);
            assert_eq!(r3.x - r2.right(), 5);
            assert_eq!(r1.x, 10);
            assert_eq!(r3.right(), 990);
            // Physical height has macOS `tiling_height_inset = 1` subtracted ONCE: 800 - 20 - 1 = 779.
            assert_eq!(r1.height, 779);
            assert_eq!(r2.height, 779);
            assert_eq!(r3.height, 779);
        }
        // Virtual rects have ZERO inner gap and ZERO height inset: exact partition of [10..990] x [10..790].
        let v1 = world.windows()[w1].last_virtual_rect;
        let v2 = world.windows()[w2].last_virtual_rect;
        let v3 = world.windows()[w3].last_virtual_rect;
        if let (Some(v1), Some(v2), Some(v3)) = (v1, v2, v3) {
            assert_eq!(v1.right(), v2.x);
            assert_eq!(v2.right(), v3.x);
            assert_eq!(v1.width + v2.width + v3.width, 980);
            assert_eq!(v1.height, 780);
        }
    }

    #[test]
    fn water_filling_resize_preserves_total_weight_and_i6_under_extreme_deltas() {
        let mut weights = [1.0, 1.0, 1.0];
        let initial_sum: f64 = weights.iter().sum();

        // Grow beyond total span: siblings clamp at eff_min, sum stays constant.
        apply_water_filling_resize(&mut weights, 0, 100_000.0, 1000.0, 32.0);
        let sum_after_grow: f64 = weights.iter().sum();
        assert!((sum_after_grow - initial_sum).abs() < 1e-9);
        assert!(weights.iter().all(|&w| w >= MIN_WEIGHT));
        assert!(weights[1] > MIN_WEIGHT && weights[2] > MIN_WEIGHT);

        // Shrink massively: target clamps at eff_min, sum stays constant.
        apply_water_filling_resize(&mut weights, 0, -100_000.0, 1000.0, 32.0);
        let sum_after_shrink: f64 = weights.iter().sum();
        assert!((sum_after_shrink - initial_sum).abs() < 1e-9);
        assert!(weights.iter().all(|&w| w >= MIN_WEIGHT));

        // NaN min_tile_px and huge finite weights must never produce NaN or wrong span sums (M4).
        let mut w_nan = [1.0, 2.0, 3.0];
        apply_water_filling_resize(&mut w_nan, 0, 100.0, 1000.0, f64::NAN);
        assert!(w_nan.iter().all(|w| w.is_finite() && *w >= MIN_WEIGHT));

        let extreme_spans = allocate_proportional_spans(1920, &[f64::MAX, f64::MAX]);
        assert_eq!(extreme_spans.as_slice(), &[960, 960]);
    }

    #[test]
    fn floating_focus_projection_is_read_only_and_navigates_between_tiling_and_floating() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1000,
                800,
                CoordSpace::Physical,
                1.5,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        let left_tile = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 500, 800),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let right_tile = must_insert(
            &mut world,
            2,
            Rect::new(500, 0, 500, 800),
            WindowPlacement::Tiling { parent: root },
            false,
        );
        // Floating window centered at x=300 (inside left_tile [0..500], to the right of left_tile's center 250).
        let mid_float = must_insert(
            &mut world,
            3,
            Rect::new(250, 300, 100, 200),
            WindowPlacement::Floating { workspace: ws },
            false,
        );

        world.normalize_workspace(ws);
        let _ = world.layout_workspace(ws);
        assert_eq!(world.global_focus().window, Some(left_tile));

        // Focusing right from left_tile should land on mid_float, then right_tile!
        assert_eq!(
            world.cmd_focus(
                FocusTarget::Direction(CardinalDirection::Right),
                FocusOptions::default()
            ),
            Ok(true)
        );
        assert_eq!(world.global_focus().window, Some(mid_float));

        assert_eq!(
            world.cmd_focus(
                FocusTarget::Direction(CardinalDirection::Right),
                FocusOptions::default()
            ),
            Ok(true)
        );
        assert_eq!(world.global_focus().window, Some(right_tile));

        // Ignoring floating skips mid_float straight back to left_tile.
        assert_eq!(
            world.cmd_focus(
                FocusTarget::Direction(CardinalDirection::Left),
                FocusOptions {
                    ignore_floating: true,
                    ..FocusOptions::default()
                }
            ),
            Ok(true)
        );
        assert_eq!(world.global_focus().window, Some(left_tile));
    }

    #[test]
    fn pending_close_repairs_focus_immediately_and_closed_windows_cache_restores_selectively() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1920,
                1080,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        let w1 = must_insert(
            &mut world,
            10,
            Rect::new(0, 0, 960, 1080),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            20,
            Rect::new(960, 0, 960, 1080),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        assert_eq!(world.global_focus().window, Some(w2));

        // Marking focused w2 PendingClose immediately shifts focus to w1 (so `close; close` hits both!).
        world.mark_pending_close(w2, SimInstant(1_500_000));
        assert_eq!(world.global_focus().window, Some(w1));
        world.assert_invariants(true, false);

        // Expire deadline -> w2 remains alive (e.g., "Save?" dialog cancelled close).
        world.expire_pending_transitions(SimInstant(2_000_000));
        assert!(!world.windows()[w2].is_pending_close());

        // Simulate blackout + monitor change + new window + selective reappearance (H1):
        // restoring handle 10 must NOT resurrect handle 20, clobber monitors, wipe w3, or rewind WindowId.
        assert!(world.on_window_disappeared(PlatformWindowHandle(10)));
        assert!(world.on_window_disappeared(PlatformWindowHandle(20)));
        assert_eq!(world.windows().len(), 0);
        assert!(world.has_closed_windows_cache());

        world.sync_monitors(vec![test_monitor(
            "m_new",
            0,
            2560,
            1440,
            CoordSpace::Logical,
            2.0,
            0,
        )]);
        let cur_root = world.workspaces()[world.global_focus().workspace].root_tiling();
        let w3 = must_insert(
            &mut world,
            30,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: cur_root },
            true,
        );
        let w3_id = world.windows()[w3].id;

        assert!(world.try_restore_from_closed_windows_cache(PlatformWindowHandle(10)));
        // Only handle 10 + w3 exist (handle 20 is NOT resurrected, w3 is NOT wiped, monitor stays "m_new").
        assert_eq!(world.windows().len(), 2);
        assert!(world.window_by_handle(PlatformWindowHandle(10)).is_some());
        assert!(world.window_by_handle(PlatformWindowHandle(20)).is_none());
        assert!(world.window_by_handle(PlatformWindowHandle(30)).is_some());
        assert_eq!(world.monitors()[world.monitor_order()[0]].info.id, "m_new");
        let Some(restored_10) = world.window_by_handle(PlatformWindowHandle(10)) else {
            panic!("restored handle 10 missing");
        };
        assert!(world.windows()[restored_10].id > w3_id);

        // Second reappearing handle 20 can STILL restore from the preserved cache!
        assert!(world.try_restore_from_closed_windows_cache(PlatformWindowHandle(20)));
        assert_eq!(world.windows().len(), 3);
        world.assert_invariants(true, false);
    }

    #[test]
    fn zero_display_sync_synthesizes_virtual_fallback_and_minimized_focus_rejected() {
        let mut world = WorldState::new(Vec::new(), CoreSettings::default());
        world.assert_invariants(true, false);
        assert_eq!(world.monitors().len(), 1);
        let initial_ws = world.global_focus().workspace;

        let min_win = must_insert(
            &mut world,
            99,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::NativeMinimized {
                restore_to: RestorePlacement::Tiling,
            },
            true,
        );
        let min_id = world.windows()[min_win].id;
        assert_eq!(world.global_focus().window, None);
        assert_eq!(
            world.cmd_focus(FocusTarget::WindowId(min_id), FocusOptions::default()),
            Err(CommandError::UnfocusableWindow)
        );
        world.assert_invariants(true, false);

        // Syncing from 0-display fallback to real monitors adopts the fallback workspace (M2),
        // keeping focus on `initial_ws` instead of kicking focus to a spurious empty workspace!
        world.sync_monitors(vec![
            test_monitor("d1", 0, 1920, 1080, CoordSpace::Physical, 1.0, 0),
            test_monitor("d2", 1920, 2560, 1440, CoordSpace::Physical, 1.5, 0),
        ]);
        assert_eq!(world.monitors().len(), 2);
        assert_eq!(world.global_focus().workspace, initial_ws);
        world.assert_invariants(true, false);

        world.sync_monitors(Vec::new());
        assert_eq!(world.monitors().len(), 1);
        world.assert_invariants(true, false);
    }

    #[test]
    fn move_across_must_be_flattened_tombstones_and_move_out_match_upstream() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1920,
                1080,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        // Build `root(H) = [W1, W2, sub_V([W3, W_inv])]`, then make W_inv Invisible so sub_V is MustBeFlattened!
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w_inv = must_insert(
            &mut world,
            4,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            false,
        );

        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        world.set_window_life_status(w_inv, WindowLifeStatus::Invisible);
        world.normalize_workspace(ws);

        // Verify sub_V is MustBeFlattened and focus W2, then move Right -> W2 must cross past C_mbf, NOT teleport to index 0 (C1)!
        assert!(world.focus_window(w2, false));
        assert_eq!(world.cmd_move(CardinalDirection::Right), Ok(true));
        let children = world.containers()[root].children();
        assert_eq!(children[0], TilingChild::Window(w1));
        assert_eq!(children[children.len() - 1], TilingChild::Window(w2));

        // Make W3 visible and test wrapping an Accordion root via perpendicular `cmd_move(Down)` -> outer root MUST become Tiles (C1)!
        world.set_window_life_status(w_inv, WindowLifeStatus::Alive);
        assert!(world.cmd_flatten_workspace_tree(ws));
        assert!(world.focus_window(w3, false));
        assert_eq!(world.cmd_layout(&[LayoutToggleTarget::Accordion]), Ok(true));
        assert_eq!(world.containers()[root].layout, LayoutKind::Accordion);
        assert_eq!(world.cmd_move(CardinalDirection::Down), Ok(true));
        assert_eq!(world.containers()[root].layout, LayoutKind::Tiles);
        assert_eq!(world.containers()[root].orientation, Orientation::Vertical);
        world.assert_invariants(true, true);
    }

    #[test]
    fn accordion_entry_respects_order_except_when_it_would_rotate_ancestors() {
        use LayoutToggleTarget::{HAccordion, Tiles, VAccordion};
        use Orientation::{Horizontal, Vertical};
        for (axis, join, first, second) in [
            (Horizontal, CardinalDirection::Right, HAccordion, VAccordion),
            (Vertical, CardinalDirection::Down, VAccordion, HAccordion),
        ] {
            let mut world = WorldState::new(
                vec![test_monitor(
                    "m1",
                    0,
                    1200,
                    800,
                    CoordSpace::Logical,
                    1.0,
                    0,
                )],
                CoreSettings::default(),
            );
            let ws = world.global_focus().workspace;
            let root = world.workspaces()[ws].root_tiling();
            for id in 1..=3 {
                must_insert(
                    &mut world,
                    id,
                    Rect::new(0, 0, 300, 300),
                    WindowPlacement::Tiling { parent: root },
                    true,
                );
            }
            let pair = [first, second];
            assert_eq!(world.cmd_layout(&pair), Ok(true));
            assert_eq!(world.containers()[root].orientation, axis);
            assert_eq!(world.cmd_layout(&[Tiles]), Ok(true));
            let middle = world
                .window_by_handle(PlatformWindowHandle(2))
                .unwrap_or_else(|| panic!("missing middle"));
            assert!(world.focus_window(middle, false));
            assert_eq!(world.cmd_join_with(join), Ok(true));
            let (nested, _) = world
                .nearest_alive_tiling_parent(TilingChild::Window(middle))
                .unwrap_or_else(|| panic!("missing nested group"));
            assert_ne!(nested, root);
            let nested_axis = world.containers()[nested].orientation;
            assert_ne!(nested_axis, axis);

            for targets in [&[first][..], &[first, second, Tiles][..]] {
                let mut explicit = world.clone();
                assert_eq!(explicit.cmd_layout(targets), Ok(true));
                assert_eq!(explicit.containers()[nested].orientation, axis);
            }
            let mut independent = world.clone();
            independent.settings.opposite_orientation = false;
            assert_eq!(independent.cmd_layout(&pair), Ok(true));
            assert_eq!(independent.containers()[nested].orientation, axis);
            assert_eq!(independent.containers()[root].orientation, axis);

            assert_eq!(world.cmd_layout(&pair), Ok(true));
            assert_eq!(world.containers()[nested].layout, LayoutKind::Accordion);
            assert_eq!(world.containers()[nested].orientation, nested_axis);
            assert_eq!(world.containers()[root].orientation, axis);
            // Option 1: rotating the nested accordion no longer rotates the root ancestor.
            assert_eq!(world.cmd_layout(&pair), Ok(true));
            assert_eq!(world.containers()[nested].orientation, axis);
            assert_eq!(world.containers()[root].orientation, axis);
            world.assert_invariants(true, false);
        }
    }

    #[test]
    fn pending_close_does_not_alter_i7_and_chained_focus_uses_closed_origin() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1920,
                1080,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        // Build [W1(MRU#2), W2(middle), W3(right, focused)] and run `mark_pending_close(W3); cmd_focus(Left)` (H2).
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 640, 1080),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(640, 0, 640, 1080),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(1280, 0, 640, 1080),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        // Make W1 MRU#2, W3 MRU#1 (so MRU repair would jump to W1, while geometric Left of W3 is W2!).
        assert!(world.focus_window(w1, false));
        assert!(world.focus_window(w3, false));
        let _ = world.layout_workspace(ws);

        world.mark_pending_close(w3, SimInstant(1_500));
        assert_eq!(world.global_focus().window, Some(w1)); // immediate MRU repair
        // Immediately chained `focus left` MUST focus W2 (left of closed W3), NOT hit left boundary from W1!
        assert_eq!(
            world.cmd_focus(
                FocusTarget::Direction(CardinalDirection::Left),
                FocusOptions::default()
            ),
            Ok(true)
        );
        assert_eq!(world.global_focus().window, Some(w2));

        // Also test C2: PendingClose inside a 2-child subcontainer + normalize + expire + cmd_focus NEVER panics on I7!
        world.expire_pending_transitions(SimInstant(2_000));
        assert!(world.focus_window(w2, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        world.mark_pending_close(w2, SimInstant(3_000));
        world.normalize_workspace(ws);
        world.assert_invariants(true, false);
        world.expire_pending_transitions(SimInstant(4_000));
        assert_eq!(
            world.cmd_focus(
                FocusTarget::Direction(CardinalDirection::Left),
                FocusOptions::default()
            ),
            Ok(true)
        );
        world.assert_invariants(true, true);
    }

    #[test]
    fn directional_focus_descends_snapped_leaf_and_join_with_nested_uses_deep_move_in() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1920,
                1080,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();

        // Build `root(H) = [W1, sub_V([sub_H([W2, W3]), W4])]` with W3 MRU inside sub_H.
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let _w4 = must_insert(
            &mut world,
            4,
            Rect::new(0, 0, 500, 500),
            WindowPlacement::Tiling { parent: root },
            true,
        );

        // Join W3 with W4 -> sub_V([W3, W4]); focus W2 and join-with Right -> deep_move_in into sub_V (C4)!
        assert!(world.focus_window(w3, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        assert!(world.focus_window(w2, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        // sub_V MUST still be Vertical (NOT wrapped & flipped to Horizontal)!
        let TilingChild::Container(sub_v) = world.containers()[root].children()[1] else {
            panic!("expected sub_V container at root[1]");
        };
        assert_eq!(world.containers()[sub_v].orientation, Orientation::Vertical);

        // `deep_move_in` inserted `w2` at index `deepTargetIndex + 1` -> `sub_V = [w3, w2, w4]`.
        // Join `w3` Down with `w2` -> creates `sub_H([w3, w2])` inside `sub_V`!
        assert!(world.focus_window(w3, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Down), Ok(true));
        // Make `w2` (rightmost) MRU inside `sub_H`, then focus `w1` and focus Right ->
        // MUST snap to `w3` (leftmost of `sub_H`), NOT MRU `w2` (C3)!
        assert!(world.focus_window(w2, false));
        assert!(world.focus_window(w1, false));
        assert_eq!(
            world.cmd_focus(
                FocusTarget::Direction(CardinalDirection::Right),
                FocusOptions::default()
            ),
            Ok(true)
        );
        assert_eq!(world.global_focus().window, Some(w3));
        world.assert_invariants(true, true);
    }

    #[test]
    fn layout_split_summon_and_monitor_direction_edge_cases() {
        let mut settings = CoreSettings {
            flatten_containers: false,
            opposite_orientation: true,
            ..CoreSettings::default()
        };
        let ws2_name = must_ws_name("2");
        settings
            .force_assigned_workspaces
            .insert(ws2_name.clone(), 1);

        let mut world = WorldState::new(
            vec![
                test_monitor("m1", -1920, 1920, 1080, CoordSpace::Logical, 1.0, 0),
                test_monitor("m2", 0, 1920, 1080, CoordSpace::Logical, 1.0, 0),
            ],
            settings,
        );
        let ws1 = world.global_focus().workspace;
        let root1 = world.workspaces()[ws1].root_tiling();

        // H6: `cmd_split` on 1-child root flips parent orientation in-place.
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(-1900, 0, 400, 400),
            WindowPlacement::Tiling { parent: root1 },
            true,
        );
        assert_eq!(world.cmd_split(SplitOrientation::Vertical), Ok(true));
        assert_eq!(world.containers()[root1].orientation, Orientation::Vertical);
        assert_eq!(world.containers()[root1].children().len(), 1);

        // H6: `cmd_layout` rejects tiling specs on Floating and rejects NativeFullscreen.
        assert_eq!(world.cmd_layout(&[LayoutToggleTarget::Floating]), Ok(true));
        assert_eq!(
            world.cmd_layout(&[LayoutToggleTarget::Tiles, LayoutToggleTarget::Horizontal]),
            Err(CommandError::UnsupportedForPlacement)
        );
        assert_eq!(world.cmd_layout(&[LayoutToggleTarget::Tiling]), Ok(true));
        assert!(world.set_window_placement(
            w1,
            WindowPlacement::NativeFullscreen {
                workspace: ws1,
                restore_to: RestorePlacement::Tiling,
            },
            None,
            MruPolicy::PromoteToFront,
        ));
        assert_eq!(
            world.cmd_layout(&[LayoutToggleTarget::Floating]),
            Err(CommandError::UnsupportedForPlacement)
        );

        // H5: `cmd_summon_workspace` rejects force-assigned ws2 (pinned to m2/idx 1) when focused on m1 (idx 0)!
        let m1_key = world.monitor_order()[0];
        let m1_ws = world.monitors()[m1_key].visible_workspace();
        assert!(world.focus_workspace(m1_ws));
        assert_eq!(
            world.cmd_summon_workspace(&ws2_name),
            Err(CommandError::WorkspaceForceAssigned)
        );
        assert_eq!(world.global_focus().workspace, m1_ws);

        // M1: Horizontal dual-monitor setup with `Up`: never wraps orthogonally to `m2`;
        // `wrap=false` returns `None`, `wrap=true` wraps modulo 1 onto `m1` (`FocusMonitorCommand.swift:24`).
        assert_eq!(
            focus::find_monitor_in_direction(&world, m1_key, CardinalDirection::Up, false),
            None
        );
        assert_eq!(
            focus::find_monitor_in_direction(&world, m1_key, CardinalDirection::Up, true),
            Some(m1_key)
        );
        assert_eq!(
            focus::find_monitor_in_direction(&world, m1_key, CardinalDirection::Right, false),
            Some(world.monitor_order()[1])
        );
        world.assert_invariants(true, true);
    }

    #[test]
    fn drag_resize_single_sided_accordion_padding_and_extreme_gap_clamping() {
        // H3 + M4: `accordion_padding_for_index` priority & `usize::MAX` overflow safety.
        assert_eq!(accordion_padding_for_index(30, 0, 4, 2), (0, 30));
        assert_eq!(accordion_padding_for_index(30, 3, 4, 2), (30, 0));
        assert_eq!(accordion_padding_for_index(30, 1, 4, 2), (0, 60));
        assert_eq!(accordion_padding_for_index(30, 2, 4, 1), (60, 0));
        assert_eq!(accordion_padding_for_index(30, 1, 4, usize::MAX), (30, 30));

        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                -1920,
                1920,
                1080,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws1 = world.global_focus().workspace;
        let root1 = world.workspaces()[ws1].root_tiling();
        let m1_key = world.monitor_order()[0];

        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(-1900, 0, 400, 400),
            WindowPlacement::Tiling { parent: root1 },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(-1500, 0, 400, 400),
            WindowPlacement::Tiling { parent: root1 },
            false,
        );
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(-1000, 0, 400, 400),
            WindowPlacement::Tiling { parent: root1 },
            false,
        );
        let _ = world.layout_workspace(ws1);

        // H7: Single-sided drag-resize leaves opposite-side sibling untouched, rejects NaN & stale snapshots.
        let snaps = world.snapshot_drag_resize(w2, Orientation::Horizontal);
        assert_eq!(snaps.len(), 1);
        let w1_before = world.windows()[w1].weight;
        assert!(!world.apply_drag_resize_snapshot(&snaps[0], DragSide::After, f64::NAN));
        assert!(world.apply_drag_resize_snapshot(&snaps[0], DragSide::After, 200.0));
        assert!((world.windows()[w1].weight - w1_before).abs() < 1e-12);
        assert!(world.windows()[w2].weight > w1_before);
        assert!(world.windows()[w3].weight < w1_before);
        assert!(world.remove_window(w3));
        assert!(!world.apply_drag_resize_snapshot(&snaps[0], DragSide::After, 100.0));

        // H4: Extreme gaps exceeding container span never escape monitor work_area.
        world.settings.gaps = GapConfig {
            inner_horizontal: 5000,
            inner_vertical: 5000,
            outer_left: 5000,
            outer_right: 5000,
            outer_top: 5000,
            outer_bottom: 5000,
        };
        let _ = world.layout_workspace(ws1);
        let mon_wa = world.monitors()[m1_key].info.work_area;
        for w in [w1, w2] {
            let Some(r) = world.windows()[w].last_physical_rect else {
                panic!("missing physical rect for {w:?}");
            };
            assert!(mon_wa.contains_rect(r), "{r:?} escaped {mon_wa:?}");
        }
        world.assert_invariants(true, true);
    }

    #[test]
    fn multi_level_drag_resize_preserves_inner_siblings_and_enforces_i6_i10() {
        // Build `outer_H([ inner_H([A(400), B(400)]), C(800) ])` on a 1600px wide monitor.
        let mut settings = CoreSettings {
            opposite_orientation: false,
            flatten_containers: false,
            ..CoreSettings::default()
        };
        settings.gaps = GapConfig::default();
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1600,
                900,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            settings,
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        let wa = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 400, 900),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let wb = must_insert(
            &mut world,
            2,
            Rect::new(400, 0, 400, 900),
            WindowPlacement::Tiling { parent: root },
            false,
        );
        let wc = must_insert(
            &mut world,
            3,
            Rect::new(800, 0, 800, 900),
            WindowPlacement::Tiling { parent: root },
            false,
        );
        // Group A and B inside an inner horizontal container so outer_H has [inner_H([A, B]), C].
        assert!(world.focus_window(wa, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        let inner = match world.windows()[wa].placement() {
            WindowPlacement::Tiling { parent } => parent,
            other => panic!("expected tiling parent, got {other:?}"),
        };
        assert_ne!(inner, root);
        // Explicitly set inner horizontal & weights so A=400, B=400, C=800.
        assert!(world.cmd_layout(&[LayoutToggleTarget::Horizontal]).is_ok());
        let _ = world.layout_workspace(ws);
        assert_eq!(
            world.windows()[wa].last_physical_rect.map(|r| r.width),
            Some(400)
        );
        assert_eq!(
            world.windows()[wb].last_physical_rect.map(|r| r.width),
            Some(400)
        );
        assert_eq!(
            world.windows()[wc].last_physical_rect.map(|r| r.width),
            Some(800)
        );

        // Drag B's right edge +200px (`DragSide::After`): inner_H has empty `After` range, so
        // resize propagates to outer_H AND exact proportional identity keeps A at EXACT 400px (`C2`)!
        let snaps = world.snapshot_drag_resize(wb, Orientation::Horizontal);
        assert_eq!(snaps.len(), 2);
        assert!(world.apply_multi_level_drag_resize(&snaps, DragSide::After, 200.0));
        let _ = world.layout_workspace(ws);
        assert_eq!(
            world.windows()[wa].last_physical_rect.map(|r| r.width),
            Some(400),
            "untouched inner sibling A MUST remain exact 400px (`C2`)"
        );
        assert_eq!(
            world.windows()[wb].last_physical_rect.map(|r| r.width),
            Some(600),
            "dragged B MUST grow to 600px"
        );
        assert_eq!(
            world.windows()[wc].last_physical_rect.map(|r| r.width),
            Some(600),
            "outer right sibling C MUST shrink to 600px"
        );
        world.assert_invariants(false, true);

        // Extreme shrink (-500px) against inner_H MUST clamp safely without driving weight <= 0 (`I6`/`I10`).
        assert!(world.apply_multi_level_drag_resize(&snaps, DragSide::After, -500.0));
        let _ = world.layout_workspace(ws);
        assert!(world.windows()[wb].weight >= MIN_WEIGHT);
        assert!(
            world.windows()[wb]
                .last_physical_rect
                .is_some_and(|r| r.width >= 32)
        );
        world.assert_invariants(false, true);
    }

    #[test]
    fn tiling_mouse_drop_swaps_same_ws_moves_cross_monitor_and_floating_reparents_without_scaling()
    {
        let mut world = WorldState::new(
            vec![
                test_monitor("m1", 0, 1000, 800, CoordSpace::Physical, 2.0, 0),
                test_monitor("m2", 1000, 1000, 800, CoordSpace::Physical, 1.0, 0),
            ],
            CoreSettings::default(),
        );
        let m1 = world.monitor_order()[0];
        let m2 = world.monitor_order()[1];
        let ws1 = world.monitors()[m1].visible_workspace();
        let ws2 = world.monitors()[m2].visible_workspace();
        let root1 = world.workspaces()[ws1].root_tiling();

        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 500, 800),
            WindowPlacement::Tiling { parent: root1 },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(500, 0, 500, 800),
            WindowPlacement::Tiling { parent: root1 },
            false,
        );
        let _ = world.layout_workspace(ws1);

        // 1. Same-workspace drag-to-swap (`C3`): drop w1 onto w2's center.
        assert!(world.commit_tiling_mouse_drop(w1, ws1, Point::new(750, 400)));
        assert_eq!(
            world.windows()[w1].last_physical_rect.map(|r| r.x),
            Some(500)
        );
        assert_eq!(world.windows()[w2].last_physical_rect.map(|r| r.x), Some(0));
        world.assert_invariants(true, true);

        // 2. Cross-monitor drag-to-move (`C3`): drop w1 onto empty ws2 on Monitor 2.
        assert!(world.commit_tiling_mouse_drop(w1, ws2, Point::new(1500, 400)));
        assert_eq!(world.window_workspace(w1), Some(ws2));
        assert_eq!(world.window_workspace(w2), Some(ws1));
        assert_eq!(world.global_focus().workspace, ws2);
        assert_eq!(world.global_focus().window, Some(w1));
        world.assert_invariants(true, true);

        // 3. Floating window dragged from Monitor 1 (2.0x) to Monitor 2 (1.0x) preserves exact
        //    OS-positioned rect without double-scaling (`H2`).
        let wf = must_insert(
            &mut world,
            3,
            Rect::new(100, 100, 400, 300),
            WindowPlacement::Floating { workspace: ws1 },
            true,
        );
        let os_final = Rect::new(1200, 150, 400, 300);
        assert!(world.reparent_floating_window_from_user_drag(wf, ws2, os_final));
        assert_eq!(world.window_workspace(wf), Some(ws2));
        assert_eq!(world.windows()[wf].floating_rect, Some(os_final));
        world.assert_invariants(true, true);
    }

    #[test]
    fn visible_window_at_point_respects_mru_floating_wm_fullscreen_native_fs_and_no_nearest_fallback()
     {
        let mut mon = test_monitor("m1", 0, 1000, 800, CoordSpace::Logical, 1.0, 0);
        mon.work_area = Rect::new(0, 25, 1000, 775);
        let mut world = WorldState::new(vec![mon], CoreSettings::default());
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 25, 500, 775),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(500, 25, 500, 775),
            WindowPlacement::Tiling { parent: root },
            false,
        );
        let _ = world.layout_workspace(ws);

        // Menu bar (`y = 10` outside `work_area`) MUST return `None` when `allow_nearest_fallback = false` (`H3`).
        assert_eq!(
            world.find_visible_window_at_point(ws, Point::new(250, 10), true, false),
            None
        );
        assert_eq!(
            world.find_visible_window_at_point(ws, Point::new(250, 200), true, false),
            Some(w1)
        );

        // WM `fullscreen` on w2 covers w1: pointer over w1's old rect MUST return `Some(w2)` (`H3`).
        assert!(world.focus_window(w2, false));
        assert!(world.cmd_fullscreen(ToggleMode::On, false).is_ok());
        let _ = world.layout_workspace(ws);
        assert_eq!(
            world.find_visible_window_at_point(ws, Point::new(250, 200), true, false),
            Some(w2)
        );
        assert!(world.cmd_fullscreen(ToggleMode::Off, false).is_ok());
        let _ = world.layout_workspace(ws);

        // MRU topmost floating window wins over older overlapping floating window and tiled windows (`H3`).
        let f1 = must_insert(
            &mut world,
            3,
            Rect::new(100, 100, 300, 300),
            WindowPlacement::Floating { workspace: ws },
            true,
        );
        let f2 = must_insert(
            &mut world,
            4,
            Rect::new(150, 150, 300, 300),
            WindowPlacement::Floating { workspace: ws },
            true,
        );
        assert_eq!(
            world.find_visible_window_at_point(ws, Point::new(200, 200), true, false),
            Some(f2)
        );
        assert!(world.focus_window(f1, false));
        assert_eq!(
            world.find_visible_window_at_point(ws, Point::new(200, 200), true, false),
            Some(f1)
        );

        // Active `NativeFullscreen` window suppresses FFM hits on obscured windows (`H3`).
        let _ = must_insert(
            &mut world,
            5,
            Rect::new(0, 0, 1000, 800),
            WindowPlacement::NativeFullscreen {
                workspace: ws,
                restore_to: RestorePlacement::Tiling,
            },
            true,
        );
        assert_eq!(
            world.find_visible_window_at_point(ws, Point::new(200, 200), true, false),
            None
        );
        world.assert_invariants(true, true);
    }

    #[test]
    fn cmd_gaps_normalizes_negative_clamps_bounds_and_preserves_restore_rect() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1000,
                600,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings {
                gaps: GapConfig {
                    inner_horizontal: -10,
                    inner_vertical: -4,
                    ..GapConfig::default()
                },
                ..CoreSettings::default()
            },
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 500, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(500, 0, 500, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let _ = world.layout_workspace(ws);
        let orig_restore = world.windows()[w1].last_restore_rect;

        // Visual no-op on negative TOML gaps.
        assert!(!world.cmd_gaps(GapsTarget::Inner, ResizeMode::Sub(5)));
        assert_eq!(world.settings.gaps.inner_horizontal, -10);

        // Increasing from effective 0 moves visibly to 5.
        assert!(world.cmd_gaps(GapsTarget::Inner, ResizeMode::Add(5)));
        assert_eq!(world.settings.gaps.inner_horizontal, 5);
        assert_eq!(world.settings.gaps.inner_vertical, 5);

        // Clamps to MAX_RUNTIME_GAP_PX on absurd IPC input and ignores no-op repeat.
        assert!(world.cmd_gaps(GapsTarget::InnerHorizontal, ResizeMode::Set(i32::MAX)));
        assert_eq!(world.settings.gaps.inner_horizontal, MAX_RUNTIME_GAP_PX);
        assert!(!world.cmd_gaps(GapsTarget::InnerHorizontal, ResizeMode::Add(10)));

        // Shrinking back to 0 works and reports false once at floor.
        assert!(world.cmd_gaps(GapsTarget::Inner, ResizeMode::Sub(500)));
        assert_eq!(world.settings.gaps.inner_horizontal, 0);
        assert_eq!(world.settings.gaps.inner_vertical, 0);
        assert!(!world.cmd_gaps(GapsTarget::Inner, ResizeMode::Sub(5)));

        // Zero-size physical rects never overwrite `last_restore_rect`.
        world.settings.gaps.inner_horizontal = 2000;
        let _ = world.layout_workspace(ws);
        assert_eq!(world.windows()[w1].last_restore_rect, orig_restore);
        assert_eq!(world.windows()[w2].last_restore_rect.width, 500);
        world.assert_invariants(true, true);
    }

    #[test]
    fn visible_affected_tile_handles_filters_axis_nested_and_fullscreen() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1000,
                600,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        let _w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 500, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(500, 0, 500, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let _ = world.layout_workspace(ws);

        let handles = world.visible_affected_tile_handles(GapsTarget::Inner);
        assert_eq!(handles.len(), 2);
        assert!(handles.contains(&PlatformWindowHandle(1)));
        assert!(handles.contains(&PlatformWindowHandle(2)));
        assert_eq!(
            world.visible_affected_tile_handles(GapsTarget::InnerVertical),
            Vec::<PlatformWindowHandle>::new()
        );
        assert_eq!(
            world
                .visible_affected_tile_handles(GapsTarget::InnerHorizontal)
                .len(),
            2
        );
        if let Some(win) = world.windows.get_mut(w2) {
            win.is_fullscreen = true;
            win.no_outer_gaps_in_fullscreen = false;
        }
        assert_eq!(
            world.visible_affected_tile_handles(GapsTarget::InnerHorizontal),
            vec![PlatformWindowHandle(1)]
        );
        let outer_with_fs = world.visible_affected_tile_handles(GapsTarget::Outer);
        assert!(outer_with_fs.contains(&PlatformWindowHandle(1)));
        assert!(outer_with_fs.contains(&PlatformWindowHandle(2)));
        if let Some(win) = world.windows.get_mut(w2) {
            win.no_outer_gaps_in_fullscreen = true;
        }
        assert_eq!(
            world.visible_affected_tile_handles(GapsTarget::Outer),
            vec![PlatformWindowHandle(1)]
        );
        if let Some(win) = world.windows.get_mut(w2) {
            win.is_fullscreen = false;
            win.no_outer_gaps_in_fullscreen = false;
        }
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(500, 300, 500, 300),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        assert!(world.focus_window(w2, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        let nested = world.visible_affected_tile_handles(GapsTarget::InnerHorizontal);
        assert!(nested.contains(&PlatformWindowHandle(1)));
        assert!(nested.contains(&PlatformWindowHandle(2)));
        assert!(nested.contains(&PlatformWindowHandle(3)));
        let _ = w3;
        world.assert_invariants(true, true);
    }

    #[test]
    fn visible_affected_tile_handles_includes_sole_window_only_for_outer_and_all() {
        let mut solo = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1000,
                600,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let solo_ws = solo.global_focus().workspace;
        let solo_root = solo.workspaces()[solo_ws].root_tiling();
        let solo_w = must_insert(
            &mut solo,
            10,
            Rect::new(0, 0, 1000, 600),
            WindowPlacement::Tiling { parent: solo_root },
            true,
        );
        let _ = solo.layout_workspace(solo_ws);
        assert_eq!(
            solo.visible_affected_tile_handles(GapsTarget::Inner),
            Vec::<PlatformWindowHandle>::new()
        );
        assert_eq!(
            solo.visible_affected_tile_handles(GapsTarget::Outer),
            vec![PlatformWindowHandle(10)]
        );
        assert_eq!(
            solo.visible_affected_tile_handles(GapsTarget::All),
            vec![PlatformWindowHandle(10)]
        );
        if let Some(w) = solo.windows.get_mut(solo_w) {
            w.is_fullscreen = true;
            w.no_outer_gaps_in_fullscreen = false;
        }
        assert_eq!(
            solo.visible_affected_tile_handles(GapsTarget::All),
            vec![PlatformWindowHandle(10)]
        );
        if let Some(w) = solo.windows.get_mut(solo_w) {
            w.no_outer_gaps_in_fullscreen = true;
        }
        assert_eq!(
            solo.visible_affected_tile_handles(GapsTarget::All),
            Vec::<PlatformWindowHandle>::new()
        );
        solo.assert_invariants(true, true);
    }

    #[test]
    fn cmd_gaps_all_and_outer_preserve_fullscreen_and_floating_rects_when_collapsed() {
        let mut world = WorldState::new(
            vec![test_monitor("m1", 0, 400, 400, CoordSpace::Logical, 1.0, 0)],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        let w_tile = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 400, 400),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w_float = must_insert(
            &mut world,
            2,
            Rect::new(40, 40, 200, 150),
            WindowPlacement::Floating { workspace: ws },
            true,
        );
        let _ = world.layout_workspace(ws);
        let float_restore = world.windows()[w_float].floating_rect;

        // Both inner and outer advance on `GapsTarget::All`.
        assert!(world.cmd_gaps(GapsTarget::All, ResizeMode::Add(5)));
        assert_eq!(world.settings.gaps.inner_horizontal, 5);
        assert_eq!(world.settings.gaps.inner_vertical, 5);
        assert_eq!(world.settings.gaps.outer_left, 5);
        assert_eq!(world.settings.gaps.outer_right, 5);
        assert_eq!(world.settings.gaps.outer_top, 5);
        assert_eq!(world.settings.gaps.outer_bottom, 5);

        let tile_restore = world.windows()[w_tile].last_restore_rect;
        // Collapsing `virtual_root` with outer = 256 preserves tiling & floating fullscreen restore rects.
        if let Some(w) = world.windows.get_mut(w_tile) {
            w.is_fullscreen = true;
            w.no_outer_gaps_in_fullscreen = false;
        }
        if let Some(w) = world.windows.get_mut(w_float) {
            w.is_fullscreen = true;
            w.no_outer_gaps_in_fullscreen = false;
        }
        assert!(world.cmd_gaps(GapsTarget::Outer, ResizeMode::Set(MAX_RUNTIME_GAP_PX)));
        assert_eq!(world.windows()[w_tile].last_restore_rect, tile_restore);
        assert_eq!(world.windows()[w_tile].safe_restore_rect(), tile_restore);
        assert_eq!(world.windows()[w_float].floating_rect, float_restore);
        assert_eq!(
            world.windows()[w_float].safe_restore_rect(),
            Rect::new(40, 40, 200, 150)
        );
        assert_eq!(
            world.windows()[w_float].last_restore_rect,
            Rect::new(40, 40, 200, 150)
        );
        world.assert_invariants(true, true);
    }

    #[test]
    fn cmd_gaps_updates_each_per_monitor_entry() {
        let mut world = WorldState::new(
            vec![
                test_monitor("m1", 0, 1000, 600, CoordSpace::Logical, 1.0, 0),
                test_monitor("m2", 1000, 1000, 600, CoordSpace::Logical, 1.0, 0),
            ],
            CoreSettings {
                monitor_gaps: vec![
                    GapConfig {
                        inner_horizontal: 4,
                        inner_vertical: 4,
                        ..GapConfig::default()
                    },
                    GapConfig {
                        inner_horizontal: 10,
                        inner_vertical: 10,
                        ..GapConfig::default()
                    },
                ],
                ..CoreSettings::default()
            },
        );
        assert!(world.cmd_gaps(GapsTarget::Inner, ResizeMode::Add(5)));
        assert_eq!(world.settings.monitor_gaps[0].inner_horizontal, 9);
        assert_eq!(world.settings.monitor_gaps[1].inner_horizontal, 15);
    }

    #[test]
    fn get_stub_workspace_reuses_empty_persistent_avoids_donor_prev_and_falls_back_to_numeric() {
        let ws_name = |s: &str| LogicalWorkspaceName::parse(s).ok();
        let (Some(n1), Some(n2), Some(n3), Some(n4), Some(n5)) = (
            ws_name("1"),
            ws_name("2"),
            ws_name("3"),
            ws_name("4"),
            ws_name("5"),
        ) else {
            panic!("invalid ws names");
        };
        let mut world = WorldState::new(
            vec![
                test_monitor("m1", 0, 1000, 600, CoordSpace::Logical, 1.0, 0),
                test_monitor("m2", 1000, 1000, 600, CoordSpace::Logical, 1.0, 0),
            ],
            CoreSettings {
                persistent_workspaces: vec![n1.clone(), n2.clone(), n3.clone(), n4.clone()],
                ..CoreSettings::default()
            },
        );
        let (m1, m2) = (world.monitor_order()[0], world.monitor_order()[1]);
        let (w1, w2, w3, w4) = (
            world.ensure_workspace_on_monitor(&n1, m2),
            world.ensure_workspace_on_monitor(&n2, m1),
            world.ensure_workspace_on_monitor(&n3, m1),
            world.ensure_workspace_on_monitor(&n4, m1),
        );
        world.reparent_workspace(w1, m2);
        world.reparent_workspace(w2, m1);
        world.reparent_workspace(w3, m1);
        world.reparent_workspace(w4, m1);
        assert!(world.focus_workspace(w1));
        assert!(world.focus_workspace(w3));
        assert!(world.focus_workspace(w2));
        let extras: Vec<WorkspaceKey> = world.monitors()[m2]
            .workspaces
            .iter()
            .copied()
            .filter(|&w| w != w1)
            .collect();
        for ex in extras {
            world.reparent_workspace(ex, m1);
        }
        assert_eq!(world.monitors()[m2].workspaces, vec![w1]);
        // Step 3 prefers w4 over donor m1's prev_visible_workspace (w3).
        world.reparent_workspace(w1, m1);
        assert_eq!(world.monitors()[m2].visible_workspace, w4);
        assert_eq!(world.monitors()[m1].prev_visible_workspace, Some(w3));
        world.assert_invariants(true, true);

        // When only donor's prev_visible_workspace (w3) is empty & invisible, step 3 takes it.
        let r1 = world.workspaces()[w1].root_tiling();
        let r2 = world.workspaces()[w2].root_tiling();
        let _ = must_insert(
            &mut world,
            10,
            Rect::new(0, 0, 500, 600),
            WindowPlacement::Tiling { parent: r1 },
            true,
        );
        let _ = must_insert(
            &mut world,
            11,
            Rect::new(0, 0, 500, 600),
            WindowPlacement::Tiling { parent: r2 },
            true,
        );
        assert!(world.focus_workspace(w3));
        assert!(world.focus_workspace(w2));
        assert_eq!(world.monitors()[m2].workspaces, vec![w4]);
        world.reparent_workspace(w4, m1);
        assert_eq!(world.monitors()[m2].visible_workspace, w3);
        assert_eq!(world.monitors()[m1].prev_visible_workspace, None);

        // Step 4: once w1, w2, w3, w4 are all occupied or visible, allocate fresh "5".
        let r4 = world.workspaces()[w4].root_tiling();
        let _ = must_insert(
            &mut world,
            12,
            Rect::new(0, 0, 500, 600),
            WindowPlacement::Tiling { parent: r4 },
            true,
        );
        assert_eq!(world.monitors()[m2].workspaces, vec![w3]);
        world.reparent_workspace(w3, m1);
        let stub = world.monitors()[m2].visible_workspace;
        assert_eq!(world.workspaces()[stub].name, n5);
        world.assert_invariants(true, true);
    }

    #[test]
    fn get_stub_workspace_never_steals_focused_during_sync_monitors() {
        let ws_name = |s: &str| LogicalWorkspaceName::parse(s).ok();
        let (Some(n1), Some(n2), Some(n3), Some(n4), Some(nf)) = (
            ws_name("1"),
            ws_name("2"),
            ws_name("3"),
            ws_name("4"),
            ws_name("F"),
        ) else {
            panic!("invalid ws names");
        };
        let mut force_assigned = std::collections::BTreeMap::new();
        force_assigned.insert(nf.clone(), 1);
        let mut world = WorldState::new(
            vec![
                test_monitor("m1", 0, 1000, 600, CoordSpace::Logical, 1.0, 0),
                test_monitor("m2", 1000, 1000, 600, CoordSpace::Logical, 1.0, 0),
                test_monitor("m3", 2000, 1000, 600, CoordSpace::Logical, 1.0, 0),
                test_monitor("m4", 3000, 1000, 600, CoordSpace::Logical, 1.0, 0),
            ],
            CoreSettings {
                persistent_workspaces: vec![n1.clone(), n2.clone(), n3.clone(), n4.clone()],
                force_assigned_workspaces: force_assigned,
                ..CoreSettings::default()
            },
        );
        let (dm1, dm2, dm3, dm4) = (
            world.monitor_order()[0],
            world.monitor_order()[1],
            world.monitor_order()[2],
            world.monitor_order()[3],
        );
        let dw1 = world.ensure_workspace_on_monitor(&n1, dm1);
        let dw2 = world.ensure_workspace_on_monitor(&n2, dm2);
        let dw3 = world.ensure_workspace_on_monitor(&n3, dm3);
        let dw4 = world.ensure_workspace_on_monitor(&n4, dm4);
        let df = world.ensure_workspace_on_monitor(&nf, dm4);
        // Ensure dm4 holds only `df` (visible) and `dm2` holds `dw2` (focused).
        world.reparent_workspace(df, dm4);
        world.reparent_workspace(dw4, dm1);
        world.reparent_workspace(dw3, dm3);
        world.reparent_workspace(dw2, dm2);
        world.reparent_workspace(dw1, dm1);
        assert!(world.focus_workspace(df));
        assert!(world.focus_workspace(dw2));
        let dm4_extras: Vec<WorkspaceKey> = world.monitors()[dm4]
            .workspaces
            .iter()
            .copied()
            .filter(|&w| w != df)
            .collect();
        for ex in dm4_extras {
            world.reparent_workspace(ex, dm1);
        }
        assert_eq!(world.monitors()[dm4].workspaces, vec![df]);
        assert_eq!(world.monitors()[dm4].visible_workspace, df);

        // Unplug m2: dw2 drains invisibly onto dm1 while still focused; df must move to dm3
        // and get_stub_workspace(dm4) must NOT steal dw2 onto dm4.
        world.sync_monitors(vec![
            test_monitor("m1", 0, 1000, 600, CoordSpace::Logical, 1.0, 0),
            test_monitor("m3", 2000, 1000, 600, CoordSpace::Logical, 1.0, 0),
            test_monitor("m4", 3000, 1000, 600, CoordSpace::Logical, 1.0, 0),
        ]);
        assert_eq!(world.workspaces()[df].monitor, dm3);
        assert_eq!(world.workspaces()[dw2].monitor, dm1);
        assert_eq!(world.global_focus().workspace, dw1);
        world.assert_invariants(true, true);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn primary_gets_workspace_1_and_all_blank_workspaces_on_startup_and_bootstrap_handoff() {
        let ws = |s: &str| LogicalWorkspaceName::parse(s).unwrap_or_else(|_| unreachable!());
        let persistent: Vec<LogicalWorkspaceName> =
            ["1", "2", "3", "4", "5", "6", "7", "8", "9", "A", "B"]
                .into_iter()
                .map(ws)
                .collect();
        let make_mon = |id: &str, x: i32, w: i32, h: i32, primary: bool| MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary: primary,
            rect: Rect::new(x, 0, w, h),
            work_area: Rect::new(x, 0, w, h),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };

        // 1. 3 monitors with primary in the middle: preserves monitor_order, primary gets 1 + 4..B.
        let world = WorldState::new(
            vec![
                make_mon("sec-a", 0, 1440, 2560, false),
                make_mon("pri", 1440, 3440, 1440, true),
                make_mon("sec-b", 4880, 1920, 1080, false),
            ],
            CoreSettings {
                persistent_workspaces: persistent.clone(),
                ..CoreSettings::default()
            },
        );
        let (sa, pri, sb) = (
            world.monitor_order()[0],
            world.monitor_order()[1],
            world.monitor_order()[2],
        );
        assert_eq!(world.monitors()[sa].info.id, "sec-a");
        assert_eq!(world.monitors()[pri].info.id, "pri");
        assert_eq!(world.monitors()[sb].info.id, "sec-b");
        assert_eq!(
            world.workspaces()[world.monitors()[pri].visible_workspace].name,
            ws("1")
        );
        assert_eq!(
            world.workspaces()[world.monitors()[sa].visible_workspace].name,
            ws("2")
        );
        assert_eq!(
            world.workspaces()[world.monitors()[sb].visible_workspace].name,
            ws("3")
        );
        assert_eq!(
            world.global_focus().workspace,
            world.monitors()[pri].visible_workspace
        );
        for extra in ["4", "5", "6", "7", "8", "9", "A", "B"] {
            let wk = world
                .workspace_by_name()
                .get(&ws(extra))
                .copied()
                .unwrap_or_else(|| unreachable!());
            assert_eq!(
                world.workspaces()[wk].monitor,
                pri,
                "blank ws {extra} should be on pri"
            );
        }
        world.assert_invariants(true, true);

        // 2. Wayland bootstrap handoff: [bootstrap] -> [DP-2 (sec), DP-3 (pri)].
        let mut boot = WorldState::new(
            vec![make_mon("wayland-bootstrap-0", 0, 1920, 1080, true)],
            CoreSettings {
                persistent_workspaces: persistent,
                ..CoreSettings::default()
            },
        );
        boot.sync_monitors(vec![
            make_mon("DP-2", 3440, 1440, 2560, false),
            make_mon("DP-3", 0, 3440, 1440, true),
        ]);
        let (dp2, dp3) = (boot.monitor_order()[0], boot.monitor_order()[1]);
        assert_eq!(boot.monitors()[dp2].info.id, "DP-2");
        assert_eq!(boot.monitors()[dp3].info.id, "DP-3");
        assert_eq!(
            boot.workspaces()[boot.monitors()[dp3].visible_workspace].name,
            ws("1")
        );
        assert_eq!(
            boot.workspaces()[boot.monitors()[dp2].visible_workspace].name,
            ws("2")
        );
        assert_eq!(
            boot.global_focus().workspace,
            boot.monitors()[dp3].visible_workspace
        );
        for extra in ["3", "4", "5", "6", "7", "8", "9", "A", "B"] {
            let wk = boot
                .workspace_by_name()
                .get(&ws(extra))
                .copied()
                .unwrap_or_else(|| unreachable!());
            assert_eq!(
                boot.workspaces()[wk].monitor,
                dp3,
                "blank ws {extra} should be on DP-3"
            );
        }
        assert!(!boot.workspace_by_name().contains_key(&ws("10")));
        boot.assert_invariants(true, true);
    }

    #[test]
    fn force_assigned_persistent_gets_target_orientation_and_reload_places_new_persistent_on_primary()
     {
        let ws = |s: &str| LogicalWorkspaceName::parse(s).unwrap_or_else(|_| unreachable!());
        let mut force_assigned = std::collections::BTreeMap::new();
        force_assigned.insert(ws("ops"), 0);
        let mut world = WorldState::new(
            vec![
                MonitorInfo {
                    id: "portrait-sec".to_owned(),
                    name: "portrait-sec".to_owned(),
                    is_primary: false,
                    rect: Rect::new(0, 0, 1080, 1920),
                    work_area: Rect::new(0, 0, 1080, 1920),
                    coord_space: CoordSpace::Logical,
                    scale_factor: 1.0,
                    tiling_height_inset: 0,
                    appkit_screen_index: None,
                },
                MonitorInfo {
                    id: "landscape-pri".to_owned(),
                    name: "landscape-pri".to_owned(),
                    is_primary: true,
                    rect: Rect::new(1080, 0, 2560, 1440),
                    work_area: Rect::new(1080, 0, 2560, 1440),
                    coord_space: CoordSpace::Logical,
                    scale_factor: 1.0,
                    tiling_height_inset: 0,
                    appkit_screen_index: None,
                },
            ],
            CoreSettings {
                default_root_orientation: DefaultRootOrientation::Auto,
                persistent_workspaces: vec![ws("ops")],
                force_assigned_workspaces: force_assigned,
                ..CoreSettings::default()
            },
        );
        let (sec, pri) = (world.monitor_order()[0], world.monitor_order()[1]);
        let ops = world
            .workspace_by_name()
            .get(&ws("ops"))
            .copied()
            .unwrap_or_else(|| unreachable!());
        assert_eq!(world.workspaces()[ops].monitor, sec);
        assert_eq!(
            world.containers()[world.workspaces()[ops].root_tiling()].orientation,
            Orientation::Vertical
        );

        // Reload while focused on secondary: newly added persistent workspace lands on primary.
        assert!(world.focus_workspace(ops));
        world.settings.persistent_workspaces.push(ws("newp"));
        world.gc_and_sync_workspaces();
        let newp = world
            .workspace_by_name()
            .get(&ws("newp"))
            .copied()
            .unwrap_or_else(|| unreachable!());
        assert_eq!(world.workspaces()[newp].monitor, pri);
        assert_eq!(world.workspaces()[ops].monitor, sec);
        world.assert_invariants(true, true);
    }

    #[test]
    fn bootstrap_handoff_with_forced_secondary_and_startup_forced_edge_cases() {
        let ws = |s: &str| LogicalWorkspaceName::parse(s).unwrap_or_else(|_| unreachable!());
        let make_mon = |id: &str, x: i32, primary: bool| MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary: primary,
            rect: Rect::new(x, 0, 1920, 1080),
            work_area: Rect::new(x, 0, 1920, 1080),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };
        let persistent: Vec<LogicalWorkspaceName> =
            ["1", "2", "3", "4", "5"].into_iter().map(ws).collect();

        // Bootstrap handoff with "F" forced to DP-2 (idx 0): DP-2 must still swap placeholder to "2".
        let mut force_f = std::collections::BTreeMap::new();
        force_f.insert(ws("F"), 0);
        let mut boot = WorldState::new(
            vec![make_mon("wayland-bootstrap-0", 0, true)],
            CoreSettings {
                persistent_workspaces: persistent.clone(),
                force_assigned_workspaces: force_f,
                ..CoreSettings::default()
            },
        );
        boot.sync_monitors(vec![
            make_mon("DP-2", 0, false),
            make_mon("DP-3", 1920, true),
        ]);
        let (dp2, dp3) = (boot.monitor_order()[0], boot.monitor_order()[1]);
        assert_eq!(
            boot.workspaces()[boot.monitors()[dp2].visible_workspace].name,
            ws("2")
        );
        assert_eq!(
            boot.workspaces()[boot.monitors()[dp3].visible_workspace].name,
            ws("1")
        );
        assert!(!boot.workspace_by_name().contains_key(&ws("6")));
        boot.assert_invariants(true, true);

        // "1" pinned to secondary (idx 0): sec gets "1", pri gets "2" + blank "3".."5".
        let mut force_one = std::collections::BTreeMap::new();
        force_one.insert(ws("1"), 0);
        let w_one = WorldState::new(
            vec![make_mon("sec", 0, false), make_mon("pri", 1920, true)],
            CoreSettings {
                persistent_workspaces: persistent.clone(),
                force_assigned_workspaces: force_one,
                ..CoreSettings::default()
            },
        );
        let (sec, pri) = (w_one.monitor_order()[0], w_one.monitor_order()[1]);
        assert_eq!(
            w_one.workspaces()[w_one.monitors()[sec].visible_workspace].name,
            ws("1")
        );
        assert_eq!(
            w_one.workspaces()[w_one.monitors()[pri].visible_workspace].name,
            ws("2")
        );
        assert_eq!(w_one.monitors()[sec].workspaces.len(), 1);
        w_one.assert_invariants(true, true);

        // Out-of-range forced index 5 resolves to primary: no spurious "3" created.
        let mut force_oor = std::collections::BTreeMap::new();
        force_oor.insert(ws("1"), 5);
        let w_oor = WorldState::new(
            vec![make_mon("pri", 0, true), make_mon("sec", 1920, false)],
            CoreSettings {
                persistent_workspaces: vec![ws("1"), ws("2")],
                force_assigned_workspaces: force_oor,
                ..CoreSettings::default()
            },
        );
        assert_eq!(w_oor.workspace_by_name().len(), 2);
        assert!(w_oor.workspace_by_name().contains_key(&ws("1")));
        assert!(w_oor.workspace_by_name().contains_key(&ws("2")));
        w_oor.assert_invariants(true, true);

        // Duplicate is_primary=true picks first primary; zero monitors synthesizes virtual primary.
        let dup = WorldState::new(
            vec![make_mon("p1", 0, true), make_mon("p2", 1920, true)],
            CoreSettings {
                persistent_workspaces: persistent,
                ..CoreSettings::default()
            },
        );
        let (p1, p2) = (dup.monitor_order()[0], dup.monitor_order()[1]);
        assert_eq!(
            dup.workspaces()[dup.monitors()[p1].visible_workspace].name,
            ws("1")
        );
        assert_eq!(
            dup.workspaces()[dup.monitors()[p2].visible_workspace].name,
            ws("2")
        );
        dup.assert_invariants(true, true);

        let zero = WorldState::new(Vec::new(), CoreSettings::default());
        assert_eq!(zero.monitor_order().len(), 1);
        zero.assert_invariants(true, true);
    }

    #[test]
    fn new_window_workspace_follows_frame_monitor_and_prefers_focused_on_overlap() {
        let make_mon = |id: &str, x: i32, w: i32, h: i32, primary: bool| MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary: primary,
            rect: Rect::new(x, 0, w, h),
            work_area: Rect::new(x, 0, w, h),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };
        let world = WorldState::new(
            vec![
                make_mon("DP-2", 0, 1440, 2560, false),
                make_mon("DP-3", 1440, 3440, 1440, true),
            ],
            CoreSettings::default(),
        );
        let (dp2, dp3) = (world.monitor_order()[0], world.monitor_order()[1]);
        let ws_dp2 = world.monitors()[dp2].visible_workspace;
        let ws_dp3 = world.monitors()[dp3].visible_workspace;
        assert_eq!(world.global_focus().workspace, ws_dp3);

        // Positive frame centered on unfocused DP-2 lands on DP-2's visible workspace.
        assert_eq!(
            world.workspace_for_new_window(Rect::new(100, 200, 800, 600)),
            ws_dp2
        );
        // Negative-width/height or extreme i32 frames fall back cleanly without panicking.
        assert_eq!(
            world.workspace_for_new_window(Rect::new(100, 100, -50, 600)),
            ws_dp3
        );
        assert_eq!(
            world.workspace_for_new_window(Rect::new(i32::MAX, i32::MIN, 800, 600)),
            ws_dp3
        );
        // Zero/degenerate or off-screen frame falls back to global_focus.workspace (DP-3).
        assert_eq!(
            world.workspace_for_new_window(Rect::new(0, 0, 0, 0)),
            ws_dp3
        );
        assert_eq!(
            world.workspace_for_new_window(Rect::new(9000, 9000, 800, 600)),
            ws_dp3
        );
        // Negative-coordinate monitor hits cleanly.
        let neg = WorldState::new(
            vec![
                make_mon("left", -1920, 1920, 1080, false),
                make_mon("main", 0, 1920, 1080, true),
            ],
            CoreSettings::default(),
        );
        let left_ws = neg.monitors()[neg.monitor_order()[0]].visible_workspace;
        assert_eq!(
            neg.workspace_for_new_window(Rect::new(-1600, 100, 800, 600)),
            left_ws
        );
        neg.assert_invariants(true, true);

        // Overlapping/mirrored monitors prefer the currently focused monitor.
        let overlap = WorldState::new(
            vec![
                make_mon("m0", 0, 1920, 1080, false),
                make_mon("m1", 0, 1920, 1080, true),
            ],
            CoreSettings::default(),
        );
        let m1_ws = overlap.monitors()[overlap.monitor_order()[1]].visible_workspace;
        assert_eq!(overlap.global_focus().workspace, m1_ws);
        assert_eq!(
            overlap.workspace_for_new_window(Rect::new(100, 100, 800, 600)),
            m1_ws
        );
        overlap.assert_invariants(true, true);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn empty_workspace_auto_orientation_tracks_monitor_handoff_move_and_rotation() {
        let ws = |s: &str| LogicalWorkspaceName::parse(s).unwrap_or_else(|_| unreachable!());
        let make_mon = |id: &str, x: i32, w: i32, h: i32, primary: bool| MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary: primary,
            rect: Rect::new(x, 0, w, h),
            work_area: Rect::new(x, 0, w, h),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };
        let persistent: Vec<LogicalWorkspaceName> =
            ["1", "2", "3", "4"].into_iter().map(ws).collect();

        // Wayland bootstrap (landscape) -> [DP-2 (portrait, sec), DP-3 (landscape, pri)].
        let mut world = WorldState::new(
            vec![make_mon("wayland-bootstrap-0", 0, 1920, 1080, true)],
            CoreSettings {
                default_root_orientation: DefaultRootOrientation::Auto,
                persistent_workspaces: persistent,
                ..CoreSettings::default()
            },
        );
        world.sync_monitors(vec![
            make_mon("DP-2", 0, 1440, 2560, false),
            make_mon("DP-3", 1440, 3440, 1440, true),
        ]);
        let (dp2, dp3) = (world.monitor_order()[0], world.monitor_order()[1]);
        let ws1 = world.monitors()[dp3].visible_workspace;
        let ws2 = world.monitors()[dp2].visible_workspace;
        let ws3 = world
            .workspace_by_name()
            .get(&ws("3"))
            .copied()
            .unwrap_or_else(|| unreachable!());
        assert_eq!(world.workspaces()[ws1].name, ws("1"));
        assert_eq!(world.workspaces()[ws2].name, ws("2"));
        assert_eq!(
            world.containers()[world.workspaces()[ws1].root_tiling()].orientation,
            Orientation::Horizontal
        );
        assert_eq!(
            world.containers()[world.workspaces()[ws2].root_tiling()].orientation,
            Orientation::Vertical
        );

        // Moving empty ws3 from landscape DP-3 to portrait DP-2 flips it to Vertical.
        world.reparent_workspace(ws3, dp2);
        assert_eq!(
            world.containers()[world.workspaces()[ws3].root_tiling()].orientation,
            Orientation::Vertical
        );

        // Explicit user layout override on empty ws2 survives unrelated sync_monitors when
        // DP-2's aspect ratio does not change, AND survives reparent/adopt onto another portrait monitor.
        assert!(world.focus_workspace(ws2));
        assert_eq!(
            world.cmd_layout_on(ws2, None, true, &[LayoutToggleTarget::HTiles]),
            Ok(true)
        );
        world.sync_monitors(vec![
            make_mon("DP-2", 0, 1440, 2560, false),
            make_mon("DP-3", 1440, 3440, 1400, true),
        ]);
        assert_eq!(
            world.containers()[world.workspaces()[ws2].root_tiling()].orientation,
            Orientation::Horizontal
        );
        let ws4 = world
            .workspace_by_name()
            .get(&ws("4"))
            .copied()
            .unwrap_or_else(|| unreachable!());
        assert_eq!(
            world.cmd_layout_on(ws4, None, true, &[LayoutToggleTarget::VTiles]),
            Ok(true)
        );
        world.reparent_workspace(ws4, dp2);
        assert!(world.focus_workspace(ws2));
        world.sync_monitors(vec![
            make_mon("DP-2-new", 0, 1440, 2560, false),
            make_mon("DP-3", 1440, 3440, 1400, true),
        ]);
        assert_eq!(
            world.containers()[world.workspaces()[ws2].root_tiling()].orientation,
            Orientation::Horizontal
        );

        // Actually rotating DP-2 to landscape flips empty ws3 from Vertical to Horizontal.
        world.sync_monitors(vec![
            make_mon("DP-2", 0, 2560, 1440, false),
            make_mon("DP-3", 2560, 3440, 1400, true),
        ]);
        assert_eq!(
            world.containers()[world.workspaces()[ws3].root_tiling()].orientation,
            Orientation::Horizontal
        );

        // Unplugging portrait DP-2 drains into landscape DP-3; rotating DP-3 to portrait flips it.
        world.sync_monitors(vec![
            make_mon("DP-2", 0, 1440, 2560, false),
            make_mon("DP-3", 1440, 3440, 1400, true),
        ]);
        assert_eq!(
            world.containers()[world.workspaces()[ws3].root_tiling()].orientation,
            Orientation::Vertical
        );
        world.sync_monitors(vec![make_mon("DP-3", 0, 3440, 1440, true)]);
        assert_eq!(
            world.containers()[world.workspaces()[ws3].root_tiling()].orientation,
            Orientation::Horizontal
        );

        // Non-empty workspace keeps its orientation when moved to a differently oriented monitor.
        let root1 = world.workspaces()[ws1].root_tiling();
        let _w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root1 },
            true,
        );
        let orig_orient = world.containers()[root1].orientation;
        world.sync_monitors(vec![make_mon("DP-3", 0, 1440, 2560, true)]);
        assert_eq!(
            world.containers()[world.workspaces()[ws1].root_tiling()].orientation,
            orig_orient
        );
        world.assert_invariants(true, true);
    }

    #[test]
    fn sync_empty_workspaces_auto_orientation_updates_only_empty_roots() {
        let ws = |s: &str| LogicalWorkspaceName::parse(s).unwrap_or_else(|_| unreachable!());
        let portrait = MonitorInfo {
            id: "DP-2".to_owned(),
            name: "DP-2".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1440, 2560),
            work_area: Rect::new(0, 0, 1440, 2560),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };
        let mut world = WorldState::new(
            vec![portrait],
            CoreSettings {
                default_root_orientation: DefaultRootOrientation::Horizontal,
                persistent_workspaces: vec![ws("1"), ws("2")],
                ..CoreSettings::default()
            },
        );
        let ws1 = world
            .workspace_by_name()
            .get(&ws("1"))
            .copied()
            .unwrap_or_else(|| unreachable!());
        let ws2 = world
            .workspace_by_name()
            .get(&ws("2"))
            .copied()
            .unwrap_or_else(|| unreachable!());
        let root1 = world.workspaces()[ws1].root_tiling();
        let _w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root1 },
            true,
        );
        world.settings.default_root_orientation = DefaultRootOrientation::Auto;
        world.sync_empty_workspaces_auto_orientation();
        assert_eq!(
            world.containers()[world.workspaces()[ws1].root_tiling()].orientation,
            Orientation::Horizontal
        );
        assert_eq!(
            world.containers()[world.workspaces()[ws2].root_tiling()].orientation,
            Orientation::Vertical
        );
        world.assert_invariants(true, true);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn auto_accordion_uses_subtile_aspect_ratio_without_rotating_root_or_breaking_i7() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "DP-3",
                0,
                3440,
                1440,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings::default(),
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        // 3 windows: join W1+W2 vertically into left column (1720x1440, wider than tall).
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let _w2 = must_insert(
            &mut world,
            2,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let _w3 = must_insert(
            &mut world,
            3,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        assert!(world.focus_window(w1, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        let (left_col, _) = world
            .nearest_alive_tiling_parent(TilingChild::Window(w1))
            .unwrap_or_else(|| unreachable!());
        assert_ne!(left_col, root);
        assert_eq!(
            world.containers()[root].orientation,
            Orientation::Horizontal
        );
        assert_eq!(
            world.containers()[left_col].orientation,
            Orientation::Vertical
        );

        // Auto accordion sees 1720x1440 (width >= height) -> HAccordion, root stays Horizontal!
        assert_eq!(world.cmd_layout(&[LayoutToggleTarget::Accordion]), Ok(true));
        assert_eq!(world.containers()[left_col].layout, LayoutKind::Accordion);
        assert_eq!(
            world.containers()[left_col].orientation,
            Orientation::Horizontal
        );
        assert_eq!(
            world.containers()[root].orientation,
            Orientation::Horizontal
        );
        world.assert_invariants(true, true);

        // Exiting back to Tiles restores I7 opposite orientation (Vertical) automatically.
        assert_eq!(world.cmd_layout(&[LayoutToggleTarget::Tiles]), Ok(true));
        assert_eq!(world.containers()[left_col].layout, LayoutKind::Tiles);
        assert_eq!(
            world.containers()[left_col].orientation,
            Orientation::Vertical
        );
        assert_eq!(
            world.containers()[root].orientation,
            Orientation::Horizontal
        );
        world.assert_invariants(true, true);

        // Explicit Horizontal/Vertical/Inherit modes are honored.
        for (setting, expected) in [
            (DefaultAccordionOrientation::Vertical, Orientation::Vertical),
            (
                DefaultAccordionOrientation::Horizontal,
                Orientation::Horizontal,
            ),
        ] {
            let mut copy = world.clone();
            copy.settings.default_accordion_orientation = setting;
            assert_eq!(copy.cmd_layout(&[LayoutToggleTarget::Accordion]), Ok(true));
            assert_eq!(copy.containers()[left_col].orientation, expected);
            assert_eq!(copy.containers()[root].orientation, Orientation::Horizontal);
            copy.assert_invariants(true, true);
        }
        let mut inherit_copy = world.clone();
        inherit_copy.settings.default_accordion_orientation = DefaultAccordionOrientation::Inherit;
        assert_eq!(
            inherit_copy.cmd_layout(&[LayoutToggleTarget::Accordion]),
            Ok(true)
        );
        assert_eq!(
            inherit_copy.containers()[left_col].orientation,
            Orientation::Vertical
        );
        inherit_copy.assert_invariants(true, true);

        // [Accordion, Horizontal, Vertical] enters via Auto (Horizontal) then cycles without rotating root.
        let mut cycle = world.clone();
        let cycle_seq = [
            LayoutToggleTarget::Accordion,
            LayoutToggleTarget::Horizontal,
            LayoutToggleTarget::Vertical,
        ];
        assert_eq!(cycle.cmd_layout(&cycle_seq), Ok(true));
        assert_eq!(cycle.containers()[left_col].layout, LayoutKind::Accordion);
        assert_eq!(
            cycle.containers()[left_col].orientation,
            Orientation::Horizontal
        );
        assert_eq!(cycle.cmd_layout(&cycle_seq), Ok(true));
        assert_eq!(
            cycle.containers()[left_col].orientation,
            Orientation::Vertical
        );
        assert_eq!(
            cycle.containers()[root].orientation,
            Orientation::Horizontal
        );
        cycle.assert_invariants(true, true);

        // Narrow sub-tile (960x1080) on landscape monitor (1920x1080) resolves to Vertical via [Accordion],
        // proving last_virtual_rect takes precedence over monitor work_area.
        let mut narrow = WorldState::new(
            vec![
                test_monitor("land", 0, 1920, 1080, CoordSpace::Logical, 1.0, 0),
                test_monitor("port", 1920, 1080, 1920, CoordSpace::Logical, 1.0, 0),
            ],
            CoreSettings::default(),
        );
        let ws_land = narrow.monitors()[narrow.monitor_order()[0]].visible_workspace;
        let ws_port = narrow.monitors()[narrow.monitor_order()[1]].visible_workspace;
        let r_land = narrow.workspaces()[ws_land].root_tiling();
        let n1 = must_insert(
            &mut narrow,
            10,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: r_land },
            true,
        );
        let _n2 = must_insert(
            &mut narrow,
            11,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: r_land },
            true,
        );
        let _n3 = must_insert(
            &mut narrow,
            12,
            Rect::new(0, 0, 800, 600),
            WindowPlacement::Tiling { parent: r_land },
            true,
        );
        assert!(narrow.focus_window(n1, false));
        assert_eq!(narrow.cmd_join_with(CardinalDirection::Right), Ok(true));
        let (narrow_col, _) = narrow
            .nearest_alive_tiling_parent(TilingChild::Window(n1))
            .unwrap_or_else(|| unreachable!());
        assert_eq!(
            narrow.cmd_layout_on(ws_port, Some(n1), false, &[LayoutToggleTarget::Accordion]),
            Ok(true)
        );
        assert_eq!(
            narrow.containers()[narrow_col].orientation,
            Orientation::Vertical
        );
        assert_eq!(
            narrow.containers()[r_land].orientation,
            Orientation::Horizontal
        );
        // Cross-workspace cmd_layout_on uses subject's resolved workspace for [HAccordion, VAccordion].
        let mut cross = WorldState::new(
            vec![
                test_monitor("land", 0, 1920, 1080, CoordSpace::Logical, 1.0, 0),
                test_monitor("port", 1920, 1080, 1920, CoordSpace::Logical, 1.0, 0),
            ],
            CoreSettings::default(),
        );
        let c_land = cross.monitors()[cross.monitor_order()[0]].visible_workspace;
        let c_port = cross.monitors()[cross.monitor_order()[1]].visible_workspace;
        let port_root = cross.workspaces()[c_port].root_tiling();
        let p1 = must_insert(
            &mut cross,
            20,
            Rect::new(1920, 0, 500, 500),
            WindowPlacement::Tiling { parent: port_root },
            false,
        );
        let _p2 = must_insert(
            &mut cross,
            21,
            Rect::new(1920, 0, 500, 500),
            WindowPlacement::Tiling { parent: port_root },
            false,
        );
        let _p3 = must_insert(
            &mut cross,
            22,
            Rect::new(1920, 0, 500, 500),
            WindowPlacement::Tiling { parent: port_root },
            false,
        );
        assert!(cross.focus_window(p1, false));
        assert_eq!(cross.cmd_join_with(CardinalDirection::Down), Ok(true));
        let (wide_row, _) = cross
            .nearest_alive_tiling_parent(TilingChild::Window(p1))
            .unwrap_or_else(|| unreachable!());
        assert_eq!(
            cross.cmd_layout_on(
                c_land,
                Some(p1),
                false,
                &[
                    LayoutToggleTarget::VAccordion,
                    LayoutToggleTarget::HAccordion
                ],
            ),
            Ok(true)
        );
        // wide_row on portrait monitor is 1080x960 (width > height) -> Horizontal.
        assert_eq!(
            cross.containers()[wide_row].orientation,
            Orientation::Horizontal
        );
        assert_eq!(
            cross.containers()[port_root].orientation,
            Orientation::Vertical
        );
        cross.assert_invariants(true, true);
        narrow.assert_invariants(true, true);
    }

    #[test]
    fn rotating_tiles_inside_nested_accordion_stops_at_accordion_without_rotating_root() {
        let mut world = WorldState::new(
            vec![test_monitor(
                "m1",
                0,
                1920,
                1080,
                CoordSpace::Logical,
                1.0,
                0,
            )],
            CoreSettings {
                flatten_containers: false,
                opposite_orientation: true,
                ..CoreSettings::default()
            },
        );
        let ws = world.global_focus().workspace;
        let root = world.workspaces()[ws].root_tiling();
        let w1 = must_insert(
            &mut world,
            1,
            Rect::new(0, 0, 400, 400),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w2 = must_insert(
            &mut world,
            2,
            Rect::new(0, 0, 400, 400),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let w3 = must_insert(
            &mut world,
            3,
            Rect::new(0, 0, 400, 400),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        let _w4 = must_insert(
            &mut world,
            4,
            Rect::new(0, 0, 400, 400),
            WindowPlacement::Tiling { parent: root },
            true,
        );
        assert!(world.focus_window(w1, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Right), Ok(true));
        assert!(world.focus_window(w3, false));
        assert_eq!(world.cmd_join_with(CardinalDirection::Left), Ok(true));
        let (acc, _) = world
            .nearest_alive_tiling_parent(TilingChild::Window(w1))
            .unwrap_or_else(|| unreachable!());
        assert_eq!(
            world.cmd_layout_on(ws, Some(w1), false, &[LayoutToggleTarget::VAccordion]),
            Ok(true)
        );
        // Nest [w1, w2] inside `acc` via split so we have root(H,Tiles) -> acc(V,Acc) -> sub(H,Tiles).
        assert!(world.focus_window(w1, false));
        assert_eq!(world.cmd_split(SplitOrientation::Horizontal), Ok(true));
        let (sub, _) = world
            .nearest_alive_tiling_parent(TilingChild::Window(w1))
            .unwrap_or_else(|| unreachable!());
        assert!(world.focus_window(w2, false));
        assert_eq!(world.cmd_move(CardinalDirection::Left), Ok(true));
        assert_eq!(
            world.containers()[root].orientation,
            Orientation::Horizontal
        );
        assert_eq!(world.containers()[acc].layout, LayoutKind::Accordion);
        assert_eq!(world.containers()[acc].orientation, Orientation::Vertical);
        assert_eq!(world.containers()[sub].layout, LayoutKind::Tiles);
        assert_eq!(world.containers()[sub].orientation, Orientation::Horizontal);

        // Rotating `sub` to Vertical flips `acc` to Horizontal and stops before `root`!
        assert_eq!(
            world.cmd_layout_on(ws, Some(w1), false, &[LayoutToggleTarget::Vertical]),
            Ok(true)
        );
        assert_eq!(world.containers()[sub].orientation, Orientation::Vertical);
        assert_eq!(world.containers()[acc].orientation, Orientation::Horizontal);
        assert_eq!(
            world.containers()[root].orientation,
            Orientation::Horizontal
        );
        world.assert_invariants(true, true);
    }
}
