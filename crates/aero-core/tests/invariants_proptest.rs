#![forbid(unsafe_code)]

//! L1 `proptest` state-machine invariant tests (`TDD.md §12.1`, `AGENTS.md §2.2`).
//!
//! Exercises random multi-step command, lifecycle, tombstone, resize, fullscreen, lock-freeze,
//! and multi-DPI/zero-display topology sequences while asserting `WorldState::assert_invariants`
//! (`I1`–`I10`), exact zero-overlap virtual pixel partitioning, weight conservation, and determinism.

use std::collections::{BTreeMap, BTreeSet};

use aero_cli_args::LogicalWorkspaceName;
use aero_core::{
    CardinalDirection, CoreSettings, DragSide, FocusBoundaries, FocusBoundariesAction,
    FocusOptions, FocusTarget, GapConfig, LayoutKind, LayoutToggleTarget, MIN_WEIGHT,
    MonitorTarget, NewWindowSpec, Orientation, ResizeDimension, ResizeMode, RestorePlacement,
    SplitOrientation, TilingChild, ToggleMode, WindowKey, WindowLifeStatus, WindowPlacement,
    WorldState, allocate_proportional_spans, apply_water_filling_resize, split_inner_gap_for_index,
};
use aero_platform::{CoordSpace, MonitorInfo, PlatformWindowHandle, Rect, SimClock};
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    InsertTiling,
    InsertFloating { x: i32, y: i32, w: i32, h: i32 },
    InsertMinimized,
    InsertPopup,
    InsertNativeFullscreen,
    InsertNativeHiddenApp,
    DisappearWindow(usize),
    TryRestoreCache,
    UnlockPrune,
    RemapHandle(usize),
    ToggleInvisibleTombstone(usize),
    MarkPendingClose(usize),
    AdvanceClockAndExpire(u64),
    FocusDir(u8, bool, u8),
    FocusDfs(bool, bool),
    Move(u8),
    Swap(u8),
    Layout(u8),
    Split(u8),
    JoinWith(u8),
    FlattenWorkspace,
    BalanceSizes,
    Resize { dim: u8, mode: u8, amount: i32 },
    DragResize { side_after: bool, px_delta: i32 },
    Fullscreen { mode: u8, no_outer_gaps: bool },
    SwitchWorkspace(u8),
    WorkspaceBackAndForth,
    SummonWorkspace(u8),
    MoveNodeToWorkspace { ws_idx: u8, follow: bool },
    MoveWorkspaceToMonitor(u8),
    FocusMonitor(u8),
    SyncMonitors(u8),
    SetLockFrozen(bool),
    SetNormalizationFlags { flatten: bool, opposite: bool },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => Just(Op::InsertTiling),
        2 => (-500i32..1600, -500i32..900, 100i32..600, 100i32..500)
            .prop_map(|(x, y, w, h)| Op::InsertFloating { x, y, w, h }),
        1 => Just(Op::InsertMinimized),
        1 => Just(Op::InsertPopup),
        1 => Just(Op::InsertNativeFullscreen),
        1 => Just(Op::InsertNativeHiddenApp),
        2 => (0usize..16).prop_map(Op::DisappearWindow),
        1 => Just(Op::TryRestoreCache),
        1 => Just(Op::UnlockPrune),
        1 => (0usize..16).prop_map(Op::RemapHandle),
        2 => (0usize..16).prop_map(Op::ToggleInvisibleTombstone),
        2 => (0usize..16).prop_map(Op::MarkPendingClose),
        1 => (100u64..3_000).prop_map(Op::AdvanceClockAndExpire),
        3 => (0u8..4, any::<bool>(), 0u8..4).prop_map(|(d, ig, ba)| Op::FocusDir(d, ig, ba)),
        2 => (any::<bool>(), any::<bool>()).prop_map(|(fwd, ig)| Op::FocusDfs(fwd, ig)),
        3 => (0u8..4).prop_map(Op::Move),
        2 => (0u8..4).prop_map(Op::Swap),
        3 => (0u8..8).prop_map(Op::Layout),
        2 => (0u8..3).prop_map(Op::Split),
        3 => (0u8..4).prop_map(Op::JoinWith),
        1 => Just(Op::FlattenWorkspace),
        1 => Just(Op::BalanceSizes),
        3 => (0u8..4, 0u8..3, 1i32..5_000).prop_map(|(dim, mode, amount)| Op::Resize {
            dim,
            mode,
            amount,
        }),
        2 => (any::<bool>(), -2_000i32..2_000).prop_map(|(side_after, px_delta)| Op::DragResize {
            side_after,
            px_delta,
        }),
        2 => (0u8..3, any::<bool>()).prop_map(|(mode, no_outer_gaps)| Op::Fullscreen {
            mode,
            no_outer_gaps,
        }),
        2 => (1u8..5).prop_map(Op::SwitchWorkspace),
        1 => Just(Op::WorkspaceBackAndForth),
        1 => (1u8..5).prop_map(Op::SummonWorkspace),
        2 => (1u8..5, any::<bool>()).prop_map(|(ws_idx, follow)| Op::MoveNodeToWorkspace {
            ws_idx,
            follow,
        }),
        1 => (0u8..4).prop_map(Op::MoveWorkspaceToMonitor),
        1 => (0u8..4).prop_map(Op::FocusMonitor),
        1 => (0u8..4).prop_map(Op::SyncMonitors),
        1 => any::<bool>().prop_map(Op::SetLockFrozen),
        1 => (any::<bool>(), any::<bool>()).prop_map(|(flatten, opposite)| {
            Op::SetNormalizationFlags { flatten, opposite }
        }),
    ]
}

fn dir_from_u8(v: u8) -> CardinalDirection {
    match v % 4 {
        0 => CardinalDirection::Left,
        1 => CardinalDirection::Down,
        2 => CardinalDirection::Up,
        _ => CardinalDirection::Right,
    }
}

fn ws_name(idx: u8) -> LogicalWorkspaceName {
    LogicalWorkspaceName::parse(idx.max(1).to_string())
        .unwrap_or_else(|_| unreachable!("numeric workspace name is always valid"))
}

fn make_monitors(kind: u8) -> Vec<MonitorInfo> {
    match kind % 4 {
        0 => Vec::new(), // Zero-display blackout -> virtual fallback
        1 => vec![MonitorInfo {
            id: "primary".to_owned(),
            name: "Primary".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1440, 900),
            work_area: Rect::new(0, 25, 1440, 875),
            coord_space: CoordSpace::Logical,
            scale_factor: 2.0,
            appkit_screen_index: None,
            tiling_height_inset: 1,
        }],
        2 => vec![
            MonitorInfo {
                id: "left_neg".to_owned(),
                name: "LeftNeg".to_owned(),
                is_primary: false,
                rect: Rect::new(-1920, 0, 1920, 1080),
                work_area: Rect::new(-1920, 0, 1920, 1040),
                coord_space: CoordSpace::Physical,
                scale_factor: 1.0,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            },
            MonitorInfo {
                id: "primary".to_owned(),
                name: "Primary".to_owned(),
                is_primary: true,
                rect: Rect::new(0, 0, 2560, 1440),
                work_area: Rect::new(0, 0, 2560, 1400),
                coord_space: CoordSpace::Physical,
                scale_factor: 1.5,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            },
        ],
        _ => vec![
            // Vertically stacked monitors (tests negative Y coordinates & vertical monitor focus!).
            MonitorInfo {
                id: "top_mon".to_owned(),
                name: "Top".to_owned(),
                is_primary: false,
                rect: Rect::new(0, -1080, 1920, 1080),
                work_area: Rect::new(0, -1080, 1920, 1080),
                coord_space: CoordSpace::Logical,
                scale_factor: 2.0,
                appkit_screen_index: None,
                tiling_height_inset: 1,
            },
            MonitorInfo {
                id: "primary".to_owned(),
                name: "Primary".to_owned(),
                is_primary: true,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 0, 1920, 1040),
                coord_space: CoordSpace::Physical,
                scale_factor: 1.25,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            },
        ],
    }
}

fn nth_window(world: &WorldState, idx: usize) -> Option<WindowKey> {
    let mut keys: Vec<(u64, WindowKey)> =
        world.windows().iter().map(|(k, w)| (w.id.0, k)).collect();
    keys.sort_by_key(|&(id, _)| id);
    if keys.is_empty() {
        return None;
    }
    Some(keys[idx % keys.len()].1)
}

fn apply_op(
    world: &mut WorldState,
    clock: &SimClock,
    next_handle: &mut u64,
    last_disappeared_handle: &mut Option<PlatformWindowHandle>,
    op: &Op,
) {
    let now = clock.advance_ms(10);
    if apply_lifecycle_op(world, clock, now, next_handle, last_disappeared_handle, op) {
        return;
    }
    apply_command_op(world, op);
}

fn test_spec(
    handle: PlatformWindowHandle,
    tag: &str,
    rect: Rect,
    now: aero_platform::SimInstant,
) -> NewWindowSpec {
    NewWindowSpec {
        handle,
        pid: 100,
        process_start_time: 1,
        app_id: format!("org.test.{tag}"),
        app_name: tag.to_owned(),
        title: format!("{tag}{}", handle.0),
        initial_rect: rect,
        detected_at: now,
    }
}

fn apply_lifecycle_op(
    world: &mut WorldState,
    clock: &SimClock,
    now: aero_platform::SimInstant,
    next_handle: &mut u64,
    last_disappeared_handle: &mut Option<PlatformWindowHandle>,
    op: &Op,
) -> bool {
    if apply_insert_op(world, now, next_handle, op) {
        return true;
    }
    match *op {
        Op::DisappearWindow(idx) => {
            if let Some(wk) = nth_window(world, idx)
                && let Some(handle) = world.windows()[wk].platform_handle()
            {
                *last_disappeared_handle = Some(handle);
                let _ = world.on_window_disappeared(handle);
            }
        }
        Op::TryRestoreCache => {
            if let Some(handle) = *last_disappeared_handle {
                let _ = world.try_restore_from_closed_windows_cache(handle);
            }
        }
        Op::UnlockPrune => {
            let mut live: BTreeSet<PlatformWindowHandle> = world
                .windows()
                .values()
                .filter_map(aero_core::WindowNode::platform_handle)
                .collect();
            if let Some(h) = *last_disappeared_handle {
                live.insert(h);
            }
            world.unlock_and_prune_dead_tombstones(&live);
        }
        Op::RemapHandle(idx) => {
            if let Some(wk) = nth_window(world, idx)
                && let Some(old_h) = world.windows()[wk].platform_handle()
            {
                let new_h = PlatformWindowHandle(*next_handle);
                *next_handle += 1;
                let _ = world.remap_window_handle(old_h, new_h);
            }
        }
        Op::ToggleInvisibleTombstone(idx) => {
            if let Some(wk) = nth_window(world, idx) {
                let current = world.windows()[wk].life_status;
                if current != WindowLifeStatus::Dead {
                    let next = if current == WindowLifeStatus::Alive {
                        WindowLifeStatus::Invisible
                    } else {
                        WindowLifeStatus::Alive
                    };
                    world.set_window_life_status(wk, next);
                }
            }
        }
        Op::MarkPendingClose(idx) => {
            if let Some(wk) = nth_window(world, idx) {
                world.mark_pending_close(wk, now.plus_millis(1_500));
            }
        }
        Op::AdvanceClockAndExpire(ms) => {
            let later = clock.advance_ms(ms);
            world.expire_pending_transitions(later);
        }
        Op::SyncMonitors(kind) => {
            world.sync_monitors(make_monitors(kind));
        }
        Op::SetLockFrozen(frozen) => {
            world.set_lock_frozen(frozen);
        }
        Op::SetNormalizationFlags { flatten, opposite } => {
            world.settings.flatten_containers = flatten;
            world.settings.opposite_orientation = opposite;
        }
        _ => return false,
    }
    true
}

fn apply_insert_op(
    world: &mut WorldState,
    now: aero_platform::SimInstant,
    next_handle: &mut u64,
    op: &Op,
) -> bool {
    let ws = world.global_focus().workspace;
    let root = world.workspaces()[ws].root_tiling();
    match *op {
        Op::InsertTiling => {
            let h = PlatformWindowHandle(*next_handle);
            *next_handle += 1;
            let _ = world.insert_window(
                test_spec(h, "tile", Rect::new(0, 0, 400, 300), now),
                WindowPlacement::Tiling { parent: root },
                true,
            );
        }
        Op::InsertFloating { x, y, w, h } => {
            let handle = PlatformWindowHandle(*next_handle);
            *next_handle += 1;
            let _ = world.insert_window(
                test_spec(handle, "float", Rect::new(x, y, w, h), now),
                WindowPlacement::Floating { workspace: ws },
                true,
            );
        }
        Op::InsertMinimized => {
            let handle = PlatformWindowHandle(*next_handle);
            *next_handle += 1;
            let _ = world.insert_window(
                test_spec(handle, "min", Rect::new(0, 0, 300, 300), now),
                WindowPlacement::NativeMinimized {
                    restore_to: RestorePlacement::Tiling,
                },
                false,
            );
        }
        Op::InsertPopup => {
            let handle = PlatformWindowHandle(*next_handle);
            *next_handle += 1;
            let _ = world.insert_window(
                test_spec(handle, "pop", Rect::new(0, 0, 200, 200), now),
                WindowPlacement::Popup,
                false,
            );
        }
        Op::InsertNativeFullscreen => {
            let handle = PlatformWindowHandle(*next_handle);
            *next_handle += 1;
            let _ = world.insert_window(
                test_spec(handle, "nfs", Rect::new(0, 0, 1920, 1080), now),
                WindowPlacement::NativeFullscreen {
                    workspace: ws,
                    restore_to: RestorePlacement::Tiling,
                },
                false,
            );
        }
        Op::InsertNativeHiddenApp => {
            let handle = PlatformWindowHandle(*next_handle);
            *next_handle += 1;
            let _ = world.insert_window(
                test_spec(handle, "nhid", Rect::new(0, 0, 800, 600), now),
                WindowPlacement::NativeHiddenApp {
                    workspace: ws,
                    restore_to: RestorePlacement::Floating,
                },
                false,
            );
        }
        _ => return false,
    }
    true
}

fn apply_command_op(world: &mut WorldState, op: &Op) {
    match *op {
        Op::FocusDir(dir, ignore_floating, ba) => {
            let action = match ba % 4 {
                0 => FocusBoundariesAction::Stop,
                1 => FocusBoundariesAction::Fail,
                2 => FocusBoundariesAction::WrapAroundTheWorkspace,
                _ => FocusBoundariesAction::WrapAroundAllMonitors,
            };
            let boundaries = if ba % 4 == 3 {
                FocusBoundaries::AllMonitorsOuterFrame
            } else {
                FocusBoundaries::Workspace
            };
            let _ = world.cmd_focus(
                FocusTarget::Direction(dir_from_u8(dir)),
                FocusOptions {
                    boundaries,
                    boundaries_action: action,
                    ignore_floating,
                },
            );
        }
        Op::FocusDfs(forward, ignore_floating) => {
            let target = if forward {
                FocusTarget::DfsNext
            } else {
                FocusTarget::DfsPrev
            };
            let _ = world.cmd_focus(
                target,
                FocusOptions {
                    boundaries: FocusBoundaries::Workspace,
                    boundaries_action: FocusBoundariesAction::WrapAroundTheWorkspace,
                    ignore_floating,
                },
            );
        }
        Op::Move(dir) => {
            let _ = world.cmd_move(dir_from_u8(dir));
        }
        Op::Swap(dir) => {
            let _ = world.cmd_swap(dir_from_u8(dir));
        }
        _ => apply_layout_and_resize_op(world, op),
    }
}

fn apply_layout_and_resize_op(world: &mut WorldState, op: &Op) {
    match *op {
        Op::Layout(kind) => {
            use LayoutToggleTarget::{
                Accordion, Floating, HAccordion, Horizontal, Tiles, Tiling, VAccordion, Vertical,
            };
            let targets: &[LayoutToggleTarget] = match kind {
                0 => &[Tiles],
                1 => &[Accordion],
                2 => &[Horizontal],
                3 => &[Vertical],
                4 => &[Tiling],
                5 => &[Floating],
                6 => &[HAccordion, VAccordion],
                _ => &[VAccordion, HAccordion],
            };
            let _ = world.cmd_layout(targets);
        }
        Op::Split(kind) => {
            let split = match kind % 3 {
                0 => SplitOrientation::Horizontal,
                1 => SplitOrientation::Vertical,
                _ => SplitOrientation::Opposite,
            };
            let _ = world.cmd_split(split);
        }
        Op::JoinWith(dir) => {
            let _ = world.cmd_join_with(dir_from_u8(dir));
        }
        Op::FlattenWorkspace => {
            let ws = world.global_focus().workspace;
            let _ = world.cmd_flatten_workspace_tree(ws);
        }
        Op::BalanceSizes => {
            let ws = world.global_focus().workspace;
            world.cmd_balance_sizes(ws);
        }
        Op::Resize { dim, mode, amount } => {
            let dimension = match dim % 4 {
                0 => ResizeDimension::Width,
                1 => ResizeDimension::Height,
                2 => ResizeDimension::Smart,
                _ => ResizeDimension::SmartOpposite,
            };
            let resize_mode = match mode % 3 {
                0 => ResizeMode::Add(amount),
                1 => ResizeMode::Sub(amount),
                _ => ResizeMode::Set(amount),
            };
            let _ = world.cmd_resize(dimension, resize_mode);
        }
        Op::DragResize {
            side_after,
            px_delta,
        } => {
            if let Some(win) = world.global_focus().window {
                let side = if side_after {
                    DragSide::After
                } else {
                    DragSide::Before
                };
                for orient in [Orientation::Horizontal, Orientation::Vertical] {
                    let snaps = world.snapshot_drag_resize(win, orient);
                    for snap in snaps {
                        let _ = world.apply_drag_resize_snapshot(&snap, side, f64::from(px_delta));
                    }
                }
            }
        }
        Op::Fullscreen {
            mode,
            no_outer_gaps,
        } => {
            let toggle = match mode % 3 {
                0 => ToggleMode::On,
                1 => ToggleMode::Off,
                _ => ToggleMode::Toggle,
            };
            let _ = world.cmd_fullscreen(toggle, no_outer_gaps);
        }
        _ => apply_workspace_monitor_op(world, op),
    }
}

fn apply_workspace_monitor_op(world: &mut WorldState, op: &Op) {
    match *op {
        Op::SwitchWorkspace(idx) => {
            let _ = world.cmd_workspace(&ws_name(idx));
        }
        Op::WorkspaceBackAndForth => {
            let _ = world.cmd_workspace_back_and_forth();
        }
        Op::SummonWorkspace(idx) => {
            let _ = world.cmd_summon_workspace(&ws_name(idx));
        }
        Op::MoveNodeToWorkspace { ws_idx, follow } => {
            let _ = world.cmd_move_node_to_workspace(&ws_name(ws_idx), follow);
        }
        Op::MoveWorkspaceToMonitor(idx) => {
            let target = match idx % 4 {
                0 => MonitorTarget::Next { wrap: true },
                1 => MonitorTarget::Prev { wrap: true },
                2 => MonitorTarget::Direction {
                    dir: CardinalDirection::Right,
                    wrap: true,
                },
                _ => MonitorTarget::Index(0),
            };
            let _ = world.cmd_move_workspace_to_monitor(target);
        }
        Op::FocusMonitor(idx) => {
            let target = match idx % 4 {
                0 => MonitorTarget::Next { wrap: true },
                1 => MonitorTarget::Prev { wrap: true },
                2 => MonitorTarget::Direction {
                    dir: CardinalDirection::Left,
                    wrap: true,
                },
                _ => MonitorTarget::Index(0),
            };
            let _ = world.cmd_focus_monitor(target);
        }
        _ => {}
    }
}

/// Verifies exact zero-overlap pixel partitioning on pure-tiles visible workspaces AND
/// containment bounds on accordion/mixed visible workspaces (TDD.md §12.1 L1).
fn assert_exact_zero_overlap_tiles_partition(world: &WorldState) {
    for mon in world.monitors().values() {
        let ws = mon.visible_workspace();
        let Some((virtual_root, _, _)) = world.workspace_root_rects(ws) else {
            continue;
        };
        let root = world.workspaces()[ws].root_tiling();
        let mut leaf_rects = Vec::new();
        collect_inhabited_leaf_virtual_rects(world, root, &mut leaf_rects);
        if leaf_rects.is_empty() {
            continue;
        }
        for &ri in &leaf_rects {
            assert!(
                ri.width >= 0 && ri.height >= 0,
                "negative leaf virtual rect {ri:?}"
            );
            assert!(
                virtual_root.contains_rect(ri),
                "leaf rect {ri:?} escapes virtual_root {virtual_root:?}"
            );
        }
        if !subtree_is_pure_tiles(world, root) {
            continue;
        }

        let mut area_sum: i64 = 0;
        for (i, &ri) in leaf_rects.iter().enumerate() {
            area_sum += i64::from(ri.width) * i64::from(ri.height);
            for &rj in leaf_rects.iter().skip(i + 1) {
                assert!(
                    rects_do_not_overlap(ri, rj),
                    "overlapping tiling leaf rects: {ri:?} vs {rj:?}"
                );
            }
        }
        let expected_area = i64::from(virtual_root.width) * i64::from(virtual_root.height);
        assert_eq!(
            area_sum, expected_area,
            "tiling leaf areas ({area_sum}) != virtual_root area ({expected_area}) for root {virtual_root:?}, leaves={leaf_rects:?}"
        );
    }
}

fn subtree_is_pure_tiles(world: &WorldState, container: aero_core::ContainerKey) -> bool {
    let c = &world.containers()[container];
    if c.layout != LayoutKind::Tiles {
        return false;
    }
    for &ch in c.children() {
        if let TilingChild::Container(sub) = ch
            && !subtree_is_pure_tiles(world, sub)
        {
            return false;
        }
    }
    true
}

fn collect_inhabited_leaf_virtual_rects(
    world: &WorldState,
    container: aero_core::ContainerKey,
    out: &mut Vec<Rect>,
) {
    for &ch in world.containers()[container].children() {
        match ch {
            TilingChild::Window(wk) => {
                let w = &world.windows()[wk];
                if w.is_focusable_inhabited()
                    && let Some(r) = w.last_virtual_rect
                {
                    out.push(r);
                }
            }
            TilingChild::Container(sub) => {
                collect_inhabited_leaf_virtual_rects(world, sub, out);
            }
        }
    }
}

fn rects_do_not_overlap(a: Rect, b: Rect) -> bool {
    let a_r = i64::from(a.x) + i64::from(a.width);
    let a_b = i64::from(a.y) + i64::from(a.height);
    let b_r = i64::from(b.x) + i64::from(b.width);
    let b_b = i64::from(b.y) + i64::from(b.height);
    a_r <= i64::from(b.x) || b_r <= i64::from(a.x) || a_b <= i64::from(b.y) || b_b <= i64::from(a.y)
}

fn run_op_stream(
    ops: &[Op],
    gaps: GapConfig,
    initial_monitors: u8,
    normalize_every_step: bool,
) -> (Vec<(u64, Rect)>, Option<u64>) {
    let settings = CoreSettings {
        gaps,
        persistent_workspaces: vec![ws_name(1), ws_name(2)],
        force_assigned_workspaces: BTreeMap::from([(ws_name(2), 1usize)]),
        ..CoreSettings::default()
    };
    let mut world = WorldState::new(make_monitors(initial_monitors), settings);
    let clock = SimClock::new(1_000);
    let mut next_handle = 1u64;
    let mut last_disappeared: Option<PlatformWindowHandle> = None;

    for op in ops {
        apply_op(
            &mut world,
            &clock,
            &mut next_handle,
            &mut last_disappeared,
            op,
        );
        if normalize_every_step {
            world.normalize_all_workspaces();
            world.layout_all_workspaces();
            world.assert_invariants(true, true);
            assert_exact_zero_overlap_tiles_partition(&world);
        } else {
            // Un-normalized mode: catches C2-style lifecycle -> command invariant panics!
            world.assert_invariants(false, false);
        }
    }
    if !normalize_every_step {
        world.refresh_model();
        world.assert_invariants(true, true);
        assert_exact_zero_overlap_tiles_partition(&world);
    }

    let mut final_rects: Vec<(u64, Rect)> = world
        .windows()
        .values()
        .filter_map(|w| w.last_physical_rect.map(|r| (w.id.0, r)))
        .collect();
    final_rects.sort_by_key(|&(id, _)| id);
    let focused_id = world
        .global_focus()
        .window
        .and_then(|wk| world.windows().get(wk))
        .map(|w| w.id.0);
    (final_rects, focused_id)
}

#[test]
fn default_screen_excludes_placeholder_outputs() {
    let mut output = make_monitors(1).remove(0);
    for id in [
        "wayland-bootstrap-0",
        "monitor-1",
        "kde-mon-1",
        "x11-screen-0",
        "RANDR-2",
    ] {
        output.id = id.into();
        assert_eq!(output.preference_id(), None, "{id}");
    }
}

#[test]
fn default_screen_replaces_gnome_connector_with_unchanged_ordinal() {
    let mut outputs = make_monitors(2);
    outputs[0].id = "gnome-mon-0".into();
    outputs[1].id = "gnome-mon-1".into();
    let name = ws_name(5);
    let mut world = WorldState::new(
        outputs.clone(),
        CoreSettings {
            preferred_outputs: [(name.clone(), outputs[0].name.clone())].into(),
            ..CoreSettings::default()
        },
    );
    let ws = world.cmd_workspace(&name);
    let left = world.monitor_order()[0];
    assert_eq!(world.workspaces()[ws].monitor(), left);
    assert!(
        world
            .cmd_move_workspace_to_monitor_on(ws, MonitorTarget::Index(1))
            .is_ok()
    );
    outputs[1].name = "replacement".into();
    world.sync_monitors(outputs.clone());
    world.refresh_model();
    world.assert_invariants(true, true);
    assert_eq!(world.workspaces()[ws].monitor(), left);
    outputs[1].name = outputs[0].name.clone();
    world.sync_monitors(outputs);
    assert!(
        world
            .cmd_move_workspace_to_monitor_on(ws, MonitorTarget::Index(1))
            .is_ok()
    );
    assert_eq!(
        world.resolve_assigned_monitor_for_name(&name),
        world.monitor_order()[1]
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn preferred_monitor_respects_manual_moves_and_recovers_after_unplug(
        number in 1u8..10,
        reorder in any::<bool>(),
    ) {
        let name = ws_name(number);
        let mut monitors = make_monitors(2);
        let mut world = WorldState::new(monitors.clone(), CoreSettings {
            persistent_workspaces: vec![name.clone()],
            preferred_outputs: [(name.clone(), "left_neg".to_owned())].into(),
            ..CoreSettings::default()
        });
        let ws = world.cmd_workspace(&name);
        let left = world.monitor_order()[0];
        let right = world.monitor_order()[1];
        prop_assert_eq!(world.workspaces()[ws].monitor(), left);
        let parent = world.workspaces()[ws].root_tiling();
        let clock = SimClock::new(0);
        for handle in 1..=2 {
            let inserted = world.insert_window(
                test_spec(PlatformWindowHandle(handle), "tile", Rect::new(0, 0, 400, 300), clock.advance_ms(1)),
                WindowPlacement::Tiling { parent }, false,
            );
            prop_assert!(inserted.is_some());
        }
        prop_assert_eq!(world.cmd_move_workspace_to_monitor_on(ws, MonitorTarget::Index(1)).ok(), Some(right));
        if reorder { monitors.reverse(); }
        world.sync_preferred_monitors();
        world.sync_monitors(monitors.clone());
        world.refresh_model();
        prop_assert_eq!(world.workspaces()[ws].monitor(), right);
        world.assert_invariants(true, true);
        assert_exact_zero_overlap_tiles_partition(&world);
        for topology in [make_monitors(1), vec![], monitors] {
            world.sync_monitors(topology);
            world.refresh_model();
            world.assert_invariants(true, true);
            assert_exact_zero_overlap_tiles_partition(&world);
        }
        prop_assert_eq!(&world.monitors()[world.workspaces()[ws].monitor()].info.id, "left_neg");
    }

    #[test]
    fn per_output_gaps_partition_mixed_dpi_tiles_after_priority_reversal(
        outer in 1i32..120,
        inner in 1i32..40,
        vertical in any::<bool>(),
    ) {
        let mut monitors = make_monitors(2);
        let mut world = WorldState::new(monitors.clone(), CoreSettings {
            default_root_orientation: if vertical {
                aero_core::DefaultRootOrientation::Vertical
            } else {
                aero_core::DefaultRootOrientation::Horizontal
            },
            ..CoreSettings::default()
        });
        let clock = SimClock::new(0);
        for (i, mk) in world.monitor_order().to_vec().into_iter().enumerate() {
            let ws = world.monitors()[mk].visible_workspace();
            let parent = world.workspaces()[ws].root_tiling();
            for j in 1..=2 {
                let handle = PlatformWindowHandle((i * 2 + j) as u64);
                let inserted = world.insert_window(
                    test_spec(handle, "tile", Rect::new(0, 0, 400, 300), clock.advance_ms(1)),
                    WindowPlacement::Tiling { parent }, false,
                );
                prop_assert!(inserted.is_some());
            }
        }
        for primary in [1, 0] {
            for (i, mon) in monitors.iter_mut().enumerate() {
                mon.is_primary = i == primary;
            }
            let custom = GapConfig {
                outer_left: 2 * outer,
                outer_top: 2 * outer,
                inner_horizontal: 2 * inner,
                inner_vertical: 4 * inner,
                ..GapConfig::default()
            };
            world.settings.monitor_gaps = vec![GapConfig::default(); 2];
            world.settings.monitor_gaps[primary] = custom;
            world.sync_monitors(monitors.clone());
            world.refresh_model();
            world.assert_invariants(true, true);
            assert_exact_zero_overlap_tiles_partition(&world);
            for (i, &mk) in world.monitor_order().iter().enumerate() {
                let mon = &world.monitors()[mk];
                let area = mon.info.work_area;
                // 2 logical units are 2px on the left, 3px on the right.
                let factor = if i != primary { 0 } else if i == 0 { 2 } else { 3 };
                let inset = outer * factor;
                let mut tiles: Vec<_> = world.windows().iter()
                    .filter(|(wk, _)| world.window_workspace(*wk) == Some(mon.visible_workspace()))
                    .filter_map(|(_, w)| w.last_physical_rect)
                    .collect();
                tiles.sort_by_key(|r| (r.x, r.y));
                prop_assert_eq!(tiles.len(), 2);
                let (a, b) = (tiles[0], tiles[1]);
                prop_assert_eq!((a.x, a.y), (area.x + inset, area.y + inset));
                prop_assert_eq!((b.x + b.width, b.y + b.height), (area.x + area.width, area.y + area.height));
                if vertical {
                    prop_assert_eq!(b.y - a.y - a.height, inner * 2 * factor);
                    prop_assert_eq!((a.x, a.width), (b.x, b.width));
                } else {
                    prop_assert_eq!(b.x - a.x - a.width, inner * factor);
                    prop_assert_eq!((a.y, a.height), (b.y, b.height));
                }
            }
        }
        let ws = world.monitors()[world.monitor_order()[1]].visible_workspace();
        let moved = world.cmd_move_workspace_to_monitor_on(ws, MonitorTarget::Index(0));
        prop_assert_eq!(moved.ok(), Some(world.monitor_order()[0]));
        world.refresh_model();
        world.assert_invariants(true, true);
        assert_exact_zero_overlap_tiles_partition(&world);
        let area = monitors[0].work_area;
        let inset = outer * 2;
        prop_assert_eq!(world.workspace_root_rects(ws).map(|r| r.0),
            Some(Rect::new(area.x + inset, area.y + inset, area.width - inset, area.height - inset)));

        world.settings.monitor_gaps[0].outer_right = i32::MAX;
        world.refresh_model();
        world.assert_invariants(true, true);
        assert_exact_zero_overlap_tiles_partition(&world);
        prop_assert_eq!(world.workspace_root_rects(ws).map(|r| r.0.width), Some(0));
    }

    #[test]
    fn state_machine_preserves_i1_through_i10_exact_tiles_partition_and_determinism(
        ops in prop::collection::vec(op_strategy(), 30..100),
        inner_h in 0i32..25,
        inner_v in 0i32..25,
        outer in 0i32..40,
        init_mons in 0u8..4,
    ) {
        let gaps = GapConfig {
            inner_horizontal: inner_h,
            inner_vertical: inner_v,
            outer_left: outer,
            outer_right: outer,
            outer_top: outer,
            outer_bottom: outer,
        };
        let run1 = run_op_stream(&ops, gaps, init_mons, true);
        let run2 = run_op_stream(&ops, gaps, init_mons, true);
        prop_assert_eq!(run1, run2);
    }

    #[test]
    fn unnormalized_lifecycle_command_interleaving_never_violates_invariants(
        ops in prop::collection::vec(op_strategy(), 30..100),
        init_mons in 0u8..4,
    ) {
        let _ = run_op_stream(&ops, GapConfig::default(), init_mons, false);
    }

    #[test]
    fn water_filling_resize_conserves_weight_sum_and_enforces_i6(
        mut weights in prop::collection::vec(0.01f64..100.0, 2..12),
        target_raw in 0usize..12,
        px_delta in -100_000.0f64..100_000.0,
        virtual_span in 10.0f64..8_000.0,
        min_tile_px in 1.0f64..200.0,
    ) {
        let target = target_raw % weights.len();
        let sum_before: f64 = weights.iter().sum();
        apply_water_filling_resize(&mut weights, target, px_delta, virtual_span, min_tile_px);
        let sum_after: f64 = weights.iter().sum();
        prop_assert!(
            (sum_after - sum_before).abs() <= 1e-6 * sum_before.max(1.0),
            "weight sum drifted: before={sum_before}, after={sum_after}"
        );
        for w in weights {
            prop_assert!(w.is_finite() && w >= MIN_WEIGHT, "invalid weight {w}");
        }
    }

    #[test]
    fn proportional_spans_and_odd_gap_splitting_are_exact(
        available_span in 0i32..10_000,
        weights in prop::collection::vec(0.001f64..1_000.0, 1..16),
        inner_gap in 0i32..101,
    ) {
        let spans = allocate_proportional_spans(available_span, &weights);
        prop_assert_eq!(spans.len(), weights.len());
        let sum: i64 = spans.iter().map(|&s| i64::from(s)).sum();
        prop_assert_eq!(sum, i64::from(available_span));
        for &s in &spans {
            prop_assert!(s >= 0);
        }

        let k = weights.len();
        for i in 0..k.saturating_sub(1) {
            let (_, right_i) = split_inner_gap_for_index(inner_gap, i, k);
            let (left_next, _) = split_inner_gap_for_index(inner_gap, i + 1, k);
            prop_assert_eq!(right_i + left_next, inner_gap);
        }
    }
}
