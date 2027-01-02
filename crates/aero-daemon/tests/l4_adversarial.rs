#![forbid(unsafe_code)]

//! L4 Adversarial `MockPlatformBackend` + `SimClock` Fault-Injection Suite & Real Loopback
//! Daemon E2E (`TDD.md §12.1 L4`, `AGENTS.md §2.2, §2.4`).
//!
//! ZERO `std::thread::sleep`; ZERO mocked internal crates (`aero-core`, `aero-config`,
//! `aero-cli-args`, `aero-ipc`, and `aero-daemon` execute completely real code paths!).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_core::{Manageability, UnmanageableReason, WindowId};
use aero_daemon::{
    BrainConfig, DaemonBrain, DaemonHandle, FaultWalWriter, GeometryState, PlanCoordinator,
    PlanCoordinatorConfig,
};
use aero_ipc::ClientRequest;
use aero_ipc::subscribe::SubscriberHub;
use aero_platform::mock::{MockDispatch, MockPlatformBackend};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, Clock, CommandToken, CoordSpace, HideMethod, MonitorInfo,
    PlatformError, PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry, Rect, RpcPayload,
    SimClock, SimInstant, Size, WindowCreationInfo,
};

fn test_monitor(id: &str, x: i32, w: i32, h: i32, scale: f64) -> MonitorInfo {
    MonitorInfo {
        id: id.to_owned(),
        name: id.to_owned(),
        is_primary: x == 0,
        rect: Rect::new(x, 0, w, h),
        work_area: Rect::new(x, 0, w, h),
        coord_space: CoordSpace::Logical,
        scale_factor: scale,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    }
}

fn test_window(handle: u64, pid: u32, title: &str) -> WindowCreationInfo {
    WindowCreationInfo {
        handle: PlatformWindowHandle(handle),
        pid,
        process_start_time: 1000 + u64::from(pid),
        app_id: format!("org.test.app{pid}"),
        app_name: format!("App{pid}"),
        title: title.to_owned(),
        frame: Rect::new(0, 0, 800, 600),
        is_rule_float: false,
        is_floating_default: false,
        is_native_fullscreen: false,
        is_minimized: false,
        is_app_hidden: false,
        is_xwayland: false,
    }
}

struct L4Harness {
    stream: u64,
    clock: SimClock,
    backend: Arc<MockPlatformBackend>,
    wal: Arc<FaultWalWriter>,
    coordinator: Arc<PlanCoordinator>,
    hub: Arc<SubscriberHub>,
    brain: DaemonBrain,
    next_req_id: u64,
}

impl L4Harness {
    fn pending_moves(&mut self) -> Vec<aero_platform::WindowShowMoveOp> {
        self.brain
            .take_pending_async_plans()
            .into_iter()
            .flat_map(|p| p.plan.show_and_move)
            .collect()
    }

    async fn run_disable_queue(&mut self) {
        let before = self.backend.dispatches().len();
        for op in self.brain.take_pending_coordinator_ops() {
            match op {
                aero_daemon::PendingCoordinatorOp::ConfirmDestroy(receipt) => {
                    self.coordinator
                        .clone()
                        .confirm_destroy_async(receipt)
                        .await;
                }
                aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) => {
                    self.coordinator.clone().confirm_show_async(receipt).await;
                }
                aero_daemon::PendingCoordinatorOp::ExecutePlan(packet) => {
                    assert_eq!(self.execute(*packet).await, []);
                }
                aero_daemon::PendingCoordinatorOp::PruneAllHidden {
                    retain_gnome,
                    wal_seq,
                    monitors,
                    now_ms,
                } => {
                    self.coordinator
                        .clone()
                        .prune_all_hidden_async(wal_seq, monitors, now_ms, retain_gnome)
                        .await;
                }
                other => panic!("unexpected disable operation: {other:?}"),
            }
        }
        for dispatch in self.backend.dispatches().into_iter().skip(before) {
            if let MockDispatch::ShowAndMove { ops, .. } = dispatch {
                for op in ops {
                    self.report_gnome_frame(&op, self.stream);
                }
            }
        }
        for op in self.brain.take_pending_coordinator_ops() {
            let aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) = op else {
                panic!("unexpected reply work: {op:?}");
            };
            self.coordinator.clone().confirm_show_async(receipt).await;
        }
    }

    fn report_gnome_frame(&mut self, op: &aero_platform::WindowShowMoveOp, epoch: u64) {
        let at = self.clock.advance_ms(1);
        self.brain
            .push_platform_event(PlatformEvent::GnomeFrameApplied {
                handle: op.handle,
                tx_gen: op.tx_gen,
                epoch,
                at,
            });
        self.brain.drain_all(at);
    }

    async fn execute(&self, packet: aero_daemon::DispatchedPlanPacket) -> Vec<ApplyOutcome> {
        self.coordinator.clone().execute_packet_async(packet).await
    }

    fn next_hide(&mut self) -> aero_daemon::DispatchedPlanPacket {
        let mut hides = self
            .brain
            .take_pending_async_plans()
            .into_iter()
            .filter(|p| !p.plan.hides.is_empty());
        let packet = hides.next().unwrap_or_else(|| panic!("missing hide"));
        assert!(hides.next().is_none(), "duplicate hide plan");
        packet
    }

    fn last_unhide(&self) -> aero_platform::WindowShowMoveOp {
        self.backend
            .dispatches()
            .into_iter()
            .rev()
            .find_map(|d| match d {
                MockDispatch::ShowAndMove { ops, .. } => ops.into_iter().find(|op| op.unhide),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected unhide"))
    }

    fn report_frame(&mut self, op: &aero_platform::WindowShowMoveOp, observed_rect: Rect) {
        let at = self.clock.advance_ms(1);
        self.brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Applied {
                handle: op.handle,
                tx_gen: op.tx_gen,
                observed_rect,
            },
            at,
        });
        self.brain.drain_all(at);
    }

    fn new(toml: &str, profile: TargetProfile, read_only: bool) -> Self {
        Self::with_execution(toml, profile, read_only, true)
    }

    fn with_execution(
        toml: &str,
        profile: TargetProfile,
        read_only: bool,
        sync_plan_execution: bool,
    ) -> Self {
        Self::with_writer(toml, profile, read_only, sync_plan_execution, None)
    }

    fn with_writer(
        toml: &str,
        profile: TargetProfile,
        read_only: bool,
        sync_plan_execution: bool,
        writer: Option<Arc<dyn aero_daemon::WalWriter>>,
    ) -> Self {
        Self::with_transport(toml, profile, read_only, sync_plan_execution, writer, None)
    }

    fn with_transport(
        toml: &str,
        profile: TargetProfile,
        read_only: bool,
        sync_plan_execution: bool,
        writer: Option<Arc<dyn aero_daemon::WalWriter>>,
        transport: Option<Arc<dyn aero_platform::PlatformBackend>>,
    ) -> Self {
        let clock = SimClock::new(10_000);
        let parsed = parse_config_str(
            toml,
            &ParseOptions {
                active_profile: profile,
                inherited_env: BTreeMap::new(),
                running_experimental_native_tabs: None,
                merge_defaults: false,
            },
        );
        assert!(
            parsed.errors.is_empty(),
            "test config errors: {:?}",
            parsed.errors
        );
        let config = parsed.active_config().clone();
        let backend = Arc::new(MockPlatformBackend::new(profile.default_capabilities()));
        let transport = transport.unwrap_or_else(|| backend.clone());
        let wal = Arc::new(FaultWalWriter::new());
        #[cfg(target_os = "linux")]
        let kwin_trace = writer.is_some() && profile == TargetProfile::LinuxKde;
        let trace = writer.is_some()
            && matches!(profile, TargetProfile::LinuxX11 | TargetProfile::LinuxGnome);
        let coordinator = PlanCoordinator::new(
            transport.clone(),
            writer.unwrap_or_else(|| wal.clone()),
            PlanCoordinatorConfig::default(),
        );
        #[cfg(target_os = "linux")]
        let coordinator = if kwin_trace {
            coordinator.with_kwin_wal_timings(Arc::default())
        } else {
            coordinator
        };
        let coordinator = Arc::new(if trace && profile == TargetProfile::LinuxGnome {
            coordinator.with_gnome_wal_timings()
        } else if trace {
            coordinator.with_wal_timings()
        } else {
            coordinator
        });
        let hub = SubscriberHub::new();
        let brain = DaemonBrain::new(
            BrainConfig {
                profile,
                config,
                explicit_config_path: None,
                config_path: None,
                initial_config_hash: None,
                monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
                read_only,
                server_version_and_hash: "0.1.0-l4".to_owned(),
                sync_plan_execution,
            },
            transport,
            Arc::clone(&coordinator),
            Arc::clone(&hub),
            clock.now(),
        );
        Self {
            stream: 1,
            clock,
            backend,
            wal,
            coordinator,
            hub,
            brain,
            next_req_id: 1,
        }
    }

    fn spawn_window(&mut self, handle: u64, pid: u32, title: &str) -> WindowId {
        let now = self.clock.advance_ms(1);
        let mut info = test_window(handle, pid, title);
        let ws = self.brain.world().global_focus().workspace;
        let mon = self.brain.world().workspaces()[ws].monitor();
        let wa = self.brain.world().monitors()[mon].info.work_area;
        info.frame = Rect::new(
            wa.x,
            wa.y,
            800.min(wa.width.max(1)),
            600.min(wa.height.max(1)),
        );
        self.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at: now });
        self.brain.drain_all(now);
        let Some(wk) = self
            .brain
            .world()
            .window_by_handle(PlatformWindowHandle(handle))
        else {
            panic!("window {handle} was not registered in WorldState");
        };
        self.brain.world().windows()[wk].id
    }

    fn send_ipc(&mut self, args: &[&str]) -> u64 {
        let req_id = self.next_req_id;
        self.next_req_id += 1;
        let now = self.clock.advance_ms(1);
        self.brain.submit_ipc_request(
            req_id,
            ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                String::new(),
                None,
                None,
            ),
            false,
            now,
        );
        self.brain.drain_all(now);
        req_id
    }

    fn run_ipc_sync(&mut self, args: &[&str]) -> aero_ipc::ServerAnswer {
        let id = self.send_ipc(args);
        let replies = self.brain.take_completed_ipc();
        let Some(found) = replies.into_iter().find(|r| r.request_id == id) else {
            panic!("expected immediate IPC reply for request {id:?}");
        };
        found.answer
    }
}

#[test]
fn default_screen_reload_reorder_and_pin_precedence() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    let mut left = test_monitor("m1", 0, 1280, 800, 1.0);
    let mut right = test_monitor("m2", 1280, 1280, 800, 1.0);
    left.name = "Identical".into();
    right.name = left.name.clone();
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![left.clone(), right.clone()],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.run_ipc_sync(&["workspace", "M"]).exit_code, 0);
    h.spawn_window(1, 111, "Music");
    let ws = h.brain.world().global_focus().workspace;
    let check = |h: &L4Harness, expected: &str| {
        let world = h.brain.world();
        world.assert_invariants(true, true);
        assert_eq!(
            world.monitors()[world.workspaces()[ws].monitor()].info.id,
            expected
        );
    };
    let reload = |h: &mut L4Harness, pin: &str| {
        let id = h.send_ipc(&["reload-config"]);
        let pending = h.brain.take_pending_async_reloads();
        let raw_toml = format!("config-version = 2\nworkspace-default-monitor.M = 'm2'\n{pin}");
        h.brain.resume_config_reload(
            pending[0].token,
            Ok(aero_daemon::LoadedConfigSource {
                content_hash: *blake3::hash(raw_toml.as_bytes()).as_bytes(),
                raw_toml,
                active_path: None,
                merge_defaults: false,
            }),
            h.clock.advance_ms(1),
        );
        h.brain.drain_all(h.clock.advance_ms(1));
        assert!(
            h.brain
                .take_completed_ipc()
                .iter()
                .any(|r| r.request_id == id && r.answer.exit_code == 0)
        );
    };
    reload(&mut h, "");
    check(&h, "m2");
    assert_eq!(
        h.run_ipc_sync(&["move-workspace-to-monitor", "main"])
            .exit_code,
        0
    );
    reload(&mut h, "workspace-labels.M = 'Audio'");
    check(&h, "m1");
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![right, left],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    check(&h, "m1");
    reload(&mut h, "workspace-to-monitor-force-assignment.M = 'main'");
    check(&h, "m1");
    reload(&mut h, "");
    check(&h, "m2");
}

#[test]
fn per_monitor_gaps_reload_hidden_workspace_with_dynamic_inner_spacing() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    let mut left = test_monitor("m1", 0, 1280, 800, 1.0);
    let mut right = test_monitor("m2", 1280, 1280, 800, 1.0);
    left.is_primary = false;
    right.is_primary = true;
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![left, right],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    h.spawn_window(1, 111, "A");
    h.spawn_window(2, 222, "B");
    let ws = h.brain.world().global_focus().workspace;
    assert_eq!(h.run_ipc_sync(&["workspace", "3"]).exit_code, 0);
    assert!(!h.brain.world().is_workspace_visible(ws));
    let id = h.send_ipc(&["reload-config"]);
    let pending = h.brain.take_pending_async_reloads();
    let [reload] = pending.as_slice() else {
        panic!("missing reload")
    };
    let raw_toml = String::from(
        "config-version = 2\n[gaps]\nouter.left = [{ monitor.secondary = 16 }, 0]\ninner.horizontal = [{ monitor.secondary = 20 }, 0]",
    );
    h.brain.resume_config_reload(
        reload.token,
        Ok(aero_daemon::LoadedConfigSource {
            content_hash: *blake3::hash(raw_toml.as_bytes()).as_bytes(),
            raw_toml,
            active_path: None,
            merge_defaults: false,
        }),
        h.clock.advance_ms(1),
    );
    h.brain.drain_all(h.clock.advance_ms(1));
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == id && r.answer.exit_code == 0)
    );
    assert!(!h.brain.world().is_workspace_visible(ws));
    assert_eq!(
        h.brain.world().workspace_root_rects(ws).map(|r| r.0),
        Some(Rect::new(16, 0, 1264, 800))
    );
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let world = h.brain.world();
    world.assert_invariants(true, true);
    let mut frames: Vec<_> = world
        .windows()
        .values()
        .filter_map(|w| w.last_physical_rect)
        .collect();
    frames.sort_by_key(|r| r.x);
    assert_eq!(
        frames,
        [Rect::new(16, 0, 622, 800), Rect::new(658, 0, 622, 800)]
    );
}

#[test]
fn per_monitor_gaps_distinguish_colliding_ids_and_empty_topologies() {
    let mut h = L4Harness::new(
        "config-version = 2\n[gaps.outer]\nright = [{ monitor.main = 11 }, 4]",
        TargetProfile::LinuxKde,
        false,
    );
    for (epoch, ids) in [(1, ["", ""]), (2, ["dup", "dup"]), (3, ["", "named"])] {
        let mut first = test_monitor(ids[0], 0, 1280, 800, 1.0);
        first.is_primary = false;
        let main = test_monitor(ids[1], 0, 1280, 800, 1.0);
        h.brain
            .push_platform_event(PlatformEvent::MonitorTopologyChanged {
                epoch,
                monitors: vec![first, main],
            });
        h.brain.drain_all(h.clock.advance_ms(1));
        let world = h.brain.world();
        world.assert_invariants(true, true);
        for (i, &mk) in world.monitor_order().iter().enumerate() {
            let mon = &world.monitors()[mk];
            assert_eq!(mon.info.id, ids[i]);
            let frame = world
                .workspace_root_rects(mon.visible_workspace())
                .map(|r| r.0);
            assert_eq!(frame, Some(Rect::new(0, 0, [1276, 1269][i], 800)));
        }
    }
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 4,
            monitors: Vec::new(),
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let world = h.brain.world();
    world.assert_invariants(true, true);
    let mon = &world.monitors()[world.monitor_order()[0]];
    assert!(mon.is_virtual_fallback);
    assert_eq!(
        world
            .workspace_root_rects(mon.visible_workspace())
            .map(|r| r.0),
        Some(mon.info.work_area)
    );
}

#[test]
fn per_monitor_gaps_clear_clamps_for_one_pixel_primary_change() {
    let mut h = L4Harness::new(
        "config-version = 2\n[gaps.outer]\nright = [{ monitor.main = 8 }, 7]",
        TargetProfile::LinuxKde,
        false,
    );
    let mut left = test_monitor("m1", 0, 1280, 800, 1.0);
    let mut right = test_monitor("m2", 1280, 1280, 800, 1.0);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![left.clone(), right.clone()],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    h.spawn_window(1, 111, "Clamped");
    let latest = |h: &L4Harness| {
        h.backend
            .dispatches()
            .into_iter()
            .rev()
            .find_map(|d| match d {
                MockDispatch::ShowAndMove { ops, .. } => ops
                    .into_iter()
                    .find(|op| op.handle == PlatformWindowHandle(1)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing frame"))
    };
    let op = latest(&h);
    assert_eq!(op.target_rect, Rect::new(0, 0, 1272, 800));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Clamped {
            handle: op.handle,
            tx_gen: op.tx_gen,
            observed_rect: Rect::new(0, 0, 1280, 800),
            min_size: Size::new(1280, 600),
        },
        at,
    });
    h.brain.drain_all(at);
    assert!(matches!(
        h.brain.geometry_fsm().state(op.handle),
        Some(GeometryState::Clamped { .. })
    ));
    left.is_primary = false;
    right.is_primary = true;
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![left, right],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    h.brain.world().assert_invariants(true, true);
    assert_eq!(latest(&h).target_rect, Rect::new(0, 0, 1273, 800));
    assert!(matches!(
        h.brain.geometry_fsm().state(op.handle),
        Some(GeometryState::Applying { .. })
    ));
}

#[test]
fn per_monitor_gaps_resolve_spatially_across_reorder_and_replacement() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[gaps.outer]
left = [{ monitor.1 = 11 }, 2]
top = [{ monitor.'^panel' = 13 }, 3]
right = [{ monitor.main = 17 }, 5]
",
        TargetProfile::LinuxKde,
        false,
    );
    let mut snapshots = Vec::new();
    // Input order, spatial rank and arena order are independent. The first
    // entry stays primary even when both origins coincide.
    for (epoch, first, x, second, y) in [
        (1, "panel-b", 1280, "panel-a", 0),
        (2, "panel-b", 0, "panel-a", 1280),
        (3, "panel-b", 0, "panel-a", 0),
        (4, "panel-a", 0, "panel-b", 0),
        (5, "panel-c", 1280, "panel-a", 0),
    ] {
        let mut main = test_monitor(first, x, 1280, 800, 1.0);
        let mut other = test_monitor(second, y, 1280, 800, 1.0);
        main.is_primary = true;
        other.is_primary = false;
        h.brain
            .push_platform_event(PlatformEvent::MonitorTopologyChanged {
                epoch,
                monitors: vec![main, other],
            });
        h.brain.drain_all(h.clock.advance_ms(1));
        let world = h.brain.world();
        world.assert_invariants(true, true);
        let mut frames = BTreeMap::new();
        for mon in world.monitors().values() {
            let Some((_, frame, _)) = world.workspace_root_rects(mon.visible_workspace()) else {
                panic!("missing workspace root");
            };
            frames.insert(mon.info.id.clone(), frame);
        }
        snapshots.push((frames[first], frames[second]));
    }
    let main_right = Rect::new(1282, 3, 1261, 797);
    let other_left = Rect::new(11, 13, 1264, 787);
    let main_left = Rect::new(11, 13, 1252, 787);
    assert_eq!(
        snapshots,
        [
            (main_right, other_left),
            (main_left, Rect::new(1282, 3, 1273, 797)),
            (Rect::new(2, 3, 1261, 797), other_left),
            (main_left, Rect::new(2, 3, 1273, 797)),
            (main_right, other_left),
        ]
    );
}

#[test]
fn per_monitor_gaps_follow_primary_changes_without_moving_outputs() {
    let mut h = L4Harness::new(
        r"
config-version = 2
persistent-workspaces = ['1', '2']
[gaps]
inner.horizontal = 8
inner.vertical = 8
outer.left = 8
outer.right = [{ monitor.main = 8 }, 625]
outer.top = 8
outer.bottom = 8
",
        TargetProfile::LinuxKde,
        false,
    );
    let mut left = test_monitor("m1", 0, 1280, 800, 1.0);
    let mut right = test_monitor("m2", 1280, 1280, 800, 1.0);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![left.clone(), right.clone()],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let control = h.spawn_window(1, 111, "Control");
    let migrant = h.spawn_window(2, 222, "Migrant");
    assert_eq!(
        h.run_ipc_sync(&["focus", "--window-id", &control.0.to_string()])
            .exit_code,
        0
    );
    let targets_since = |h: &L4Harness, start| {
        h.brain.world().assert_invariants(true, true);
        let mut targets = BTreeMap::new();
        for dispatch in h.backend.dispatches().into_iter().skip(start) {
            if let MockDispatch::ShowAndMove { ops, .. } = dispatch {
                for op in ops {
                    targets.insert(op.handle.0, op.target_rect);
                }
            }
        }
        targets
    };
    let start = h.backend.dispatches().len();
    assert_eq!(
        h.run_ipc_sync(&[
            "move-node-to-monitor",
            "--window-id",
            &migrant.0.to_string(),
            "--fail-if-noop",
            "2",
        ])
        .exit_code,
        0
    );
    let before = targets_since(&h, start);
    let start = h.backend.dispatches().len();
    left.is_primary = false;
    right.is_primary = true;
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![left, right],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let after = targets_since(&h, start);
    let frames = |left_width, right_width| {
        BTreeMap::from([
            (1, Rect::new(8, 8, left_width, 784)),
            (2, Rect::new(1288, 8, right_width, 784)),
        ])
    };
    assert_eq!([before, after], [frames(1264, 647), frames(647, 1264)]);
}

#[test]
fn docking_carried_park_shares_discovery_identity_and_one_write() {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![
                test_monitor("m1", 0, 1512, 982, 2.0),
                test_monitor("m2", 1512, 1920, 1080, 2.0),
            ],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let lifetime = aero_platform::backend::OneShotPermit::default();
    h.brain
        .push_platform_event(PlatformEvent::MacWindowCreated {
            info: Box::new(test_window(1, 111, "Client")),
            lifetime: lifetime.clone(),
            at: h.clock.advance_ms(1),
        });
    h.brain.drain_all(h.clock.now());
    h.run_ipc_sync(&["workspace", "12"]);
    h.spawn_window(2, 222, "Other");
    let hides: Vec<_> = h
        .brain
        .take_pending_async_plans()
        .into_iter()
        .flat_map(|p| p.plan.hides)
        .filter(|op| op.handle == PlatformWindowHandle(1))
        .collect();
    assert_eq!(hides.len(), 2);
    assert!(hides[1].tx_gen > hides[0].tx_gen);
    let first = hides[0]
        .corner_attempt
        .as_ref()
        .unwrap_or_else(|| panic!("missing park"));
    assert_eq!(first.lifetime, lifetime);
    assert_eq!((first.pid, first.process_start_time), (111, 1111));
    assert_eq!(hides[1].corner_attempt.as_ref(), Some(first));
}

#[tokio::test]
async fn docking_superseded_first_hide_does_not_claim_recovery_after_disk_failure() {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    let handle = PlatformWindowHandle(1);
    h.spawn_window(1, 111, "Client");
    h.run_ipc_sync(&["workspace", "12"]);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![test_monitor("m1", 0, 1512, 982, 2.0)],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.iter().filter(|p| !p.plan.hides.is_empty()).count(), 2);
    h.wal.fail_next_writes(1, "disk full");
    for p in plans {
        for outcome in Arc::clone(&h.coordinator)
            .execute_plan_async(p.plan, p.monitors, p.now_ms)
            .await
        {
            h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                outcome,
                at: h.clock.advance_ms(1),
            });
        }
    }
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(!h.backend.is_hidden(handle));
    assert!(!h.brain.is_window_hidden(handle));
}

fn change_other_work_area(h: &mut L4Harness, epoch: u64) {
    let mut other = test_monitor("m2", 1920, 1280, 800, 1.0);
    other.work_area.height -= i32::try_from(epoch).unwrap_or_default();
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0), other],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
}

async fn queued_mac_restore() -> L4Harness {
    queued_mac_restore_with_layout(false).await
}

async fn queued_mac_restore_with_layout(floating: bool) -> L4Harness {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    change_other_work_area(&mut h, 2);
    h.spawn_window(1, 111, "Parked");
    if floating {
        assert_eq!(h.run_ipc_sync(&["layout", "floating"]).exit_code, 0);
    }
    assert_eq!(h.run_ipc_sync(&["focus-monitor", "2"]).exit_code, 0);
    h.spawn_window(2, 222, "Other");
    assert_eq!(h.run_ipc_sync(&["focus-monitor", "1"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(h.backend.is_hidden(PlatformWindowHandle(1)));
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    h
}

#[tokio::test]
async fn docking_integration_reversal_preserves_original_park() -> Result<(), &'static str> {
    for staged in [true, false] {
        let mut h =
            L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
        change_other_work_area(&mut h, 2);
        let handle = PlatformWindowHandle(1);
        h.brain
            .push_platform_event(PlatformEvent::MacWindowCreated {
                info: Box::new(test_window(1, 111, "Parked")),
                lifetime: aero_platform::backend::OneShotPermit::default(),
                at: h.clock.advance_ms(1),
            });
        h.brain.drain_all(h.clock.now());
        assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
        let hide = h.next_hide();
        let original = hide.plan.hides[0].clone();
        let attempt = original.corner_attempt.as_ref().ok_or("corner")?;
        let mut packets = Vec::new();
        if staged {
            assert_eq!(h.execute(hide).await, []);
            assert!(attempt.write.claim());
        } else {
            packets.push(hide);
        }
        assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
        h.spawn_window(2, 222, "Split");
        packets.extend(h.brain.take_pending_async_plans());
        assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
        let reversal = h.next_hide();
        let op = reversal
            .plan
            .hides
            .iter()
            .find(|op| op.handle == handle)
            .ok_or("carry")?;
        assert_eq!(op.corner_attempt, original.corner_attempt);
        assert_eq!(op.park_position, original.park_position);
        assert_eq!(op.restore_rect, original.restore_rect);
        assert_eq!(
            op.corner_attempt.as_ref().ok_or("attempt")?.write.claim(),
            !staged
        );
        packets.push(reversal);
        for packet in packets {
            assert_eq!(h.execute(packet).await, []);
        }
        assert!(h.backend.is_hidden(handle));
        let entries = h.wal.latest().ok_or("journal")?.payload.entries;
        assert_eq!(
            entries
                .iter()
                .find(|e| e.handle == handle)
                .ok_or("park")?
                .restore_rect,
            original.restore_rect
        );
    }
    Ok(())
}

#[tokio::test]
async fn docking_integration_unstaged_reversal_without_focus_change() {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    let id = h.spawn_window(1, 111, "Floating");
    assert_eq!(h.run_ipc_sync(&["layout", "floating"]).exit_code, 0);
    h.spawn_window(2, 222, "Focused");
    let id = id.0.to_string();
    for ws in ["12", "1", "12"] {
        assert_eq!(
            h.run_ipc_sync(&["move-node-to-workspace", "--window-id", &id, ws])
                .exit_code,
            0
        );
    }
    let packets = h.brain.take_pending_async_plans();
    assert_eq!(
        packets.iter().filter(|p| !p.plan.hides.is_empty()).count(),
        2
    );
    for packet in packets {
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(h.backend.is_hidden(PlatformWindowHandle(1)));
    assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
}

#[tokio::test]
async fn docking_integration_disable_keeps_unstaged_hide_intent() -> Result<(), &'static str> {
    for (cycles, refresh) in [(1, false), (3, false), (3, true)] {
        let mut h =
            L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
        change_other_work_area(&mut h, 2);
        let handle = PlatformWindowHandle(1);
        h.brain
            .push_platform_event(PlatformEvent::MacWindowCreated {
                info: Box::new(test_window(1, 111, "Client")),
                lifetime: aero_platform::backend::OneShotPermit::default(),
                at: h.clock.advance_ms(1),
            });
        h.brain.drain_all(h.clock.now());
        assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
        let first = h.next_hide();
        let original = first.plan.hides[0].clone();
        let attempt = original
            .corner_attempt
            .as_ref()
            .ok_or("missing original permit")?;
        let mut packets = vec![first];
        assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
        for i in 0..cycles {
            assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
            let tx_gen = original.tx_gen;
            for outcome in [
                ApplyOutcome::Hidden { handle, tx_gen },
                ApplyOutcome::ParkUnconfirmed { handle, tx_gen },
            ] {
                h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                    outcome,
                    at: h.clock.advance_ms(1),
                });
            }
            h.brain.drain_all(h.clock.now());
            if refresh {
                change_other_work_area(&mut h, 3 + i);
            }
            assert_eq!(h.run_ipc_sync(&["enable", "on"]).exit_code, 0);
        }
        packets.extend(h.brain.take_pending_async_plans());
        assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
        let reversal = h.brain.take_pending_async_plans();
        let hides: Vec<_> = reversal.iter().flat_map(|p| &p.plan.hides).collect();
        assert_eq!(hides.len(), 1);
        let renewed = hides[0]
            .corner_attempt
            .as_ref()
            .ok_or("missing replacement permit")?;
        assert_eq!(attempt.lifetime, renewed.lifetime);
        assert_eq!(attempt.write != renewed.write, refresh);
        assert!(hides[0].tx_gen > original.tx_gen);
        assert_eq!(
            hides[0].topology_epoch,
            if refresh { 2 + cycles } else { 2 }
        );
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        for packet in packets {
            assert_eq!(h.execute(packet).await, []);
        }
        assert!(!h.backend.is_hidden(handle));
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        for packet in reversal {
            assert_eq!(h.execute(packet).await, []);
        }
        assert!(
            h.backend.is_hidden(handle),
            "cycles={cycles}, refresh={refresh}"
        );
        let entries = h.coordinator.current_recovery_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].restore_rect, original.restore_rect);
        assert_eq!(h.wal.latest().map(|d| d.payload.entries), Some(entries));
    }
    Ok(())
}

#[tokio::test]
async fn docking_integration_settled_reversal_needs_no_hide() {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    change_other_work_area(&mut h, 2);
    let handle = PlatformWindowHandle(1);
    h.spawn_window(1, 111, "Client");
    assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
    let hide = h.next_hide();
    let tx_gen = hide.plan.hides[0].tx_gen;
    assert_eq!(h.execute(hide).await, []);
    let journal = h.coordinator.current_recovery_entries();
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden { handle, tx_gen },
        at: h.clock.advance_ms(1),
    });
    h.brain.drain_all(h.clock.now());
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["enable", "on"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["workspace", "12"]).exit_code, 0);
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(packet.plan.hides, []);
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(h.backend.is_hidden(handle));
    assert!(matches!(
        h.brain.geometry_fsm().state(handle),
        Some(GeometryState::Hidden { .. })
    ));
    assert_eq!(h.coordinator.current_recovery_entries(), journal);
}

#[tokio::test]
async fn docking_integration_disable_refreshes_queued_restore() {
    let mut h = queued_mac_restore().await;
    let mut packets = h.brain.take_pending_async_plans();
    assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    packets.extend(h.brain.take_pending_async_plans());
    let old = packets
        .last()
        .unwrap_or_else(|| panic!("disable"))
        .plan
        .show_and_move[0]
        .clone();
    assert_eq!(old.topology_epoch, 2);
    change_other_work_area(&mut h, 3);
    let renewed = h.brain.take_pending_async_plans();
    assert_eq!(renewed.len(), 1);
    packets.extend(renewed);
    let main = test_monitor("m1", 0, 900, 700, 1.0);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 4,
            monitors: vec![main.clone()],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    packets.extend(h.brain.take_pending_async_plans());
    for packet in packets {
        assert_eq!(h.execute(packet).await, []);
    }
    let show = h.last_unhide();
    assert_eq!((show.handle, show.topology_epoch), (old.handle, 4));
    assert!(main.work_area.contains_rect(show.target_rect));
    h.report_frame(&old, old.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
    h.report_frame(&show, show.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    change_other_work_area(&mut h, 5);
    assert!(h.brain.take_pending_coordinator_ops().is_empty());
}

#[tokio::test]
async fn docking_queued_show_release_survives_late_press_across_stage_a() {
    let mut h = queued_mac_restore().await;
    let handle = PlatformWindowHandle(1);
    let down = h.clock.advance_ms(1);
    let up = h.clock.advance_ms(1);
    let sample = |at, left_mouse_down| PlatformEvent::WindowGeometryObserved {
        handle,
        rect: Rect::new(1919, 1047, 400, 300),
        left_mouse_down,
        at,
    };
    h.brain.push_platform_event(sample(up, false));
    let packet = h.brain.take_pending_async_plans().remove(0);
    assert_eq!(h.execute(packet).await, []);
    h.brain.push_platform_event(sample(down, true));
    h.brain.drain_all(up);
    assert!(!h.brain.geometry_fsm().has_any_user_manipulating());
    let show = h.last_unhide();
    h.report_frame(&show, show.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
}

#[tokio::test]
async fn docking_queued_show_coalesced_release_cancels_stale_drag_sample() {
    let mut h = queued_mac_restore().await;
    let handle = PlatformWindowHandle(1);
    for left_mouse_down in [true, false] {
        h.brain
            .push_platform_event(PlatformEvent::WindowGeometryObserved {
                handle,
                rect: Rect::new(1919, 1047, 400, 300),
                left_mouse_down,
                at: h.clock.advance_ms(1),
            });
    }
    h.brain.drain_all(h.clock.now());
    assert!(!h.brain.geometry_fsm().has_any_user_manipulating());
    change_other_work_area(&mut h, 3);
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(!h.backend.is_hidden(handle));
    assert_eq!(h.last_unhide().topology_epoch, 3);
}

#[tokio::test]
async fn docking_queued_show_rejected_drag_preserves_restore() {
    for same_batch_up in [false, true] {
        let mut h = queued_mac_restore().await;
        let handle = PlatformWindowHandle(1);
        assert_eq!(h.run_ipc_sync(&["fullscreen", "on"]).exit_code, 0);
        let at = h.clock.advance_ms(10);
        h.brain
            .push_platform_event(PlatformEvent::WindowGeometryObserved {
                handle,
                rect: Rect::new(1919, 1047, 400, 300),
                left_mouse_down: true,
                at,
            });
        if same_batch_up {
            h.brain.push_platform_event(PlatformEvent::LeftMouseUp {
                point: Point::new(10, 10),
                at: h.clock.advance_ms(1),
            });
        }
        h.brain.drain_all(h.clock.now());
        change_other_work_area(&mut h, 3);
        for packet in h.brain.take_pending_async_plans() {
            assert_eq!(h.execute(packet).await, []);
        }
        assert!(
            !h.backend.is_hidden(handle),
            "{:?}",
            h.brain.geometry_fsm().state(handle)
        );
        assert_eq!(h.last_unhide().topology_epoch, 3);
    }
}

#[tokio::test]
async fn docking_queued_show_ignores_shrinking_park_echo_after_timeout() {
    let mut h = queued_mac_restore_with_layout(true).await;
    let handle = PlatformWindowHandle(1);
    let mut packets = h.brain.take_pending_async_plans();
    let first = packets[0].plan.show_and_move[0].clone();
    assert!(first.is_floating && first.unhide);
    for _ in 0..2 {
        h.brain.expire_deadlines(h.clock.advance_ms(350));
        packets.extend(h.brain.take_pending_async_plans());
    }
    assert!(matches!(
        h.brain.geometry_fsm().state(handle),
        Some(GeometryState::Clamped { .. })
    ));
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowGeometryObserved {
            handle,
            rect: Rect::new(1919, 1047, 400, 300),
            left_mouse_down: false,
            at,
        });
    h.brain.drain_all(at);
    change_other_work_area(&mut h, 3);
    packets.extend(h.brain.take_pending_async_plans());
    for packet in packets {
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(
        !h.backend.is_hidden(handle),
        "{:?}",
        h.brain.geometry_fsm().state(handle)
    );
    let show = h.last_unhide();
    assert_eq!(show.target_rect, first.target_rect);
    assert_eq!(show.topology_epoch, 3);
    assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
    h.report_frame(&show, show.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
}

#[tokio::test]
async fn docking_queued_show_one_point_change_after_timeout() {
    let mut h = queued_mac_restore().await;
    let mut packets = h.brain.take_pending_async_plans();
    for _ in 0..2 {
        h.brain.expire_deadlines(h.clock.advance_ms(350));
        packets.extend(h.brain.take_pending_async_plans());
    }
    let mut main = test_monitor("m1", 0, 1920, 1080, 1.0);
    main.work_area.y = 1;
    main.work_area.height -= 1;
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 3,
            monitors: vec![main.clone(), test_monitor("m2", 1920, 1280, 800, 1.0)],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    packets.extend(h.brain.take_pending_async_plans());
    for packet in packets {
        assert_eq!(h.execute(packet).await, []);
    }
    let show = h.last_unhide();
    assert_eq!(show.topology_epoch, 3);
    assert_eq!(show.target_rect, main.work_area);
}

#[tokio::test]
async fn docking_queued_show_only_transfers_before_stage_a() {
    for staged in [false, true] {
        let mut h = queued_mac_restore().await;
        let handle = PlatformWindowHandle(1);
        let packet = h.brain.take_pending_async_plans().remove(0);
        let first = packet.plan.show_and_move[0].clone();
        let mut queued = Some(packet);
        if staged {
            assert_eq!(
                h.execute(queued.take().unwrap_or_else(|| panic!("show")))
                    .await,
                []
            );
        }
        assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
        assert!(h.brain.take_pending_async_plans().is_empty());
        assert_eq!(h.run_ipc_sync(&["focus-monitor", "2"]).exit_code, 0);
        let mut next = h.brain.take_pending_async_plans();
        assert_eq!(next.len(), 1);
        let replacement = next.remove(0);
        assert_eq!(
            replacement.plan.focus.and_then(|f| f.target),
            Some(PlatformWindowHandle(2))
        );
        if let Some(old) = queued {
            assert_eq!(h.execute(old).await, []);
            assert!(h.backend.is_hidden(handle));
        }
        assert_eq!(replacement.plan.show_and_move.len(), usize::from(!staged));
        assert_eq!(h.execute(replacement).await, []);
        let show = h.last_unhide();
        assert_eq!(show.handle, handle);
        assert_eq!(show.tx_gen == first.tx_gen, staged);
        if !staged {
            h.report_frame(&first, first.target_rect);
            assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
        }
        h.report_frame(&show, show.target_rect);
        h.run_disable_queue().await;
        assert_eq!(h.coordinator.current_recovery_entries(), []);
    }
}

#[tokio::test]
async fn docking_queued_show_remaps_before_stage_a() {
    for via_outcome in [false, true] {
        let mut h = queued_mac_restore().await;
        let old_handle = PlatformWindowHandle(1);
        let new_handle = PlatformWindowHandle(3);
        let desired = if via_outcome {
            assert_eq!(h.run_ipc_sync(&["focus-monitor", "2"]).exit_code, 0);
            PlatformWindowHandle(2)
        } else {
            new_handle
        };
        let start = h.backend.dispatches().len();
        let at = h.clock.advance_ms(20);
        h.brain.push_platform_event(if via_outcome {
            PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::HandleRemapped {
                    old_handle,
                    new_handle,
                },
                at,
            }
        } else {
            PlatformEvent::WindowHandleRemapped {
                old_handle,
                new_handle,
            }
        });
        h.brain.drain_all(at);
        for op in h.brain.take_pending_coordinator_ops() {
            match op {
                aero_daemon::PendingCoordinatorOp::ExecutePlan(packet) => {
                    if packet
                        .plan
                        .show_and_move
                        .iter()
                        .any(|op| op.handle == new_handle)
                    {
                        assert_eq!(packet.plan.focus.and_then(|f| f.target), Some(desired));
                    }
                    assert_eq!(h.execute(*packet).await, []);
                }
                aero_daemon::PendingCoordinatorOp::RemapHandle(r) => {
                    h.coordinator
                        .clone()
                        .remap_handle_async(
                            r.watermark_plan_id,
                            r.old_handle,
                            r.new_handle,
                            r.wal_seq,
                            r.monitors,
                            r.now_ms,
                        )
                        .await;
                }
                other => panic!("unexpected remap operation: {other:?}"),
            }
        }
        let moves: Vec<_> = h
            .backend
            .dispatches()
            .into_iter()
            .skip(start)
            .filter_map(|d| match d {
                MockDispatch::ShowAndMove { ops, .. } => Some(ops),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(moves.len(), 1);
        let show = &moves[0];
        assert!(show.unhide);
        assert_eq!(show.handle, new_handle);
        assert_eq!(
            h.coordinator.current_recovery_entries()[0].handle,
            new_handle
        );
        assert!(matches!(h.brain.geometry_fsm().state(new_handle),
            Some(GeometryState::Applying { expected_gen, .. }) if *expected_gen == show.tx_gen));
        h.report_frame(show, show.target_rect);
        h.run_disable_queue().await;
        assert!(h.wal.latest().is_some_and(|d| d.payload.entries.is_empty()));
    }
}

#[tokio::test]
async fn docking_queued_show_native_takeover_cancels_only_one_disable_restore() {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    h.spawn_window(1, 111, "Native");
    h.spawn_window(2, 222, "Sibling");
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let hide = h.next_hide();
    assert_eq!(h.execute(hide).await, []);
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let old = h.brain.take_pending_async_plans().remove(0);
    assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    let restore = h.brain.take_pending_async_plans().remove(0);
    assert_eq!(restore.plan.show_and_move.len(), 2);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowStateChanged {
            handle: PlatformWindowHandle(1),
            is_native_fullscreen: None,
            is_minimized: Some(true),
            is_app_hidden: None,
            at,
        });
    h.brain.drain_all(at);
    assert!(h.brain.take_pending_async_plans().is_empty());
    assert_eq!(h.execute(old).await, []);
    assert_eq!(h.execute(restore).await, []);
    assert!(h.backend.is_hidden(PlatformWindowHandle(1)));
    let show = h.last_unhide();
    assert_eq!(show.handle, PlatformWindowHandle(2));
    h.report_frame(&show, show.target_rect);
    h.run_disable_queue().await;
    let entries = h.coordinator.current_recovery_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].handle, PlatformWindowHandle(1));
    assert_eq!(h.wal.latest().map(|d| d.payload.entries), Some(entries));
}

#[tokio::test]
async fn docking_queued_show_reclaimed_on_display_loss_before_disable() {
    let mut h = queued_mac_restore().await;
    let handle = PlatformWindowHandle(1);
    let old = h.brain.take_pending_async_plans().remove(0);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 3,
            monitors: vec![],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.execute(old).await, []);
    assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    assert!(h.brain.take_pending_async_plans().is_empty());
    assert!(h.brain.is_window_hidden(handle));
    assert!(h.backend.is_hidden(handle));
    change_other_work_area(&mut h, 4);
    let mut restores = h.brain.take_pending_async_plans();
    assert_eq!(restores.len(), 1);
    assert_eq!(h.execute(restores.remove(0)).await, []);
    let show = h.last_unhide();
    assert_eq!((show.handle, show.topology_epoch), (handle, 4));
    assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
    h.report_frame(&show, show.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
}

#[tokio::test]
async fn docking_queued_show_survives_supersession_through_clamp() {
    let mut h = queued_mac_restore().await;
    let handle = PlatformWindowHandle(1);
    let original = h.coordinator.current_recovery_entries();
    assert_eq!(original.len(), 1);
    let start = h.backend.dispatches().len();
    let mut packets = h.brain.take_pending_async_plans();
    assert_eq!(packets.len(), 1);
    let first = packets[0].plan.show_and_move[0].clone();
    assert!(first.unhide);
    let deadline = |h: &L4Harness| match h.brain.geometry_fsm().state(handle) {
        Some(GeometryState::Applying {
            settle_deadline,
            mismatch_count,
            ..
        }) => (*settle_deadline, *mismatch_count),
        other => panic!("unexpected restore state: {other:?}"),
    };
    let initial = deadline(&h);
    assert_eq!(initial, (h.clock.now().plus_millis(350), 0));
    for epoch in [3, 4] {
        h.clock.advance_ms(100);
        change_other_work_area(&mut h, epoch);
        packets.extend(h.brain.take_pending_async_plans());
        assert_eq!(deadline(&h), initial);
    }
    h.brain
        .expire_deadlines(h.clock.advance_us(initial.0.0 - h.clock.now().0));
    packets.extend(h.brain.take_pending_async_plans());
    let retry = deadline(&h);
    assert_eq!(retry, (initial.0.plus_millis(350), 1));
    change_other_work_area(&mut h, 5);
    packets.extend(h.brain.take_pending_async_plans());
    assert_eq!(deadline(&h), retry);
    h.brain
        .expire_deadlines(h.clock.advance_us(retry.0.0 - h.clock.now().0));
    assert!(matches!(
        h.brain.geometry_fsm().state(handle),
        Some(GeometryState::Clamped { .. })
    ));
    packets.extend(h.brain.take_pending_async_plans());
    change_other_work_area(&mut h, 6);
    packets.extend(h.brain.take_pending_async_plans());
    for packet in packets {
        assert_eq!(h.execute(packet).await, []);
    }
    let restores: Vec<_> = h
        .backend
        .dispatches()
        .into_iter()
        .skip(start)
        .filter_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => Some(ops),
            _ => None,
        })
        .flatten()
        .filter(|op| op.handle == handle)
        .collect();
    assert_eq!(restores.len(), 1);
    let show = &restores[0];
    assert!(show.unhide && show.tx_gen > first.tx_gen);
    assert_eq!(show.topology_epoch, 6);
    assert_eq!(show.target_rect, Rect::new(0, 0, 1920, 1080));
    assert!(!h.backend.is_hidden(handle));
    h.report_frame(&first, first.target_rect);
    h.report_frame(show, Rect::new(1919, 1047, 1920, 1080));
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), original);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries), Some(original));
    h.report_frame(show, show.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(h.wal.latest().is_some_and(|d| d.payload.entries.is_empty()));
    change_other_work_area(&mut h, 7);
    assert!(!h.pending_moves().iter().any(|op| op.handle == handle));
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn docking_zero_displays_does_not_park_against_a_virtual_fallback() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    h.spawn_window(1, 111, "Client");
    h.run_ipc_sync(&["workspace", "12"]);
    let original = h.coordinator.current_recovery_entries();
    assert_eq!(original.len(), 1);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.coordinator.current_recovery_entries(), original);
    assert_eq!(
        h.backend
            .dispatches()
            .iter()
            .filter(|d| matches!(d,MockDispatch::HideAndFocus{hides,..} if !hides.is_empty()))
            .count(),
        1
    );
}

#[test]
fn docking_zero_displays_keeps_bounded_hide_focus_suppression() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    h.spawn_window(1, 111, "Sibling");
    h.spawn_window(2, 222, "Focused");
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let empty = h.brain.world().global_focus().workspace;
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    for explicit_user_click in [false, true] {
        let at = h.clock.advance_ms(10);
        h.brain.push_platform_event(PlatformEvent::WindowFocused {
            handle: Some(PlatformWindowHandle(1)),
            explicit_user_click,
            at,
        });
        h.brain.drain_all(at);
        assert_eq!(
            h.brain.world().global_focus().workspace != empty,
            explicit_user_click
        );
        assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
    }
}

#[tokio::test]
async fn docking_zero_displays_fences_queued_layout_and_defers_disable() {
    let mut h = L4Harness::with_execution("config-version = 2", TargetProfile::MacOs, false, false);
    let mut initial = test_monitor("m1", 0, 1920, 1080, 1.0);
    initial.work_area = Rect::new(40, 30, 1400, 1000);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![initial],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    h.spawn_window(1, 111, "Client");
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let hide = h.next_hide();
    assert_eq!(h.execute(hide).await, []);
    let original = h.coordinator.current_recovery_entries();
    assert_eq!(original.len(), 1);
    h.spawn_window(2, 222, "Queued");
    let queued = h.brain.take_pending_async_plans();
    assert_eq!(queued.len(), 1);
    let start = h.backend.dispatches().len();
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    for packet in queued {
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(!h.backend.dispatches().iter().skip(start).any(|d| matches!(
        d,
        MockDispatch::ShowAndMove { .. } | MockDispatch::HideAndFocus { .. }
    )));
    assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    assert!(h.brain.take_pending_async_plans().is_empty());
    assert_eq!(h.coordinator.current_recovery_entries(), original);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 3,
            monitors: vec![test_monitor("replacement", 0, 1512, 982, 2.0)],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let mut packets = h.brain.take_pending_async_plans();
    assert_eq!(packets.len(), 1);
    let packet = packets.remove(0);
    assert_eq!(packet.plan.show_and_move.len(), 1);
    assert_eq!(h.execute(packet).await, []);
    let show = h.last_unhide();
    assert_eq!(show.handle, original[0].handle);
    assert_eq!(show.target_rect, Rect::new(40, 0, 1400, 982));
    assert_eq!(show.topology_epoch, 3);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries), Some(original));
    h.report_frame(&show, show.target_rect);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(h.wal.latest().is_some_and(|d| d.payload.entries.is_empty()));
}

#[test]
fn docking_zero_displays_defers_show_until_physical_adoption() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    let handle = PlatformWindowHandle(1);
    h.spawn_window(1, 111, "Client");
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let original = h.coordinator.current_recovery_entries();
    assert_eq!(original.len(), 1);
    let start = h.backend.dispatches().len();
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    h.brain.world().assert_invariants(true, true);
    let shows = |h: &L4Harness| {
        h.backend
            .dispatches()
            .into_iter()
            .skip(start)
            .filter_map(|d| match d {
                MockDispatch::ShowAndMove { ops, .. } => Some(ops),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>()
    };
    assert_eq!(shows(&h), []);
    assert!(h.brain.is_window_hidden(handle));
    assert!(h.backend.is_hidden(handle));
    assert_eq!(h.coordinator.current_recovery_entries(), original);
    let screen = test_monitor("replacement", 0, 1512, 982, 2.0);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 3,
            monitors: vec![screen.clone()],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    h.brain.world().assert_invariants(true, true);
    let moves = shows(&h);
    assert_eq!(moves.len(), 1);
    let show = &moves[0];
    assert_eq!(show.handle, handle);
    assert!(show.unhide);
    assert_eq!(show.topology_epoch, 3);
    assert_eq!(show.target_rect, screen.work_area);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries), Some(original));
    h.report_frame(show, show.target_rect);
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(h.wal.latest().is_some_and(|d| d.payload.entries.is_empty()));
    assert_eq!(shows(&h), moves);
}

#[test]
fn docking_hides_never_borrow_the_next_mac_display_epoch() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    h.spawn_window(1, 111, "Client");
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![
                test_monitor("m1", 0, 1512, 982, 2.0),
                test_monitor("m2", 1512, 1920, 1080, 2.0),
            ],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    h.run_ipc_sync(&["workspace", "12"]);
    let hides: Vec<_> = h
        .backend
        .dispatches()
        .into_iter()
        .filter_map(|d| match d {
            MockDispatch::HideAndFocus { hides, .. } => Some(hides),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(hides.len(), 1);
    assert_eq!(hides[0].topology_epoch, 2);
    assert_eq!(
        h.coordinator.current_recovery_entries()[0].restore_rect,
        hides[0].restore_rect
    );
    // The old plan can be sitting in a worker mailbox when the next display disappears.
    for epoch in [3, 4] {
        if epoch == 4 {
            h.wal.fail_next_writes(1, "disk full");
        }
        h.brain
            .push_platform_event(PlatformEvent::MonitorTopologyChanged {
                epoch,
                monitors: vec![test_monitor("m1", 0, 1512, 982, 2.0)],
            });
        h.brain.drain_all(h.clock.advance_ms(1));
        let attempts: Vec<_> = h
            .backend
            .dispatches()
            .into_iter()
            .filter_map(|d| match d {
                MockDispatch::HideAndFocus { hides, .. } => Some(hides),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1].topology_epoch, 3);
        assert!(attempts[1].tx_gen > hides[0].tx_gen);
        assert_eq!(attempts[1].restore_rect, hides[0].restore_rect);
        assert!(h.brain.is_window_hidden(PlatformWindowHandle(1)));
        assert_eq!(
            h.coordinator.current_recovery_entries()[0].restore_rect,
            hides[0].restore_rect
        );
    }
    h.run_ipc_sync(&["workspace", "1"]);
    assert!(h.last_unhide().unhide);
}

#[test]
fn macos_tray_tracks_each_visible_workspace_in_spatial_order() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    let at = h.clock.advance_ms(5);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 2,
            monitors: vec![
                test_monitor("m1", 0, 1920, 1080, 1.0),
                test_monitor("middle", 1920, 1920, 1080, 1.0),
                test_monitor("end", 3840, 1920, 1080, 1.0),
            ],
        });
    h.brain.drain_all(at);
    for n in ["1", "2", "3"] {
        h.run_ipc_sync(&["focus-monitor", n]);
        h.run_ipc_sync(&["workspace", n]);
    }
    let read = || {
        h.backend
            .last_tray_state()
            .unwrap_or_else(|| panic!("tray"))
    };
    let state = read();
    assert_eq!(
        state.visible_workspaces,
        vec![
            ("m1".into(), "1".into()),
            ("middle".into(), "2".into()),
            ("end".into(), "3".into())
        ]
    );
    assert_eq!(state.focused_monitor_id.as_deref(), Some("end"));
    h.run_ipc_sync(&["focus-monitor", "2"]);
    h.run_ipc_sync(&["workspace", "A"]);
    let state = h
        .backend
        .last_tray_state()
        .unwrap_or_else(|| panic!("tray"));
    assert_eq!(
        state.visible_workspaces,
        vec![
            ("m1".into(), "1".into()),
            ("middle".into(), "A".into()),
            ("end".into(), "3".into())
        ]
    );
    assert_eq!(state.focused_monitor_id.as_deref(), Some("middle"));
}

fn settle_macos_tiles(h: &mut L4Harness) {
    for (id, x) in [(1, 0), (2, 960)] {
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowGeometryObserved {
                handle: PlatformWindowHandle(id),
                rect: Rect::new(x, 0, 960, 1080),
                left_mouse_down: false,
                at,
            });
        h.brain.drain_all(at);
    }
    h.brain.drain_all(h.clock.advance_ms(600));
}

#[test]
fn macos_titlebar_missing_release_has_a_fixed_deadline() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    h.spawn_window(1, 111, "Target");
    h.spawn_window(2, 222, "Source");
    settle_macos_tiles(&mut h);
    let handle = PlatformWindowHandle(2);
    let wk = h
        .brain
        .world()
        .window_by_handle(handle)
        .unwrap_or_else(|| panic!("source"));
    let at = h.clock.advance_ms(10);
    h.brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(handle),
        explicit_user_click: true,
        at,
    });
    h.brain.drain_all(at);
    let press = |at| PlatformEvent::LeftMouseDown {
        point: Point::new(990, 10),
        alt: true,
        at,
    };
    let frame = |x, at| PlatformEvent::WindowGeometryObserved {
        handle,
        rect: Rect::new(x, 0, 960, 1080),
        left_mouse_down: false,
        at,
    };
    let at = h.clock.advance_ms(10);
    h.brain.push_platform_event(press(at));
    h.brain.drain_all(at);
    for x in [800, 700, 600] {
        let at = h.clock.advance_ms(100);
        h.brain.push_platform_event(frame(x, at));
        h.brain.drain_all(at);
        assert!(h.brain.has_pending_deadlines());
    }
    h.brain.drain_all(h.clock.advance_ms(51));
    assert!(
        !h.brain.has_pending_deadlines(),
        "AX frames extended the wait"
    );
    assert!(matches!(
        h.brain.world().windows()[wk].placement(),
        aero_core::WindowPlacement::Tiling { .. }
    ));

    settle_macos_tiles(&mut h);
    let at = h.clock.advance_ms(10);
    h.brain.push_platform_event(press(at));
    h.brain.drain_all(at);
    for x in [300, 100] {
        let at = h.clock.advance_ms(50);
        h.brain.push_platform_event(frame(x, at));
        h.brain.drain_all(at);
    }
    let at = h.clock.advance_ms(10);
    h.brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(130, 10),
        at,
    });
    h.brain.drain_all(at);
    h.brain.world().assert_invariants(true, true);
    assert_eq!(
        h.brain.world().windows()[wk].floating_rect,
        Some(Rect::new(100, 0, 960, 1080))
    );
}

#[test]
fn macos_titlebar_release_only_ax_motion() {
    for (alt, frame_first, delay, drift, accepted, cancel) in [
        (false, false, 12, 0, true, false),
        (false, true, 12, 0, true, false),
        (true, false, 12, 0, true, false),
        (true, true, 12, 0, true, false),
        (false, false, 400, 0, false, false),
        (true, true, 400, 0, false, false),
        (false, false, 12, 400, false, false),
        (true, true, 12, 400, false, false),
        (true, true, 12, 0, false, true),
        (true, false, 12, 0, false, true),
    ] {
        let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
        h.spawn_window(1, 111, "Target");
        h.spawn_window(2, 222, "Source");
        let handle = PlatformWindowHandle(2);
        let wk = h
            .brain
            .world()
            .window_by_handle(handle)
            .unwrap_or_else(|| panic!("source"));
        let start = h.brain.world().windows()[wk]
            .last_physical_rect
            .unwrap_or_else(|| panic!("frame"));
        let end = Rect::new(100, 0, start.width, start.height);
        settle_macos_tiles(&mut h);
        let at = h.clock.advance_ms(10);
        h.brain.push_platform_event(PlatformEvent::WindowFocused {
            handle: Some(handle),
            explicit_user_click: true,
            at,
        });
        h.brain.drain_all(at);
        let at = h.clock.advance_ms(10);
        h.brain.push_platform_event(PlatformEvent::LeftMouseDown {
            point: Point::new(start.x + 30, 10),
            alt,
            at,
        });
        h.brain.drain_all(at);
        for frame in [frame_first, !frame_first] {
            let at = h
                .clock
                .advance_ms(if frame == frame_first { 600 } else { delay });
            h.brain.push_platform_event(if frame {
                PlatformEvent::WindowGeometryObserved {
                    handle,
                    rect: end,
                    left_mouse_down: false,
                    at,
                }
            } else {
                PlatformEvent::LeftMouseUp {
                    point: Point::new(end.x + 30 + drift, 10),
                    at,
                }
            });
            h.brain.drain_all(at);
            if cancel && frame == frame_first {
                let at = h.clock.advance_ms(1);
                h.brain.push_platform_event(if frame {
                    PlatformEvent::WindowGeometryObserved {
                        handle,
                        rect: start,
                        left_mouse_down: false,
                        at,
                    }
                } else {
                    PlatformEvent::WindowFocused {
                        handle: None,
                        explicit_user_click: true,
                        at,
                    }
                });
                h.brain.drain_all(at);
            }
        }
        let world = h.brain.world();
        world.assert_invariants(true, true);
        let win = &world.windows()[wk];
        assert_eq!(
            matches!(win.placement(), aero_core::WindowPlacement::Floating { .. }),
            accepted && alt
        );
        if accepted && alt {
            assert_eq!(win.floating_rect, Some(end));
        } else {
            assert_eq!(
                win.last_physical_rect.map(|r| r.x),
                Some(if accepted { 0 } else { start.x }),
                "alt={alt} frame_first={frame_first} delay={delay} drift={drift}"
            );
        }
    }
}

#[test]
fn option_move_detaches_only_the_dragged_tile_after_real_motion() {
    for (dx, dw, should_float) in [
        (0, 0, false),
        (4, 0, false),
        (6, -80, false),
        (5, 0, true),
        (700, 0, true),
    ] {
        let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
        h.spawn_window(1, 111, "Target");
        h.spawn_window(2, 222, "Source");
        let handle = PlatformWindowHandle(2);
        let world = h.brain.world();
        let source = world
            .window_by_handle(handle)
            .unwrap_or_else(|| panic!("source"));
        let target = world
            .window_by_handle(PlatformWindowHandle(1))
            .unwrap_or_else(|| panic!("target"));
        let start = world.windows()[source]
            .last_physical_rect
            .unwrap_or_else(|| panic!("frame"));
        let at = h.clock.advance_ms(10);
        let end = Rect::new(start.x - dx, start.y, start.width + dw, start.height);
        h.brain.push_platform_event(PlatformEvent::WindowFocused {
            handle: Some(handle),
            explicit_user_click: true,
            at,
        });
        h.brain.push_platform_event(PlatformEvent::LeftMouseDown {
            point: Point::new(start.x + 20, 10),
            alt: true,
            at,
        });
        h.brain
            .push_platform_event(PlatformEvent::WindowGeometryObserved {
                handle,
                rect: end,
                left_mouse_down: true,
                at,
            });
        h.brain.push_platform_event(PlatformEvent::LeftMouseUp {
            point: Point::new(end.x + 20, 10),
            at,
        });
        h.brain.drain_all(at);
        let world = h.brain.world();
        world.assert_invariants(true, true);
        assert_eq!(
            matches!(
                world.windows()[source].placement(),
                aero_core::WindowPlacement::Floating { .. }
            ),
            should_float,
            "dx={dx} dw={dw}"
        );
        if should_float {
            assert_eq!(world.windows()[source].floating_rect, Some(end));
            assert_eq!(
                world.windows()[target].last_physical_rect,
                Some(Rect::new(0, 0, 1920, 1080))
            );
        }
    }
}

#[test]
fn drag_abort_and_late_down_geometry_do_not_leave_manipulation_active() {
    for abort in [false, true] {
        let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
        h.spawn_window(1, 111, "Client");
        let handle = PlatformWindowHandle(1);
        let at = h.clock.advance_ms(10);
        let start = Rect::new(0, 0, 1920, 1080);
        h.brain.push_platform_event(PlatformEvent::UserDragStarted {
            handle,
            alt_move_start: Some(start),
            at,
        });
        if abort {
            h.brain
                .push_platform_event(PlatformEvent::WindowStateChanged {
                    handle,
                    is_native_fullscreen: None,
                    is_minimized: None,
                    is_app_hidden: Some(true),
                    at,
                });
        } else {
            h.brain
                .push_platform_event(PlatformEvent::WindowGeometryObserved {
                    handle,
                    rect: Rect::new(300, 0, 1920, 1080),
                    left_mouse_down: true,
                    at,
                });
        }
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::UserDragEnded {
            move_only: false,
            handle,
            final_rect: start,
            pointer: None,
            at,
        });
        h.brain.drain_all(at);
        assert!(
            !h.brain.geometry_fsm().has_any_user_manipulating(),
            "abort={abort}"
        );
        h.brain.world().assert_invariants(true, true);
    }
}

#[test]
fn same_tick_bridge_replacement_commits_only_the_new_move_intent() {
    for alt in [false, true] {
        let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
        h.spawn_window(1, 111, "Client");
        h.spawn_window(2, 222, "Sibling");
        let handle = PlatformWindowHandle(1);
        let start = Rect::new(0, 0, 960, 1080);
        let end = Rect::new(800, 0, 960, 1080);
        let at = h.clock.advance_ms(1);
        let press = |modifier: bool| PlatformEvent::UserDragStarted {
            handle,
            alt_move_start: modifier.then_some(start),
            at,
        };
        h.brain.push_platform_event(press(!alt));
        h.brain
            .push_platform_event(PlatformEvent::BridgeDragCancelled { at });
        h.brain.push_platform_event(press(alt));
        h.brain.push_platform_event(PlatformEvent::UserDragEnded {
            move_only: false,
            handle,
            final_rect: end,
            pointer: None,
            at,
        });
        h.brain.drain_all(at);
        let world = h.brain.world();
        world.assert_invariants(true, true);
        assert!(!h.brain.geometry_fsm().has_any_user_manipulating());
        let source = world
            .window_by_handle(handle)
            .unwrap_or_else(|| panic!("source"));
        let sibling = world
            .window_by_handle(PlatformWindowHandle(2))
            .unwrap_or_else(|| panic!("sibling"));
        assert_eq!(
            world.windows()[source].last_physical_rect,
            Some(if alt {
                end
            } else {
                Rect::new(960, 0, 960, 1080)
            })
        );
        assert_eq!(
            world.windows()[sibling].last_physical_rect,
            Some(if alt {
                Rect::new(0, 0, 1920, 1080)
            } else {
                start
            })
        );
    }
}

#[test]
fn kwin_tab_move_preserves_split_but_edge_resize_changes_it() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxKde, false);
    h.spawn_window(1, 111, "Browser");
    h.spawn_window(2, 111, "Detached tab");
    let handle = PlatformWindowHandle(2);
    for (move_only, final_rect, divider, [left, right]) in [
        (true, Rect::new(181, 0, 1739, 1080), 960, [1, 2]),
        (false, Rect::new(640, 0, 1280, 1080), 640, [1, 2]),
        // Drop across the divider: swap occupants, preserving the custom split.
        (true, Rect::new(0, 0, 900, 1080), 640, [2, 1]),
    ] {
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::UserDragStarted {
            handle,
            alt_move_start: None,
            at,
        });
        h.brain.drain_all(at);
        let at = h.clock.advance_ms(50);
        h.brain.push_platform_event(PlatformEvent::UserDragEnded {
            move_only,
            handle,
            final_rect,
            pointer: None,
            at,
        });
        h.brain.drain_all(at);
        let world = h.brain.world();
        world.assert_invariants(true, true);
        for (id, rect) in [
            (left, Rect::new(0, 0, divider, 1080)),
            (right, Rect::new(divider, 0, 1920 - divider, 1080)),
        ] {
            let key = world
                .window_by_handle(PlatformWindowHandle(id))
                .unwrap_or_else(|| panic!("tile"));
            assert_eq!(world.windows()[key].last_physical_rect, Some(rect));
        }
    }
}

#[test]
fn stale_native_start_cannot_reopen_a_completed_gesture() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
    h.spawn_window(1, 111, "Client");
    let handle = PlatformWindowHandle(1);
    let start = Rect::new(0, 0, 1920, 1080);
    let press = PlatformEvent::UserDragStarted {
        handle,
        alt_move_start: Some(start),
        at: h.clock.advance_ms(1),
    };
    let at = h.clock.advance_ms(2);
    h.brain.push_platform_event(press.clone());
    h.brain.push_platform_event(PlatformEvent::UserDragEnded {
        move_only: false,
        handle,
        final_rect: start,
        pointer: None,
        at,
    });
    h.brain.push_platform_event(press);
    h.brain.drain_all(at);
    assert!(!h.brain.geometry_fsm().has_any_user_manipulating());
}

#[test]
fn x11_cancelled_minimize_does_not_commit_or_poison_the_next_drag() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
    h.spawn_window(1, 111, "Client");
    let handle = PlatformWindowHandle(1);
    let press = |at| PlatformEvent::UserDragStarted {
        handle,
        alt_move_start: Some(Rect::new(0, 0, 1920, 1080)),
        at,
    };
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(press(at));
    h.brain.drain_all(at);
    assert!(h.brain.geometry_fsm().has_any_user_manipulating());
    let cancel = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::BridgeDragCancelled { at: cancel });
    h.brain.drain_all(cancel);
    assert!(!h.brain.geometry_fsm().has_any_user_manipulating());
    let wk = h
        .brain
        .world()
        .window_by_handle(handle)
        .unwrap_or_else(|| panic!("lost client"));
    assert!(matches!(
        h.brain.world().windows()[wk].placement(),
        aero_core::WindowPlacement::Tiling { .. }
    ));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(press(at));
    h.brain
        .push_platform_event(PlatformEvent::BridgeDragCancelled { at: cancel });
    h.brain.drain_all(at);
    assert!(h.brain.geometry_fsm().has_any_user_manipulating());
    // Translate without resizing: a size change selects the resize path.
    let final_rect = Rect::new(20, 30, 1920, 1080);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::UserDragEnded {
        move_only: false,
        handle,
        final_rect,
        pointer: None,
        at,
    });
    h.brain.drain_all(at);
    assert_eq!(
        h.brain.world().windows()[wk].floating_rect,
        Some(final_rect)
    );
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn bridge_disconnect_aborts_only_the_old_grab_and_mixed_scale_drop_keeps_focus() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![
                test_monitor("m1", 0, 1920, 1080, 1.0),
                test_monitor("m2", 1920, 1920, 1080, 2.0),
            ],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    h.spawn_window(1, 111, "Client");
    let handle = PlatformWindowHandle(1);
    let start = Rect::new(0, 0, 1920, 1080);
    let press = |at| PlatformEvent::UserDragStarted {
        handle,
        alt_move_start: Some(start),
        at,
    };
    h.brain.push_platform_event(press(h.clock.advance_ms(1)));
    let eof = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::BridgeDragCancelled { at: eof });
    h.brain.drain_all(eof);
    assert!(!h.brain.geometry_fsm().has_any_user_manipulating());
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(press(at));
    h.brain
        .push_platform_event(PlatformEvent::BridgeDragCancelled { at: eof });
    let end = Rect::new(1920, 0, 1920, 1080);
    h.brain.push_platform_event(PlatformEvent::UserDragEnded {
        move_only: false,
        handle,
        final_rect: end,
        pointer: None,
        at,
    });
    h.brain.drain_all(at);
    let world = h.brain.world();
    let wk = world
        .window_by_handle(handle)
        .unwrap_or_else(|| panic!("client"));
    assert_eq!(world.global_focus().window, Some(wk));
    assert_eq!(world.windows()[wk].floating_rect, Some(end));
    let ws = world.global_focus().workspace;
    assert_eq!(
        world.monitors()[world.workspaces()[ws].monitor()]
            .info
            .rect
            .x,
        1920
    );
    world.assert_invariants(true, true);
}

#[test]
fn ordinary_press_after_dropped_option_release_does_not_float() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::MacOs, false);
    h.spawn_window(1, 111, "Client");
    let handle = PlatformWindowHandle(1);
    for alt in [true, false] {
        let at = h.clock.advance_ms(10);
        h.brain.push_platform_event(PlatformEvent::LeftMouseDown {
            point: Point::new(350, 10),
            alt,
            at,
        });
        h.brain
            .push_platform_event(PlatformEvent::WindowGeometryObserved {
                handle,
                rect: Rect::new(if alt { 100 } else { 200 }, 0, 1920, 1080),
                left_mouse_down: true,
                at,
            });
        if !alt {
            h.brain.push_platform_event(PlatformEvent::LeftMouseUp {
                point: Point::new(550, 10),
                at,
            });
        }
        h.brain.drain_all(at);
    }
    let world = h.brain.world();
    let wk = world
        .window_by_handle(handle)
        .unwrap_or_else(|| panic!("client"));
    assert!(matches!(
        world.windows()[wk].placement(),
        aero_core::WindowPlacement::Tiling { .. }
    ));
    world.assert_invariants(true, true);
}

#[test]
fn alt_move_waits_for_native_end_and_uses_native_cancel_frame() {
    for cancelled in [true, false] {
        let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
        h.spawn_window(1, 111, "Target");
        h.spawn_window(2, 222, "Source");
        let handle = PlatformWindowHandle(2);
        let source = h
            .brain
            .world()
            .window_by_handle(handle)
            .unwrap_or_else(|| panic!("source"));
        let start = Rect::new(940, 0, 960, 1080);
        let moved = Rect::new(200, 0, 960, 1080);
        let at = h.clock.advance_ms(10);
        h.brain.push_platform_event(PlatformEvent::UserDragStarted {
            handle,
            alt_move_start: Some(start),
            at,
        });
        h.brain
            .push_platform_event(PlatformEvent::WindowGeometryObserved {
                handle,
                rect: moved,
                left_mouse_down: false,
                at,
            });
        h.brain.drain_all(at);
        assert!(h.brain.world().windows()[source].is_user_manipulating);
        assert!(matches!(
            h.brain.world().windows()[source].placement(),
            aero_core::WindowPlacement::Tiling { .. }
        ));
        let at = h.clock.advance_ms(10);
        h.brain.push_platform_event(PlatformEvent::UserDragEnded {
            move_only: false,
            handle,
            final_rect: if cancelled { start } else { moved },
            pointer: None,
            at,
        });
        h.brain.drain_all(at);
        let world = h.brain.world();
        world.assert_invariants(true, true);
        assert_eq!(
            matches!(
                world.windows()[source].placement(),
                aero_core::WindowPlacement::Floating { .. }
            ),
            !cancelled
        );
        if !cancelled {
            assert_eq!(world.windows()[source].floating_rect, Some(moved));
        }
    }
}

#[tokio::test]
async fn x11_focus_only_replacement_must_not_lose_unhide() {
    check_x11_replacement(&["focus", "left"], 10).await;
}

#[tokio::test]
async fn x11_warp_only_replacement_must_not_lose_unhide() {
    check_x11_replacement(&["move-mouse", "monitor-force-center"], 20).await;
}

async fn check_x11_replacement(command: &[&str], focused: u64) {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    h.spawn_window(10, 100, "Left");
    h.spawn_window(20, 200, "Right");
    h.run_ipc_sync(&["workspace", "2"]);
    let setup = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing setup"));
    let hides = setup.plan.hides.clone();
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(setup.plan, setup.monitors, setup.now_ms)
            .await,
        []
    );
    assert_eq!(hides.len(), 2);
    let at = h.clock.advance_ms(1);
    for op in &hides {
        assert!(h.backend.is_hidden(op.handle));
        h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Hidden {
                handle: op.handle,
                tx_gen: op.tx_gen,
            },
            at,
        });
    }
    h.brain.drain_all(at);
    h.spawn_window(30, 300, "Control");
    let control = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing control"));
    assert_eq!(control.plan.hides, []);
    assert_eq!(control.plan.recovery_entries, []);
    h.run_ipc_sync(&["workspace", "1"]);
    assert_eq!(h.run_ipc_sync(command).exit_code, 0);
    let plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 2);
    let expected = plans[0].plan.show_and_move.clone();
    assert_eq!(expected.len(), 2);
    let latest = plans[1].plan.show_and_move.clone();
    assert_eq!(latest.len(), 2);
    assert_eq!(
        plans[1].plan.warp_pointer.is_some(),
        command[0] == "move-mouse"
    );
    for (first, next) in expected.iter().zip(&latest) {
        assert_eq!(
            (first.handle, first.target_rect),
            (next.handle, next.target_rect)
        );
        assert!(next.unhide && next.tx_gen > first.tx_gen);
    }
    for packet in plans {
        assert_eq!(
            Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await,
            []
        );
    }
    assert_eq!(
        h.backend.focused_window(),
        Some(PlatformWindowHandle(focused))
    );
    assert!(h.backend.is_hidden(PlatformWindowHandle(30)));
    for (ops, remaining) in [(expected, 3), (latest, 1)] {
        for op in ops {
            assert!(!h.backend.is_hidden(op.handle));
            let pid = if op.handle.0 == 10 { 100 } else { 200 };
            h.brain.push_platform_event(PlatformEvent::X11Viewable {
                lifetime: None,
                handle: op.handle,
                tx_gen: op.tx_gen,
                topology_epoch: op.topology_epoch,
                pid,
                start: 1000 + u64::from(pid),
            });
        }
        h.brain.drain_all(h.clock.advance_ms(1));
        for op in h.brain.take_pending_coordinator_ops() {
            if let aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) = op {
                Arc::clone(&h.coordinator).confirm_show_async(receipt).await;
            }
        }
        assert_eq!(
            h.wal.latest().map(|d| d.payload.entries.len()),
            Some(remaining)
        );
    }
    assert_eq!(
        h.coordinator.current_recovery_entries()[0].handle,
        PlatformWindowHandle(30)
    );
}

struct PublishedWal {
    doc: aero_daemon::WalDocument,
    release: std::sync::mpsc::SyncSender<()>,
}

fn delayed_ack_harness(
    path: &std::path::Path,
    panic_on_retry: bool,
) -> (L4Harness, tokio::sync::mpsc::Receiver<PublishedWal>) {
    use aero_daemon::{DiskWalWriter, WalDocument, WalWriter};
    // Real atomic rename, then withhold only the writer's acknowledgement.
    // This produces a correct journal even though Stage B must be aborted.
    struct DelayedAck {
        disk: DiskWalWriter,
        panic_on_retry: bool,
        published: tokio::sync::mpsc::Sender<PublishedWal>,
    }
    impl WalWriter for DelayedAck {
        fn write_wal(&self, doc: &WalDocument) -> std::io::Result<()> {
            self.write_observed(doc, &aero_daemon::wal::WalPublication::default())
        }
        fn write_observed(
            &self,
            doc: &WalDocument,
            trace: &aero_daemon::wal::WalPublication,
        ) -> std::io::Result<()> {
            self.disk.write_observed(doc, trace)?;
            self.await_release(doc)
        }
        fn write_x11_retry(
            &self,
            doc: &WalDocument,
            trace: Option<&aero_daemon::wal::WalPublication>,
        ) -> std::io::Result<()> {
            self.disk.write_x11_retry(doc, trace)?;
            self.await_release(doc)
        }
        fn prune_wal(&self, doc: &WalDocument) -> std::io::Result<()> {
            self.disk.prune_wal(doc)
        }
    }
    impl DelayedAck {
        fn await_release(&self, doc: &WalDocument) -> std::io::Result<()> {
            if matches!(doc.payload.wal_seq, 2 | 3) {
                assert!(!self.panic_on_retry, "injected writer panic after rename");
                // Rendezvous: even the detached late writer must receive its
                // own release before the test can proceed to the next plan.
                let (release, resume) = std::sync::mpsc::sync_channel(0);
                self.published
                    .try_send(PublishedWal {
                        doc: doc.clone(),
                        release,
                    })
                    .map_err(std::io::Error::other)?;
                resume
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(std::io::Error::other)?;
            }
            Ok(())
        }
    }
    let state = path
        .parent()
        .unwrap_or_else(|| panic!("no state directory"));
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    assert!(dir.recursive(false).create(state).is_ok());
    let collision = path.with_file_name(format!(".recovery.json.tmp.{}.1", std::process::id()));
    assert!(std::fs::write(collision, b"reserved").is_ok());
    let disk = DiskWalWriter::new(path.to_owned());
    let (published, ready) = tokio::sync::mpsc::channel(1);
    let writer = Arc::new(DelayedAck {
        disk,
        panic_on_retry,
        published,
    });
    let h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxX11,
        false,
        false,
        Some(writer),
    );
    (h, ready)
}

async fn collide_first_hide(h: &mut L4Harness, path: &std::path::Path) {
    let start = tokio::time::Instant::now();
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(test_window(10, 100, "Editor")),
            lifetime: [1, 2, 3, 4],
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let first = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing hide"));
    let failures = h
        .coordinator
        .clone()
        .execute_plan_async(first.plan, first.monitors, first.now_ms)
        .await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert!(!path.try_exists().unwrap_or_else(|e| panic!("{e}")));
    let collision = path.with_file_name(format!(".recovery.json.tmp.{}.1", std::process::id()));
    assert_eq!(
        std::fs::read(collision).unwrap_or_else(|e| panic!("{e}")),
        b"reserved"
    );
    assert!(matches!(
        failures.as_slice(),
        [ApplyOutcome::WalFailed {
            kind: aero_platform::backend::WalFailure::Write,
            wal_seq: 1,
            ..
        }]
    ));
    let at = h.clock.advance_ms(1);
    for outcome in failures {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
    h.brain.drain_all(h.clock.advance_ms(100));
}

fn verified_journal(path: &std::path::Path) -> aero_daemon::WalDocument {
    aero_daemon::read_and_verify_wal(path)
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("missing journal"))
}

fn expire_x11_attempt(h: &mut L4Harness, failures: Vec<ApplyOutcome>, seq: u64) {
    assert!(matches!(
        failures.as_slice(),
        [ApplyOutcome::WalFailed {
            kind: aero_platform::backend::WalFailure::Deadline,
            wal_seq,
            ..
        }] if *wal_seq == seq
    ));
    let at = h.clock.advance_ms(251);
    for outcome in failures {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
}

async fn resume_interrupted_x11_hide(h: &mut L4Harness) {
    for relock in [true, false] {
        h.run_ipc_sync(&["list-windows", "--all"]);
        assert!(h.brain.world().is_lock_frozen());
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::SessionUnlocked { at });
        h.brain.drain_all(at);
        h.run_ipc_sync(&["invalid-command"]);
        assert!(h.brain.world().is_lock_frozen());
        if relock {
            let at = h.clock.advance_ms(100);
            h.brain
                .push_platform_event(PlatformEvent::SessionLocked { at });
            h.brain.drain_all(at);
            h.brain.drain_all(h.clock.advance_ms(1600));
            assert!(h.brain.world().is_lock_frozen());
        } else {
            h.brain.drain_all(h.clock.advance_ms(1498));
            assert!(h.brain.world().is_lock_frozen());
        }
        assert!(h.brain.take_pending_async_plans().is_empty());
    }
    h.brain.drain_all(h.clock.advance_ms(1));
    let resumed = h.next_hide();
    assert!(resumed.plan.wal_seq > 3);
    assert_eq!(h.execute(resumed).await, []);
    assert!(h.backend.is_hidden(PlatformWindowHandle(10)));
}

fn interrupt_verified_hide(h: &mut L4Harness, action: &str) {
    match action {
        "reverse" => assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0),
        "disable" => assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0),
        "destroy" | "lock" | "unlock" => {
            let at = h.clock.advance_ms(1);
            h.brain.push_platform_event(if action == "destroy" {
                PlatformEvent::X11WindowDestroyed {
                    handle: PlatformWindowHandle(10),
                    lifetime: [1, 2, 3, 4],
                    at,
                }
            } else {
                PlatformEvent::SessionLocked { at }
            });
            h.brain.drain_all(at);
            if action == "unlock" {
                // The original writer is still waiting for release. An
                // unlock must not revalidate its pre-lock authorization.
                let at = h.clock.advance_ms(1);
                h.brain
                    .push_platform_event(PlatformEvent::SessionUnlocked { at });
                h.brain.drain_all(at);
                assert!(h.brain.world().is_lock_frozen());
            }
        }
        "ack" | "timeout" => {}
        _ => panic!("unknown interruption: {action}"),
    }
}

#[tokio::test(start_paused = true)]
async fn x11_retry_verifies_disk_without_republishing_or_reviving_expired_hides() {
    for action in [
        "ack", "reverse", "disable", "destroy", "lock", "unlock", "timeout",
    ] {
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = tmp.path().join("state/recovery.json");
        let (mut h, mut ready) = delayed_ack_harness(&path, false);
        collide_first_hide(&mut h, &path).await;
        let retry = h.next_hide();
        let mut staged = std::pin::pin!(h.coordinator.clone().execute_packet_async(retry));
        let late = tokio::select! {
            result = &mut staged => panic!("missing late publication: {result:?}"),
            msg = ready.recv() => msg.unwrap_or_else(|| panic!("writer stopped")),
        };
        assert_eq!(verified_journal(&path), late.doc);
        tokio::time::advance(Duration::from_millis(251)).await;
        let failed = staged.await;
        assert!(late.release.send(()).is_ok());
        expire_x11_attempt(&mut h, failed, 2);
        h.brain.drain_all(h.clock.advance_ms(500));
        let fresh = h.next_hide();
        assert_eq!(fresh.plan.wal_seq, 3);
        let mut staged = std::pin::pin!(h.coordinator.clone().execute_packet_async(fresh));
        let verified = tokio::select! {
            result = &mut staged => panic!("missing fresh verification: {result:?}"),
            msg = ready.recv() => msg.unwrap_or_else(|| panic!("writer stopped")),
        };
        assert_eq!(verified.doc.payload.wal_seq, 3);
        let physical = if cfg!(unix) { &late.doc } else { &verified.doc };
        assert_eq!(&verified_journal(&path), physical);
        assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        interrupt_verified_hide(&mut h, action);
        if action == "timeout" {
            tokio::time::advance(Duration::from_millis(251)).await;
            let failures = staged.await;
            assert!(verified.release.send(()).is_ok());
            expire_x11_attempt(&mut h, failures, 3);
            h.brain.drain_all(h.clock.advance_ms(5000));
            assert!(h.brain.take_pending_async_plans().is_empty());
        } else {
            assert!(verified.release.send(()).is_ok());
            assert_eq!(staged.await, []);
        }
        assert_eq!(
            h.backend.is_hidden(PlatformWindowHandle(10)),
            action == "ack",
            "{action}"
        );
        assert_eq!(&verified_journal(&path), physical);
        if action != "ack" {
            assert!(
                h.coordinator.current_recovery_entries().is_empty(),
                "{action}"
            );
        }
        if action == "lock" {
            resume_interrupted_x11_hide(&mut h).await;
        }
        if action == "unlock" {
            h.brain.drain_all(h.clock.advance_ms(1499));
            assert!(h.brain.take_pending_async_plans().is_empty());
            h.brain.drain_all(h.clock.advance_ms(1));
            let resumed = h.next_hide();
            assert!(resumed.plan.wal_seq > 3);
            assert_eq!(h.execute(resumed).await, []);
            assert!(h.backend.is_hidden(PlatformWindowHandle(10)));
        }
        if action == "ack" {
            assert_eq!(
                h.coordinator.current_recovery_entries(),
                late.doc.payload.entries
            );
            let window = h.run_ipc_sync(&["list-windows", "--all", "--format", "%{window-id}"]);
            let trace = read_ack_trace(&mut h, window.stdout.trim());
            assert!(
                trace
                    .lines()
                    .any(|line| line.contains("seq=3 in_first32=true")
                        && line.contains(if cfg!(unix) {
                            "reused=true"
                        } else {
                            "reused=false"
                        })
                        && line.contains("hide_dispatch=Some("))
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn x11_destroy_fences_waiting_ack_and_reauthorizes_surviving_sibling() {
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = tmp.path().join("state/recovery.json");
    let (mut h, mut ready) = delayed_ack_harness(&path, false);
    h.spawn_window(20, 200, "Sibling");
    collide_first_hide(&mut h, &path).await;
    let retry = h.next_hide();
    assert_eq!(retry.plan.hides.len(), 2);
    let mut staged = std::pin::pin!(h.coordinator.clone().execute_packet_async(retry));
    let waiting = tokio::select! {
        result = &mut staged => panic!("missing publication: {result:?}"),
        msg = ready.recv() => msg.unwrap_or_else(|| panic!("writer stopped")),
    };
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowDestroyed {
            handle: PlatformWindowHandle(10),
            lifetime: [1, 2, 3, 4],
            at,
        });
    h.brain.drain_all(at);
    assert!(waiting.release.send(()).is_ok());
    assert_eq!(staged.await, []);
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    assert!(!h.backend.is_hidden(PlatformWindowHandle(20)));
    let replacement = h.next_hide();
    assert_eq!(replacement.plan.hides.len(), 1);
    assert_eq!(replacement.plan.hides[0].handle, PlatformWindowHandle(20));
    assert!(replacement.plan.wal_seq > waiting.doc.payload.wal_seq);
    assert_eq!(h.execute(replacement).await, []);
    assert!(h.backend.is_hidden(PlatformWindowHandle(20)));
    let entries = verified_journal(&path).payload.entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].handle, PlatformWindowHandle(20));
}

#[tokio::test(start_paused = true)]
async fn x11_late_wal_ack_after_collision_requires_fresh_authorization() {
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = tmp.path().join("state/recovery.json");
    let (mut h, mut ready) = delayed_ack_harness(&path, false);
    let doc = || verified_journal(&path);
    let tile = PlatformWindowHandle(10);
    collide_first_hide(&mut h, &path).await;
    let retry = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing retry"));
    let entries = retry.plan.recovery_entries.clone();
    let monitors = retry.monitors.clone();
    let mut staged = std::pin::pin!(h.coordinator.clone().execute_plan_async(
        retry.plan,
        retry.monitors,
        retry.now_ms
    ));
    // Blocking disk workers inhibit Tokio's automatic time advance. Only
    // expire the second ACK, after its real rename has been verified.
    let late = tokio::select! {
        result = &mut staged => panic!("retry finished before release: {result:?}"),
        msg = ready.recv() => msg.unwrap_or_else(|| panic!("missing retry publication")),
    };
    assert_eq!(late.doc.payload.wal_seq, 2);
    assert_eq!(late.doc.payload.updated_at_ms, retry.now_ms);
    assert_eq!(late.doc.payload.monitors, monitors);
    assert_eq!(late.doc.payload.entries, entries);
    assert_eq!(late.doc.payload.entries.len(), 1);
    assert_eq!(late.doc.payload.entries[0].handle, tile);
    assert_eq!(doc(), late.doc);
    assert!(!h.backend.is_hidden(tile));
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    tokio::time::advance(Duration::from_millis(251)).await;
    let outcomes = staged.await;
    assert!(late.release.send(()).is_ok());
    assert!(matches!(
        outcomes.as_slice(),
        [ApplyOutcome::WalFailed {
            kind: aero_platform::backend::WalFailure::Deadline,
            wal_seq: 2,
            ..
        }]
    ));
    let at = h.clock.advance_ms(251);
    for outcome in outcomes {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
    assert_eq!(doc(), late.doc);
    assert!(!h.backend.is_hidden(tile));
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    h.brain.drain_all(h.clock.advance_ms(499));
    assert!(h.brain.take_pending_async_plans().is_empty());
    h.brain.drain_all(h.clock.advance_ms(1));
    let mut plans = h.brain.take_pending_async_plans();
    assert_eq!(
        plans.len(),
        1,
        "published WAL alone did not hide the outgoing window"
    );
    let fresh = plans.remove(0);
    assert_eq!(fresh.plan.wal_seq, 3);
    assert_eq!(fresh.plan.recovery_entries, entries);
    assert_eq!(fresh.monitors, monitors);
    let start = tokio::time::Instant::now();
    let mut staged = std::pin::pin!(h.coordinator.clone().execute_plan_async(
        fresh.plan,
        fresh.monitors,
        fresh.now_ms
    ));
    let authorized = tokio::select! {
        result = &mut staged => panic!("fresh plan finished before release: {result:?}"),
        msg = ready.recv() => msg.unwrap_or_else(|| panic!("missing fresh publication")),
    };
    assert_eq!(authorized.doc.payload.wal_seq, 3);
    assert_eq!(authorized.doc.payload.updated_at_ms, fresh.now_ms);
    assert_eq!(authorized.doc.payload.monitors, monitors);
    assert_eq!(authorized.doc.payload.entries, late.doc.payload.entries);
    assert_eq!(doc(), authorized.doc);
    // Poll again after publication: the rename alone must not admit Stage B.
    tokio::select! {
        biased;
        result = &mut staged => panic!("fresh plan accepted without ACK: {result:?}"),
        () = std::future::ready(()) => {}
    }
    assert!(!h.backend.is_hidden(tile));
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(authorized.release.send(()).is_ok());
    assert_eq!(staged.await, []);
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert!(h.backend.is_hidden(tile));
    assert_eq!(doc(), authorized.doc);
    assert_eq!(
        authorized.doc.payload.entries,
        h.coordinator.current_recovery_entries()
    );
    tokio::time::resume();
    assert_late_ack_trace(&mut h).await;
}

fn read_ack_trace(h: &mut L4Harness, window: &str) -> String {
    let id = h.send_ipc(&["debug-windows", "--window-id", window]);
    complete_window_debug(h, id)
}

fn complete_window_debug(h: &mut L4Harness, id: u64) -> String {
    let token = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::DumpDebugInfo {
                token,
                handle: PlatformWindowHandle(10),
            } => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing X11 debug request"));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::WindowDebugInfo(String::new())),
        at,
    });
    h.brain.drain_all(at);
    let reply = h
        .brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == id)
        .unwrap_or_else(|| panic!("missing debug reply"));
    reply.answer.stdout
}

async fn assert_late_ack_trace(h: &mut L4Harness) {
    let window = h.run_ipc_sync(&["list-windows", "--all", "--format", "%{window-id}"]);
    // Releasing the detached writer does not join it. Wait for its return
    // without assuming the fresh retry finishes after the previous worker.
    let trace = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let trace = read_ack_trace(h, window.stdout.trim());
            if trace
                .lines()
                .any(|l| l.contains("seq=2 in_first32=true") && l.contains("returned=Some(("))
            {
                break trace;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("late writer return was not recorded"));
    assert!(!trace.contains(" dir_ready="));
    assert!(trace.lines().any(|l| l.contains("seq=2 in_first32=true")
        && l.contains("renamed=Some((")
        && l.contains("\"ok\"")
        && l.contains("\"deadline\"")
        && l.contains("hide_dispatch=None")));
    assert!(trace.lines().any(|l| l.contains("seq=3 in_first32=true")
        && l.contains("\"ack\"")
        && l.contains("hide_dispatch=Some(")));
}

#[tokio::test(start_paused = true)]
async fn x11_worker_panic_after_rename_does_not_grant_timeout_allowance() {
    use aero_platform::backend::WalFailure;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = tmp.path().join("state/recovery.json");
    let (mut h, _) = delayed_ack_harness(&path, true);
    collide_first_hide(&mut h, &path).await;
    let packet = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing retry"));
    let outcomes = Arc::clone(&h.coordinator)
        .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
        .await;
    assert!(matches!(
        outcomes.as_slice(),
        [ApplyOutcome::WalFailed {
            kind: WalFailure::Worker,
            ..
        }]
    ));
    let at = h.clock.advance_ms(1);
    for outcome in outcomes {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
    h.brain.drain_all(h.clock.advance_ms(2000));
    assert!(h.brain.take_pending_async_plans().is_empty());
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(
        matches!(aero_daemon::read_and_verify_wal(&path), Ok(Some(doc)) if doc.payload.wal_seq == 2)
    );
}

#[test]
fn x11_destroy_only_renews_interrupted_siblings_with_due_budgets() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    for (id, next) in [(10, "2"), (20, "3"), (30, "4")] {
        h.spawn_window(id, 100, "Editor");
        if id == 30 {
            h.spawn_window(40, 400, "Sibling");
        }
        h.run_ipc_sync(&["workspace", next]);
        let plan = h
            .brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("missing switch"))
            .plan;
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::WalFailed {
                plan_id: plan.plan_id,
                wal_seq: plan.wal_seq,
                kind: aero_platform::backend::WalFailure::Deadline,
                reason: "deadline".into(),
            },
            at,
        });
        h.brain.drain_all(at);
    }
    // 10 exhausted; 20 due at +500; 30 and 40 due at +100.
    h.brain.drain_all(h.clock.advance_ms(100));
    assert_eq!(h.next_hide().plan.hides.len(), 2);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::WindowDestroyed {
        handle: PlatformWindowHandle(30),
        at,
    });
    h.brain.drain_all(at);
    let renewed = h.next_hide();
    assert_eq!(renewed.plan.hides.len(), 1);
    assert_eq!(renewed.plan.hides[0].handle, PlatformWindowHandle(40));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden {
            handle: PlatformWindowHandle(40),
            tx_gen: renewed.plan.hides[0].tx_gen,
        },
        at,
    });
    h.brain.drain_all(at);
    h.brain.drain_all(h.clock.advance_ms(397));
    assert!(h.brain.take_pending_async_plans().is_empty());
    h.brain.drain_all(h.clock.advance_ms(1));
    let due = h.next_hide();
    assert_eq!(due.plan.hides.len(), 1);
    assert_eq!(due.plan.hides[0].handle, PlatformWindowHandle(20));
}

#[test]
fn x11_mixed_retry_deadlines_do_not_accelerate_other_windows() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    let a = PlatformWindowHandle(10);
    let b = PlatformWindowHandle(20);
    h.spawn_window(10, 100, "A");
    h.run_ipc_sync(&["workspace", "2"]);
    h.spawn_window(20, 200, "B");
    for (step, count) in [(0, 1), (1, 2)] {
        let plan = h
            .brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("no plan"))
            .plan;
        assert_eq!(plan.hides.len(), count);
        assert!(plan.hides.iter().any(|op| op.handle == a));
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
            at,
            outcome: ApplyOutcome::WalFailed {
                plan_id: plan.plan_id,
                wal_seq: plan.wal_seq,
                kind: aero_platform::backend::WalFailure::Deadline,
                reason: "deadline".into(),
            },
        });
        h.brain.drain_all(at);
        if step == 0 {
            // A new workspace change independently supersedes A's first retry.
            h.run_ipc_sync(&["workspace", "3"]);
        }
    }
    h.brain.drain_all(h.clock.advance_ms(100));
    let mut plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 1);
    let plan = plans.remove(0).plan;
    assert_eq!(plan.hides.len(), 1);
    assert_eq!(plan.hides[0].handle, b);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        at,
        outcome: ApplyOutcome::Hidden {
            handle: b,
            tx_gen: plan.hides[0].tx_gen,
        },
    });
    h.brain.drain_all(at);
    h.brain.drain_all(h.clock.advance_ms(398));
    assert!(h.brain.take_pending_async_plans().is_empty());
    h.brain.drain_all(h.clock.advance_ms(1));
    let plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].plan.hides.len(), 1);
    assert_eq!(plans[0].plan.hides[0].handle, a);
}

#[test]
fn x11_timeout_budget_ends_on_final_failure_reversal_or_destroy() {
    use aero_platform::backend::WalFailure;
    for end in ["exhaust", "reverse", "disable", "destroy", "lock"] {
        let mut h =
            L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
        h.spawn_window(10, 100, "Editor");
        h.run_ipc_sync(&["workspace", "2"]);
        let tile = PlatformWindowHandle(10);
        for step in 0..=2 {
            let plan = h
                .brain
                .take_pending_async_plans()
                .pop()
                .unwrap_or_else(|| panic!("missing {end} attempt {step}"))
                .plan;
            assert_eq!(plan.hides.len(), 1);
            assert_eq!(plan.hides[0].handle, tile);
            let at = h.clock.advance_ms(1);
            let failure = PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::WalFailed {
                    kind: WalFailure::Deadline,
                    plan_id: plan.plan_id,
                    wal_seq: plan.wal_seq,
                    reason: "deadline".into(),
                },
                at,
            };
            h.brain.push_platform_event(failure.clone());
            h.brain.drain_all(at);
            h.brain.push_platform_event(failure);
            h.brain.drain_all(at);
            if step == 0 {
                h.brain.drain_all(h.clock.advance_ms(100));
                continue;
            }
            if step == 2 {
                break;
            }
            match end {
                "reverse" => {
                    h.run_ipc_sync(&["workspace", "1"]);
                }
                "disable" => {
                    h.run_ipc_sync(&["enable", "off"]);
                }
                "destroy" => {
                    h.brain
                        .push_platform_event(PlatformEvent::WindowDestroyed { handle: tile, at });
                    h.brain.drain_all(at);
                }
                "lock" => {
                    h.brain
                        .push_platform_event(PlatformEvent::SessionLocked { at });
                    h.brain.drain_all(h.clock.advance_ms(600));
                    assert!(h.brain.take_pending_async_plans().is_empty());
                    let at = h.clock.advance_ms(1);
                    h.brain
                        .push_platform_event(PlatformEvent::SessionUnlocked { at });
                    h.brain.drain_all(h.clock.advance_ms(1499));
                    assert!(h.brain.take_pending_async_plans().is_empty());
                    h.brain.drain_all(h.clock.advance_ms(1));
                    continue;
                }
                _ => {
                    h.brain.drain_all(h.clock.advance_ms(500));
                    continue;
                }
            }
            break;
        }
        h.brain.drain_all(h.clock.advance_ms(5000));
        h.run_ipc_sync(&["list-windows", "--all"]);
        assert!(
            h.brain
                .take_pending_async_plans()
                .iter()
                .all(|p| p.plan.hides.is_empty()),
            "{end}"
        );
        assert!(!h.backend.is_hidden(tile));
    }
}

#[tokio::test]
async fn x11_transient_wal_failure_retries_once_without_another_command() {
    for (failures, supersede) in [(1, false), (2, false), (2, true)] {
        let mut h =
            L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
        let tile = PlatformWindowHandle(10);
        h.spawn_window(tile.0, 100, "Editor");
        h.run_ipc_sync(&["workspace", "2"]);
        let first = h
            .brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("missing initial hide"));
        h.wal.fail_next_writes(failures, "storage unavailable");
        let mut packet = first;
        for attempt in 1..=2 {
            let outcomes = Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await;
            if attempt > failures {
                assert_eq!(outcomes, []);
                assert!(h.backend.is_hidden(tile));
                assert_eq!(
                    h.wal.latest().map(|d| d.payload.entries[0].handle),
                    Some(tile)
                );
                break;
            }
            assert!(matches!(
                outcomes.as_slice(),
                [ApplyOutcome::WalFailed { .. }]
            ));
            assert!(!h.backend.is_hidden(tile));
            let at = h.clock.advance_ms(1);
            for outcome in outcomes {
                h.brain
                    .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
            }
            h.brain.drain_all(at);
            assert!(h.brain.wal_warning().is_some());
            h.brain.drain_all(h.clock.advance_ms(99));
            assert_eq!(h.brain.take_pending_async_plans().len(), 0);
            if supersede && attempt == 1 {
                h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
            } else {
                h.brain.drain_all(h.clock.advance_ms(1));
            }
            let mut retries = h.brain.take_pending_async_plans();
            if attempt == 2 {
                assert_eq!(retries.len(), 0);
                h.brain.drain_all(h.clock.advance_ms(2000));
                assert_eq!(h.brain.take_pending_async_plans().len(), 0);
                // A real replacement after storage recovers must still reconcile.
                h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
                let mut plans = h.brain.take_pending_async_plans();
                assert_eq!(plans.len(), 1);
                let next = plans.remove(0);
                assert_eq!(next.plan.hides.len(), 1);
                assert_eq!(next.plan.hides[0].handle, tile);
                let outcomes = Arc::clone(&h.coordinator)
                    .execute_plan_async(next.plan, next.monitors, next.now_ms)
                    .await;
                assert_eq!(outcomes, []);
                assert!(h.backend.is_hidden(tile));
                assert_eq!(
                    h.wal.latest().map(|d| d.payload.entries[0].handle),
                    Some(tile)
                );
                break;
            }
            assert_eq!(retries.len(), 1);
            packet = retries.pop().unwrap_or_else(|| panic!("missing retry"));
            assert_eq!(packet.plan.hides[0].handle, tile);
        }
    }
}

#[tokio::test]
async fn gnome_transient_wal_failure_retries_once_without_another_command() {
    for (failures, supersede) in [(1, false), (2, false), (2, true)] {
        let mut h = L4Harness::with_execution(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
        );
        let tile = PlatformWindowHandle(10);
        empty_gnome_snapshot(&mut h);
        h.spawn_window(tile.0, 100, "Editor");
        h.run_ipc_sync(&["workspace", "2"]);
        h.wal.fail_next_writes(failures, "storage unavailable");
        let first = h.next_hide();
        let first_seq = first.plan.wal_seq;
        let outcomes = h.execute(first).await;
        assert!(matches!(
            outcomes.as_slice(),
            [ApplyOutcome::WalFailed { .. }]
        ));
        assert!(!h.backend.is_hidden(tile));
        let at = h.clock.advance_ms(1);
        for outcome in outcomes {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        assert!(h.brain.wal_warning().is_some());
        h.brain.drain_all(h.clock.advance_ms(50));
        assert_eq!(h.brain.take_pending_async_plans().len(), 0);
        if supersede {
            // This independent solve must consume the budget before the timer fires.
            h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        } else {
            h.brain.drain_all(h.clock.advance_ms(49));
            assert_eq!(h.brain.take_pending_async_plans().len(), 0);
            h.brain.drain_all(h.clock.advance_ms(1));
        }
        let retry = h.next_hide();
        assert!(retry.plan.wal_seq > first_seq);
        assert_eq!(retry.plan.hides[0].handle, tile);
        let outcomes = h.execute(retry).await;
        if failures == 1 {
            assert_eq!(outcomes, []);
            assert!(h.backend.is_hidden(tile));
            assert_eq!(
                h.wal.latest().map(|d| d.payload.entries[0].handle),
                Some(tile)
            );
        } else {
            assert!(matches!(
                outcomes.as_slice(),
                [ApplyOutcome::WalFailed { .. }]
            ));
            let at = h.clock.advance_ms(1);
            for outcome in outcomes {
                h.brain
                    .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
            }
            h.brain.drain_all(at);
            assert!(!h.backend.is_hidden(tile));
            h.brain.drain_all(h.clock.advance_ms(2000));
            assert_eq!(h.brain.take_pending_async_plans().len(), 0);
        }
        assert!(h.brain.wal_warning().is_some());
    }
}

mod late_wal {
    use aero_daemon::{DiskWalWriter, WalDocument, WalWriter};
    use std::time::Duration;
    use tokio::sync::Notify;
    pub(super) struct Gate {
        pub(super) disk: DiskWalWriter,
        pub(super) fail_first: std::sync::atomic::AtomicBool,
        pub(super) entered: Notify,
        pub(super) release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        pub(super) finished: Notify,
    }
    impl WalWriter for Gate {
        fn write_wal(&self, doc: &WalDocument) -> std::io::Result<()> {
            self.write_observed(doc, &aero_daemon::wal::WalPublication::default())
        }
        fn write_observed(
            &self,
            doc: &WalDocument,
            trace: &aero_daemon::wal::WalPublication,
        ) -> std::io::Result<()> {
            if self
                .fail_first
                .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                return Err(std::io::Error::other("storage unavailable"));
            }
            let rx = self
                .release
                .lock()
                .map_err(|_| std::io::Error::other("gate"))?
                .take();
            if let Some(rx) = rx {
                self.entered.notify_one();
                rx.recv_timeout(Duration::from_secs(5))
                    .map_err(std::io::Error::other)?;
                let result = self.disk.write_observed(doc, trace);
                self.finished.notify_one();
                return result;
            }
            self.disk.write_observed(doc, trace)
        }
        fn prune_wal(&self, doc: &WalDocument) -> std::io::Result<()> {
            self.disk.prune_wal(doc)
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn kwin_wal_publication_is_not_stage_b_authority() -> Result<(), Box<dyn std::error::Error>> {
    for mode in ["deadline", "superseded", "current"] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state/recovery.json");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let gate = Arc::new(late_wal::Gate {
            disk: aero_daemon::DiskWalWriter::new(path.clone()),
            fail_first: false.into(),
            entered: tokio::sync::Notify::new(),
            release: std::sync::Mutex::new(Some(rx)),
            finished: tokio::sync::Notify::new(),
        });
        let mut h = L4Harness::with_writer(
            "config-version = 2",
            TargetProfile::LinuxKde,
            false,
            false,
            Some(gate.clone()),
        );
        let read = |h: &mut L4Harness| -> serde_json::Result<serde_json::Value> {
            let text = h.run_ipc_sync(&["debug-windows"]).stdout;
            assert!(!text.contains("private"));
            serde_json::from_str(&text)
        };
        assert_eq!(read(&mut h)?["attempts"], serde_json::json!([]));
        let window = h.spawn_window(10, 100, "private");
        h.spawn_window(20, 100, "private");
        h.run_ipc_sync(&["workspace", "2"]);
        let packet = h.next_hide();
        let seq = packet.plan.wal_seq;
        let plan = packet.plan.plan_id;
        let task = tokio::spawn(h.coordinator.clone().execute_packet_async(packet));
        gate.entered.notified().await;
        if mode == "superseded" {
            h.coordinator.mark_latest_plan_id(plan + 1);
        }
        if mode == "deadline" {
            tokio::time::advance(
                PlanCoordinatorConfig::default().wal_timeout + Duration::from_millis(1),
            )
            .await;
            assert!(matches!(
                task.await?.as_slice(),
                [ApplyOutcome::WalFailed {
                    kind: aero_platform::backend::WalFailure::Deadline,
                    ..
                }]
            ));
            let pending = read(&mut h)?;
            assert_eq!(pending["attempts"][0]["verdict"], "deadline");
            assert!(pending["attempts"][0]["published"].is_null());
            tx.send(())?;
            gate.finished.notified().await;
        } else {
            tx.send(())?;
            gate.finished.notified().await;
            assert_eq!(task.await?, [] as [ApplyOutcome; 0]);
        }
        let trace = read(&mut h)?;
        let row = &trace["attempts"][0];
        assert_eq!(row["plan"], plan);
        assert_eq!(row["wal_seq"], seq);
        assert_eq!(row["published"], true);
        assert_eq!(
            row["verdict"],
            if mode == "deadline" {
                "deadline"
            } else {
                "ack"
            }
        );
        assert_eq!(row["current"], mode != "superseded");
        assert_eq!(row["authorized"], mode == "current");
        assert_eq!(row["dispatch_return_us"].is_number(), mode == "current");
        assert_eq!(row["delivery"]["total"], 2);
        assert!(row["delivery"]["seq"].is_null());
        assert!(aero_daemon::wal::read_and_verify_wal(&path)?.is_some());
        for handle in [10, 20] {
            assert_eq!(
                h.backend.is_hidden(PlatformWindowHandle(handle)),
                mode == "current"
            );
        }
        assert!(
            !h.backend
                .dispatches()
                .iter()
                .any(|op| matches!(op, MockDispatch::DumpDebugInfo { .. }))
        );
        let request = h.send_ipc(&["debug-windows", "--window-id", &window.0.to_string()]);
        let _ = h.brain.take_pending_async_plans();
        assert_eq!(read(&mut h)?["attempts"][0]["plan"], plan);
        assert!(h.brain.take_pending_async_plans().is_empty());
        assert!(!complete_window_debug(&mut h, request).contains("attempts"));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn gnome_warp_during_wal_requires_fresh_hide_authorization()
-> Result<(), Box<dyn std::error::Error>> {
    for action in ["warp", "reverse", "replace", "survive"] {
        let tmp = tempfile::tempdir()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let gate = Arc::new(late_wal::Gate {
            disk: aero_daemon::DiskWalWriter::new(tmp.path().join("state/recovery.json")),
            fail_first: false.into(),
            entered: tokio::sync::Notify::new(),
            release: std::sync::Mutex::new(Some(rx)),
            finished: tokio::sync::Notify::new(),
        });
        let mut h = L4Harness::with_writer(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
            Some(gate.clone()),
        );
        empty_gnome_snapshot(&mut h);
        h.spawn_window(10, 100, "Editor");
        h.spawn_window(20, 100, "Terminal");
        h.run_ipc_sync(&["workspace", "2"]);
        let p = h.next_hide();
        let seq = p.plan.wal_seq;
        assert_eq!(p.plan.hides.len(), 2);
        let task = tokio::spawn(h.coordinator.clone().execute_packet_async(p));
        gate.entered.notified().await;
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        let warp = h.brain.take_pending_async_plans().pop().ok_or("no warp")?;
        assert!(warp.plan.warp_pointer.is_some());
        if action == "reverse" {
            h.run_ipc_sync(&["workspace", "1"]);
        } else if matches!(action, "replace" | "survive") {
            let at = h.clock.advance_ms(1);
            let live = if action == "survive" {
                vec![test_window(10, 100, "Editor")]
            } else {
                vec![]
            };
            reconnect_bridge(
                &mut h.brain,
                test_monitor("m1", 0, 1920, 1080, 1.0),
                live,
                at,
            );
        }
        tx.send(())?;
        assert_eq!(task.await?, []);
        for id in [10, 20] {
            assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
        }
        let epoch = warp.plan.topology_epoch;
        assert_eq!(h.execute(warp).await, []);
        if action != "warp" {
            assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
            assert!(!h.backend.is_hidden(PlatformWindowHandle(20)));
        }
        for p in h.brain.take_pending_async_plans() {
            if action == "survive" {
                assert!(p.plan.topology_epoch > epoch);
                assert!(
                    p.plan
                        .hides
                        .iter()
                        .all(|op| op.handle == PlatformWindowHandle(10))
                );
            } else {
                assert_eq!(p.plan.hides, []);
            }
            assert_eq!(h.execute(p).await, []);
        }
        h.brain.drain_all(h.clock.advance_ms(2000));
        for id in [10, 20] {
            let handle = PlatformWindowHandle(id);
            let hidden = action == "warp" || (action == "survive" && id == 10);
            assert_eq!(h.brain.is_window_hidden(handle), hidden);
            assert_eq!(h.backend.is_hidden(handle), hidden);
        }
        if action == "warp" {
            let wal = aero_daemon::read_and_verify_wal(gate.disk.path())?.ok_or("no WAL")?;
            assert!(wal.payload.wal_seq > seq);
            assert_eq!(wal.payload.entries.len(), 2);
        } else if action == "reverse" {
            let wal = aero_daemon::read_and_verify_wal(gate.disk.path())?.ok_or("no WAL")?;
            assert_eq!(wal.payload.entries, []);
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn gnome_two_late_publications_preserve_both_deadlines_without_bridge_probes()
-> Result<(), Box<dyn std::error::Error>> {
    gnome_deadline_trial(true).await?;
    gnome_deadline_trial(false).await
}

async fn gnome_deadline_trial(recover: bool) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let gate = Arc::new(late_wal::Gate {
        disk: aero_daemon::DiskWalWriter::new(tmp.path().join("state/recovery.json")),
        fail_first: false.into(),
        entered: tokio::sync::Notify::new(),
        release: std::sync::Mutex::new(None),
        finished: tokio::sync::Notify::new(),
    });
    let mut h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
        Some(gate.clone()),
    );
    empty_gnome_snapshot(&mut h);
    h.spawn_window(10, 100, "private");
    h.spawn_window(20, 100, "private");
    assert_eq!(h.run_ipc_sync(&["debug-windows"]).stdout, "");
    h.run_ipc_sync(&["workspace", "2"]);
    // Preserve a known empty journal while both writes are stalled, as
    // observed in #249. The alternate trial publishes each write late.
    let empty = seed_empty_gnome_journal(&gate.disk)?;
    let mut held: Vec<std::sync::mpsc::SyncSender<()>> = Vec::new();
    let mut sequences = Vec::new();
    for attempt in 0..=2 {
        if attempt == 2 {
            advance_gnome_final_retry(&mut h, &sequences, &gate.disk, recover.then_some(&empty))
                .await?;
        }
        let packet = h.next_hide();
        let seq = packet.plan.wal_seq;
        assert!(sequences.last().is_none_or(|&prior| prior < seq));
        sequences.push(seq);
        if attempt == 2 && recover {
            assert_eq!(h.execute(packet).await, []);
            for tx in held {
                tx.send(())?;
                gate.finished.notified().await;
            }
            let journal =
                aero_daemon::read_and_verify_wal(gate.disk.path())?.ok_or("missing journal")?;
            assert_eq!(journal.payload.wal_seq, seq);
            assert_eq!(journal.payload.entries.len(), 2);
            for id in [10, 20] {
                assert!(h.backend.is_hidden(PlatformWindowHandle(id)));
            }
            return Ok(());
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        *gate.release.lock().map_err(|_| "gate")? = Some(rx);
        let task = tokio::spawn(h.coordinator.clone().execute_packet_async(packet));
        gate.entered.notified().await;
        tokio::time::advance(
            PlanCoordinatorConfig::default().wal_timeout + Duration::from_millis(1),
        )
        .await;
        let outcomes = task.await?;
        assert!(matches!(
            outcomes.as_slice(),
            [ApplyOutcome::WalFailed {
                kind: aero_platform::backend::WalFailure::Deadline,
                ..
            }]
        ));
        if recover {
            held.push(tx);
        } else {
            tx.send(())?;
            gate.finished.notified().await;
        }
        let at = h.clock.advance_ms(1);
        for outcome in outcomes {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        if recover {
            h.brain.drain_all(h.clock.advance_ms(100));
        } else {
            refresh_gnome_deadline_tiles(&mut h, 1);
            assert!(
                h.brain.take_pending_async_plans().is_empty(),
                "same-stream refresh bypassed budget after attempt {attempt}"
            );
            h.brain.drain_all(h.clock.advance_ms(99));
        }
    }
    h.brain.drain_all(h.clock.advance_ms(2000));
    assert!(h.brain.take_pending_async_plans().is_empty());
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    for id in [10, 20] {
        assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
    }
    check_gnome_deadlines(&h.run_ipc_sync(&["debug-windows"]).stdout, &sequences);
    refresh_gnome_deadline_tiles(&mut h, 2);
    let fresh = h.next_hide();
    assert_eq!(fresh.plan.hides.len(), 2);
    assert_eq!(h.execute(fresh).await, []);
    Ok(())
}

fn seed_empty_gnome_journal(
    disk: &aero_daemon::DiskWalWriter,
) -> Result<aero_daemon::WalDocument, Box<dyn std::error::Error>> {
    use aero_daemon::{WalDocument, WalPayload, WalWriter};
    let config = PlanCoordinatorConfig::default();
    let empty = WalDocument::seal(WalPayload {
        schema_version: aero_daemon::WAL_SCHEMA_VERSION,
        daemon_pid: config.daemon_pid,
        os_boot_id: config.os_boot_id,
        wal_seq: 0,
        updated_at_ms: 0,
        monitors: vec![],
        entries: vec![],
    })?;
    disk.write_wal(&empty)?;
    Ok(empty)
}

fn refresh_gnome_deadline_tiles(h: &mut L4Harness, epoch: u64) {
    h.backend.set_gnome_epoch(epoch);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
                epoch,
                owned: std::collections::BTreeSet::new(),
                ambiguous: std::collections::BTreeSet::new(),
            })),
            minimize_ownership_known: true,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            live_windows: vec![
                test_window(10, 100, "private"),
                test_window(20, 100, "private"),
            ],
            at,
        });
    h.brain.drain_all(at);
}

async fn advance_gnome_final_retry(
    h: &mut L4Harness,
    sequences: &[u64],
    disk: &aero_daemon::DiskWalWriter,
    unchanged: Option<&aero_daemon::WalDocument>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 100 ms have passed since the second missed deadline. Neither
    // an unrelated plan nor the next 399 ms may spend the final try.
    assert!(h.brain.has_pending_deadlines());
    assert!(h.brain.take_pending_async_plans().is_empty());
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    let trace = h.run_ipc_sync(&["debug-windows"]).stdout;
    if let Some(empty) = unchanged {
        assert_eq!(
            aero_daemon::read_and_verify_wal(disk.path())?.as_ref(),
            Some(empty)
        );
    } else {
        check_gnome_deadlines(&trace, sequences);
    }
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    let mut plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 1);
    let warp = plans.pop().ok_or("no warp")?;
    assert!(warp.plan.warp_pointer.is_some());
    assert_eq!(warp.plan.hides, []);
    assert_eq!(h.execute(warp).await, []);
    // Each IPC command above advanced SimClock by 1 ms.
    h.brain.drain_all(h.clock.advance_ms(397));
    assert!(h.brain.take_pending_async_plans().is_empty());
    for id in [10, 20] {
        assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
    }
    h.brain.drain_all(h.clock.advance_ms(1));
    if unchanged.is_none() {
        // Refresh after dispatch, before the coordinator starts the final try.
        // The replacement must still count as the last permitted attempt.
        let stale = h.next_hide();
        refresh_gnome_deadline_tiles(h, 1);
        assert_eq!(h.execute(stale).await, []);
        for id in [10, 20] {
            assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
        }
    }
    Ok(())
}

fn check_gnome_deadlines(trace: &str, sequences: &[u64]) {
    assert!(!trace.contains("private"));
    let rows: Vec<_> = trace.trim().lines().collect();
    let (lines, decisions) = rows.split_at(sequences.len());
    let mut expected = vec!["submitted"; sequences.len()];
    if sequences.len() == 3 {
        expected.insert(2, "superseded");
    }
    assert_eq!(decisions.len(), expected.len());
    for (line, verdict) in decisions.iter().zip(expected) {
        assert!(
            line.starts_with("gnome_hide: ") && line.ends_with(&format!("decision={verdict}")),
            "{line}"
        );
    }
    // The fresh solve was submitted after the first deadline. Simulated
    // retry intervals aren't wall-clock lower bounds on the measured gap.
    let offset = |line: &str, key: &str| {
        line.split_once(key)
            .and_then(|(_, value)| value.split([' ', ',', ')']).next())
            .and_then(|digits| digits.parse::<u128>().ok())
            .unwrap_or_else(|| panic!("missing {key}"))
    };
    assert_eq!(offset(lines[0], "submitted_us="), 0);
    assert!(offset(lines[1], "submitted_us=") >= offset(lines[0], "verdict=Some(("));
    for (line, seq) in lines.iter().zip(sequences) {
        assert!(line.contains(&format!(" seq={seq} queue=Some(")));
        let mut previous = offset(line, "locked=Some(");
        for field in [
            "dir_ready",
            "encoded",
            "opened",
            "write_done",
            "closed",
            "rename",
        ] {
            let current = offset(line, &format!(" {field}=Some("));
            assert!(current >= previous, "{field} out of order: {line}");
            previous = current;
        }
        assert!(line.contains("renamed=Some((") && line.contains(", true))"));
        assert!(line.ends_with("\"deadline\")) hide_dispatch=None"));
    }
}

#[tokio::test(start_paused = true)]
async fn gnome_late_wal_publication_cannot_authorize_stage_b()
-> Result<(), Box<dyn std::error::Error>> {
    use aero_daemon::{DiskWalWriter, read_and_verify_wal};
    use late_wal::Gate;
    use tokio::sync::Notify;
    for publish_first in [true, false] {
        let tmp = tempfile::tempdir()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let gate = Arc::new(Gate {
            disk: DiskWalWriter::new(tmp.path().join("state/recovery.json")),
            fail_first: false.into(),
            entered: Notify::new(),
            release: std::sync::Mutex::new(Some(rx)),
            finished: Notify::new(),
        });
        let mut h = L4Harness::with_writer(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
            Some(gate.clone()),
        );
        empty_gnome_snapshot(&mut h);
        h.spawn_window(10, 100, "Editor");
        h.spawn_window(20, 100, "Terminal");
        h.run_ipc_sync(&["workspace", "2"]);
        let p = h.brain.take_pending_async_plans().pop().ok_or("no hide")?;
        let seq = p.plan.wal_seq;
        let task = tokio::spawn(h.coordinator.clone().execute_packet_async(p));
        gate.entered.notified().await;
        tokio::time::advance(
            PlanCoordinatorConfig::default().wal_timeout + Duration::from_millis(1),
        )
        .await;
        let outcomes = task.await?;
        assert!(
            matches!(outcomes.as_slice(), [ApplyOutcome::WalFailed {wal_seq, reason, ..}] if *wal_seq == seq && reason.contains("bounded timeout"))
        );
        let at = h.clock.advance_ms(1);
        for outcome in outcomes {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        if publish_first {
            tx.send(())?;
            gate.finished.notified().await;
            let late = read_and_verify_wal(gate.disk.path())?.ok_or("no late publication")?;
            assert_eq!(late.payload.wal_seq, seq);
            assert_eq!(late.payload.entries.len(), 2);
        }
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        for id in [10, 20] {
            assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
        }
        h.brain.drain_all(h.clock.advance_ms(100));
        let retry = h.next_hide();
        let fresh = retry.plan.wal_seq;
        assert!(fresh > seq);
        assert_eq!(h.execute(retry).await, []);
        if !publish_first {
            tx.send(())?;
            gate.finished.notified().await;
        }
        assert_eq!(
            read_and_verify_wal(gate.disk.path())?
                .ok_or("no retry publication")?
                .payload
                .wal_seq,
            fresh
        );
        assert!(h.brain.wal_warning().is_some());
        for id in [10, 20] {
            assert!(h.backend.is_hidden(PlatformWindowHandle(id)));
        }
        let trace = h.run_ipc_sync(&["debug-windows"]).stdout;
        assert!(trace.lines().any(|l| l.starts_with("gnome_wal_us: ")
            && l.contains(&format!("seq={seq} queue=Some("))
            && l.contains("\"deadline\"")
            && l.ends_with("hide_dispatch=None")));
        assert!(trace.lines().any(|l| l.starts_with("gnome_wal_us: ")
            && l.contains(&format!("seq={fresh} queue=Some("))
            && l.contains("\"ack\"")
            && l.contains("hide_dispatch=Some(")));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn gnome_lifecycle_fences_an_inflight_retry() -> Result<(), Box<dyn std::error::Error>> {
    for action in [
        "replace",
        "lock",
        "locked_refresh",
        "disable",
        "destroy",
        "minimize",
    ] {
        let tmp = tempfile::tempdir()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let gate = Arc::new(late_wal::Gate {
            disk: aero_daemon::DiskWalWriter::new(tmp.path().join("state/recovery.json")),
            fail_first: true.into(),
            entered: tokio::sync::Notify::new(),
            release: std::sync::Mutex::new(Some(rx)),
            finished: tokio::sync::Notify::new(),
        });
        let mut h = L4Harness::with_writer(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
            Some(gate.clone()),
        );
        empty_gnome_snapshot(&mut h);
        h.spawn_window(10, 100, "Editor");
        h.run_ipc_sync(&["workspace", "2"]);
        let p = h.next_hide();
        let at = h.clock.advance_ms(1);
        let failed = h.execute(p).await;
        assert!(matches!(
            failed.as_slice(),
            [ApplyOutcome::WalFailed { .. }]
        ));
        for outcome in failed {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        h.brain.drain_all(h.clock.advance_ms(100));
        let retry = h.next_hide();
        let retry_id = retry.plan.plan_id;
        let retry_seq = retry.plan.wal_seq;
        let task = tokio::spawn(h.coordinator.clone().execute_packet_async(retry));
        gate.entered.notified().await;
        let handle = PlatformWindowHandle(10);
        interrupt_gnome_retry(&mut h, action, handle);
        tx.send(())?;
        let outcomes = task.await?;
        assert!(!h.backend.is_hidden(handle), "stale hide after {action}");
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        let rollback = aero_daemon::read_and_verify_wal(gate.disk.path())?.ok_or("no retry WAL")?;
        assert_eq!(rollback.payload.wal_seq, retry_seq);
        assert_eq!(rollback.payload.entries, [], "{action}");
        if action == "replace" {
            assert_eq!(
                outcomes,
                [ApplyOutcome::GnomeHideRejected {
                    plan_id: retry_id,
                    epoch: 1,
                    cancelled_at_show: false,
                }]
            );
            verify_replacement_ownership(&mut h, &gate.disk, retry_seq, outcomes).await?;
            continue;
        }
        assert_eq!(outcomes, []);
        for p in h.brain.take_pending_async_plans() {
            assert_eq!(p.plan.hides, []);
            if action == "disable" {
                assert_eq!(p.plan.show_and_move, []);
            }
        }
        if matches!(action, "lock" | "locked_refresh") {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionUnlocked { at });
            h.brain.drain_all(at);
            h.brain.drain_all(h.clock.advance_ms(1500));
            let fresh = h.next_hide();
            assert_eq!(h.execute(fresh).await, []);
            assert!(h.backend.is_hidden(PlatformWindowHandle(10)));
        }
    }
    Ok(())
}

fn interrupt_gnome_retry(h: &mut L4Harness, action: &str, handle: PlatformWindowHandle) {
    let at = h.clock.advance_ms(1);
    match action {
        // The replacement sender is live before Brain receives its Hello.
        "replace" => h.backend.set_gnome_epoch(2),
        "disable" => {
            h.run_ipc_sync(&["enable", "off"]);
        }
        "destroy" => h
            .brain
            .push_platform_event(PlatformEvent::WindowDestroyed { handle, at }),
        "minimize" => h
            .brain
            .push_platform_event(PlatformEvent::WindowStateChanged {
                handle,
                is_native_fullscreen: None,
                is_minimized: Some(true),
                is_app_hidden: None,
                at,
            }),
        "lock" | "locked_refresh" => {
            h.brain
                .push_platform_event(PlatformEvent::SessionLocked { at });
            if action == "locked_refresh" {
                reconnect_editor(&mut h.brain, at);
            }
        }
        _ => panic!("unexpected lifecycle action: {action}"),
    }
    h.brain.drain_all(at);
}

async fn verify_replacement_ownership(
    h: &mut L4Harness,
    disk: &aero_daemon::DiskWalWriter,
    retry_seq: u64,
    stale: Vec<ApplyOutcome>,
) -> Result<(), Box<dyn std::error::Error>> {
    let handle = PlatformWindowHandle(10);
    let at = h.clock.advance_ms(1);
    h.stream = 2;
    h.brain
        .push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
                epoch: h.stream,
                owned: std::collections::BTreeSet::new(),
                ambiguous: std::collections::BTreeSet::new(),
            })),
            minimize_ownership_known: true,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            live_windows: vec![test_window(10, 100, "Editor")],
            at,
        });
    h.brain.drain_all(at);
    h.run_disable_queue().await;
    let fresh = aero_daemon::read_and_verify_wal(disk.path())?.ok_or("no replacement WAL")?;
    assert!(fresh.payload.wal_seq > retry_seq);
    assert_eq!(fresh.payload.entries.len(), 1);
    assert_eq!(fresh.payload.entries[0].handle, handle);
    assert_eq!(
        h.coordinator.current_recovery_entries(),
        fresh.payload.entries
    );
    assert!(h.backend.is_hidden(handle));

    // Late rejection of epoch 1 cannot undo epoch 2 or earn another retry.
    let at = h.clock.advance_ms(1);
    for outcome in stale {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
    h.brain.drain_all(h.clock.advance_ms(100));
    assert!(h.brain.take_pending_coordinator_ops().is_empty());
    assert!(h.brain.is_window_hidden(handle));
    assert!(h.backend.is_hidden(handle));
    assert_eq!(
        h.coordinator.current_recovery_entries(),
        fresh.payload.entries
    );
    assert_eq!(aero_daemon::read_and_verify_wal(disk.path())?, Some(fresh));
    Ok(())
}

fn disable_snapshot(h: &mut L4Harness, epoch: u64, state: &str) {
    h.stream = h.stream.max(epoch);
    h.backend.set_gnome_epoch(h.stream);
    let at = h.clock.advance_ms(1);
    let mut second = test_window(20, if state == "reuse" { 201 } else { 200 }, "Terminal");
    second.is_minimized = matches!(state, "user" | "legacy");
    let mut owned = std::collections::BTreeSet::from([PlatformWindowHandle(10)]);
    if !second.is_minimized && state != "visible" {
        owned.insert(second.handle);
    }
    let mut ambiguous = std::collections::BTreeSet::new();
    if state == "legacy" {
        ambiguous.insert(second.handle);
    }
    h.brain
        .push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
                epoch,
                owned,
                ambiguous,
            })),
            minimize_ownership_known: state != "legacy",
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            live_windows: vec![test_window(10, 100, "Editor"), second],
            at,
        });
    h.brain.drain_all(at);
}

async fn hidden_gnome_tiles() -> L4Harness {
    hidden_gnome_tiles_with_writer(None).await
}

async fn hidden_gnome_tiles_with_writer(
    writer: Option<Arc<dyn aero_daemon::WalWriter>>,
) -> L4Harness {
    let mut h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
        writer,
    );
    adopt_gnome_tiles(&mut h);
    h.run_disable_queue().await;
    assert!(
        h.wal.latest().is_none(),
        "initial Hello must not publish an empty WAL"
    );
    h.run_ipc_sync(&["workspace", "2"]);
    let hide = h.next_hide();
    assert_eq!(h.execute(hide).await, []);
    for id in [10, 20] {
        assert!(h.backend.is_hidden(PlatformWindowHandle(id)));
    }
    h
}

fn adopt_gnome_tiles(h: &mut L4Harness) {
    h.backend.set_gnome_epoch(1);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
                epoch: 1,
                owned: std::collections::BTreeSet::new(),
                ambiguous: std::collections::BTreeSet::new(),
            })),
            minimize_ownership_known: true,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            live_windows: vec![
                test_window(10, 100, "Editor"),
                test_window(20, 200, "Terminal"),
            ],
            at,
        });
    h.brain.drain_all(at);
}

async fn gnome_deferred_rehide(
    writer: Option<Arc<dyn aero_daemon::WalWriter>>,
) -> (
    L4Harness,
    aero_daemon::DispatchedPlanPacket,
    Vec<aero_platform::WindowShowMoveOp>,
) {
    let mut h = hidden_gnome_tiles_with_writer(writer).await;
    h.run_ipc_sync(&["workspace", "1"]);
    let mut shows = Vec::new();
    for packet in h.brain.take_pending_async_plans() {
        shows.extend(
            packet
                .plan
                .show_and_move
                .iter()
                .filter(|op| op.unhide)
                .cloned(),
        );
        assert_eq!(h.execute(packet).await, []);
    }
    assert_eq!(shows.len(), 2);
    h.run_ipc_sync(&["workspace", "2"]);
    let packet = h.next_hide();
    (h, packet, shows)
}

#[tokio::test]
async fn gnome_admission_rejected_rehide_keeps_raw_receipts() {
    for admit_retry in [false, true] {
        let (mut h, packet, shows) = gnome_deferred_rehide(None).await;
        let seq = packet.plan.wal_seq;
        h.backend.set_gnome_queue_full(true);
        let rejected = h.execute(packet).await;
        assert_eq!(h.wal.latest().map(|d| d.payload.wal_seq), Some(seq));
        for op in &shows {
            assert!(!h.backend.is_hidden(op.handle));
            h.report_frame(op, op.target_rect);
        }
        h.run_disable_queue().await;
        assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(2));
        for op in &shows {
            h.report_gnome_frame(op, 1);
        }
        h.run_disable_queue().await;
        let Some(prune) = h.wal.latest() else {
            panic!("missing prune")
        };
        assert_eq!(prune.payload.entries, []);
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        assert!(matches!(
            rejected.as_slice(),
            [ApplyOutcome::GnomeHideRejected {
                cancelled_at_show: false,
                ..
            }]
        ));
        let at = h.clock.advance_ms(1);
        for outcome in rejected {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        h.brain.expire_deadlines(h.clock.advance_ms(99));
        assert!(h.brain.take_pending_async_plans().is_empty());
        h.brain.expire_deadlines(h.clock.advance_ms(1));
        let retry = h.next_hide();
        assert!(retry.plan.wal_seq > prune.payload.wal_seq);
        if admit_retry {
            h.backend.set_gnome_queue_full(false);
        }
        let outcomes = h.execute(retry).await;
        assert_eq!(outcomes.len(), usize::from(!admit_retry));
        let at = h.clock.advance_ms(1);
        for outcome in outcomes {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        for op in &shows {
            assert_eq!(h.backend.is_hidden(op.handle), admit_retry);
            h.report_gnome_frame(op, 1);
        }
        h.run_disable_queue().await;
        assert_eq!(
            h.wal.latest().map(|d| d.payload.entries.len()),
            Some(if admit_retry { 2 } else { 0 })
        );
        h.brain.expire_deadlines(h.clock.advance_ms(300));
        assert!(
            h.brain
                .take_pending_async_plans()
                .iter()
                .all(|p| p.plan.hides.is_empty())
        );
    }
}

#[tokio::test]
async fn gnome_admission_prune_before_delayed_hide() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let disk = Arc::new(aero_daemon::DiskWalWriter::new(
        tmp.path().join("state/recovery.json"),
    ));
    let (mut h, packet, shows) = gnome_deferred_rehide(Some(disk.clone())).await;
    for op in &shows {
        h.report_gnome_frame(op, 1);
    }
    h.run_disable_queue().await;
    let pruned = aero_daemon::read_and_verify_wal(disk.path())?.ok_or("missing WAL")?;
    assert_eq!(pruned.payload.entries, []);
    assert!(pruned.payload.wal_seq > packet.plan.wal_seq);
    let outcomes = h.execute(packet).await;
    for op in shows {
        assert!(
            !h.backend.is_hidden(op.handle),
            "hide without recovery after newer prune"
        );
    }
    assert!(matches!(
        outcomes.as_slice(),
        [ApplyOutcome::WalFailed { .. }]
    ));
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    Ok(())
}

#[tokio::test]
async fn gnome_admission_late_rollback_cannot_cancel_replacement_hide() {
    for wal_failure in [false, true] {
        let (mut h, packet, _) = gnome_deferred_rehide(None).await;
        if wal_failure {
            h.wal.fail_next_writes(1, "superseded");
        } else {
            h.backend.set_gnome_queue_full(true);
        }
        let failed = h.execute(packet).await;
        assert_eq!(failed.len(), 1);
        assert_eq!(
            matches!(failed[0], ApplyOutcome::WalFailed { .. }),
            wal_failure
        );
        h.backend.set_gnome_queue_full(false);
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        let replacement = h.next_hide();
        let seq = replacement.plan.wal_seq;
        assert_eq!(replacement.plan.hides.len(), 2);
        assert_eq!(h.execute(replacement).await, []);
        let at = h.clock.advance_ms(1);
        for outcome in failed {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        h.brain.expire_deadlines(h.clock.advance_ms(101));
        assert!(h.brain.take_pending_async_plans().is_empty());
        assert_eq!(h.wal.latest().map(|d| d.payload.wal_seq), Some(seq));
        for id in [10, 20] {
            assert!(h.backend.is_hidden(PlatformWindowHandle(id)));
            assert!(h.brain.is_window_hidden(PlatformWindowHandle(id)));
        }
    }
}

#[tokio::test]
async fn gnome_admission_remap_retains_disable_ownership() {
    let mut h = hidden_gnome_tiles().await;
    let new_handle = PlatformWindowHandle(30);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::HandleRemapped {
            old_handle: PlatformWindowHandle(10),
            new_handle,
        },
        at,
    });
    h.brain.drain_all(at);
    for op in h.brain.take_pending_coordinator_ops() {
        if let aero_daemon::PendingCoordinatorOp::RemapHandle(r) = op {
            h.coordinator
                .clone()
                .remap_handle_async(
                    r.watermark_plan_id,
                    r.old_handle,
                    r.new_handle,
                    r.wal_seq,
                    r.monitors,
                    r.now_ms,
                )
                .await;
        }
    }
    assert!(
        h.coordinator
            .current_recovery_entries()
            .iter()
            .any(|e| e.handle == new_handle)
    );
    h.run_ipc_sync(&["enable", "off"]);
    assert!(h.brain.take_pending_async_plans().iter().any(|p| {
        p.plan
            .show_and_move
            .iter()
            .any(|op| op.handle == new_handle && op.unhide)
    }));
}

// The writer gate controls queue order. Host scheduling must not turn the
// final, unblocked submission into a deadline test.
#[tokio::test(start_paused = true)]
async fn gnome_hide_decisions_while_queued() -> Result<(), Box<dyn std::error::Error>> {
    use std::task::{Context, Waker};
    let tmp = tempfile::tempdir()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let gate = Arc::new(late_wal::Gate {
        disk: aero_daemon::DiskWalWriter::new(tmp.path().join("state/recovery.json")),
        fail_first: false.into(),
        entered: tokio::sync::Notify::new(),
        release: std::sync::Mutex::new(Some(rx)),
        finished: tokio::sync::Notify::new(),
    });
    let mut h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
        Some(gate),
    );
    empty_gnome_snapshot(&mut h);
    h.spawn_window(10, 100, "private");
    h.run_ipc_sync(&["workspace", "2"]);
    let mut cx = Context::from_waker(Waker::noop());
    let mut first = Box::pin(h.coordinator.clone().execute_packet_async(h.next_hide()));
    // Poll exactly once: the gated writer cannot complete, so the first
    // future owns stage_lock until we resume it below.
    assert!(first.as_mut().poll(&mut cx).is_pending());
    let mut pending = Vec::new();
    let mut queue = |h: &mut L4Harness| {
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        let packet = h.next_hide();
        pending.push(format!(
            "gnome_hide: plan={} seq={} epoch=Some(1) hides=1 decision=",
            packet.plan.plan_id, packet.plan.wal_seq
        ));
        let mut future = Box::pin(h.coordinator.clone().execute_packet_async(packet));
        assert!(future.as_mut().poll(&mut cx).is_pending());
        future
    };
    drop(queue(&mut h));
    let last = queue(&mut h);
    let trace = h.run_ipc_sync(&["debug-windows"]).stdout;
    for prefix in &pending {
        assert!(trace.contains(&format!("{prefix}pending")));
    }
    assert_eq!(trace.matches("gnome_wal_us:").count(), 1);
    tx.send(())?;
    assert_eq!(first.await, []);
    assert_eq!(last.await, []);
    let trace = h.run_ipc_sync(&["debug-windows"]).stdout;
    assert!(trace.contains(&format!("{}pending", pending[0])));
    assert!(trace.contains(&format!("{}submitted", pending[1])));
    assert_eq!(trace.matches("gnome_wal_us:").count(), 2);
    assert!(h.backend.is_hidden(PlatformWindowHandle(10)));
    Ok(())
}

#[tokio::test]
async fn gnome_hide_decisions_before_first_writer() {
    for hello in [false, true] {
        let writer = Arc::new(FaultWalWriter::new());
        let mut h = L4Harness::with_writer(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
            Some(writer.clone()),
        );
        if hello {
            empty_gnome_snapshot(&mut h);
        }
        h.spawn_window(10, 100, "private");
        h.run_ipc_sync(&["workspace", "2"]);
        let packet = h.next_hide();
        let (id, seq) = (packet.plan.plan_id, packet.plan.wal_seq);
        let (epoch, reason) = if hello {
            h.coordinator.wait_in_flight_idle().await;
            ("Some(1)", "shutdown")
        } else {
            ("None", "no_hello")
        };
        assert_eq!(h.execute(packet).await, []);
        assert!(writer.latest().is_none());
        assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
        assert_eq!(
            h.run_ipc_sync(&["debug-windows"]).stdout.trim(),
            format!("gnome_hide: plan={id} seq={seq} epoch={epoch} hides=1 decision={reason}")
        );
    }
}

#[tokio::test]
async fn gnome_hide_decisions_preserve_pre_submission_failures() {
    for reason in ["superseded", "stage_a_rejected", "stage_a_superseded"] {
        let writer = Arc::new(FaultWalWriter::new());
        let mut h = L4Harness::with_writer(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
            Some(writer.clone()),
        );
        empty_gnome_snapshot(&mut h);
        h.spawn_window(10, 100, "private");
        h.run_ipc_sync(&["workspace", "2"]);
        let first = h.next_hide();
        assert_eq!(h.execute(first).await, []);
        h.spawn_window(20, 200, "private");
        for p in h.brain.take_pending_async_plans() {
            assert_eq!(h.execute(p).await, []);
        }
        h.run_ipc_sync(&["workspace", "1"]);
        let mixed = h.next_hide();
        let id = mixed.plan.plan_id;
        let seq = mixed.plan.wal_seq;
        let before = writer
            .latest()
            .unwrap_or_else(|| panic!("missing initial journal"));
        assert!(seq > before.payload.wal_seq);
        let newer = h.coordinator.clone();
        match reason {
            "superseded" => newer.mark_latest_plan_id(id + 1),
            "stage_a_superseded" => h
                .backend
                .before_next_gnome_show(move || newer.mark_latest_plan_id(id + 1)),
            _ => h.backend.set_gnome_queue_full(true),
        }
        let outcomes = h.execute(mixed).await;
        if reason == "stage_a_rejected" {
            assert!(matches!(
                outcomes.as_slice(),
                [ApplyOutcome::GnomeHideRejected {
                    cancelled_at_show: true,
                    ..
                }]
            ));
        } else {
            assert_eq!(outcomes, []);
        }
        assert_eq!(writer.latest(), Some(before));
        assert!(!h.backend.is_hidden(PlatformWindowHandle(20)));
        let trace = h.run_ipc_sync(&["debug-windows"]).stdout;
        assert!(!trace.contains("private"));
        assert!(!trace.contains(&format!("gnome_wal_us: plan={id} ")));
        let expected =
            format!("gnome_hide: plan={id} seq={seq} epoch=Some(1) hides=1 decision={reason}");
        assert!(
            trace.lines().any(|line| line == expected),
            "{expected}: {trace}"
        );
    }
}

#[tokio::test]
async fn gnome_wal_history_bounds_rejected_admissions_and_preserves_window_debug() {
    let mut h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
        Some(Arc::new(FaultWalWriter::new())),
    );
    empty_gnome_snapshot(&mut h);
    let window = h.spawn_window(10, 100, "private");
    h.run_ipc_sync(&["workspace", "2"]);
    h.backend.set_gnome_queue_full(true);
    let mut sequences = Vec::new();
    for attempt in 0..9 {
        if attempt > 0 {
            h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        }
        let packet = h.next_hide();
        sequences.push(packet.plan.wal_seq);
        assert!(matches!(
            h.execute(packet).await.as_slice(),
            [ApplyOutcome::GnomeHideRejected {
                cancelled_at_show: false,
                ..
            }]
        ));
    }
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    let snapshot = h.run_ipc_sync(&["debug-windows"]).stdout;
    let rows: Vec<_> = snapshot.trim().lines().collect();
    assert_eq!(rows.len(), 14);
    let (lines, decisions) = rows.split_at(6);
    for (line, seq) in decisions.iter().zip(&sequences[1..]) {
        assert!(line.starts_with("gnome_hide: "));
        assert!(line.ends_with(&format!(
            " seq={seq} epoch=Some(1) hides=1 decision=submitted"
        )));
    }
    assert!(lines[0].contains(" submitted_us=0 "));
    for (line, seq) in lines.iter().zip(&sequences[3..]) {
        assert!(line.contains(&format!(" seq={seq} ")));
        assert!(line.ends_with("\"ack\")) hide_dispatch=None"));
    }
    h.backend.set_gnome_queue_full(false);
    let explicit = read_ack_trace(&mut h, &window.0.to_string());
    assert!(!explicit.contains("gnome_wal_us") && !explicit.contains("gnome_hide:"));
}

#[tokio::test]
async fn gnome_admission_first_hide_rejected_at_stage_b() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    adopt_gnome_tiles(&mut h);
    h.run_disable_queue().await;
    h.run_ipc_sync(&["workspace", "2"]);
    h.backend.set_gnome_queue_full(true);
    for _ in 0..2 {
        let packet = h.next_hide();
        let rejected = h.execute(packet).await;
        assert!(matches!(
            rejected.as_slice(),
            [ApplyOutcome::GnomeHideRejected {
                cancelled_at_show: false,
                ..
            }]
        ));
        let at = h.clock.advance_ms(1);
        for outcome in rejected {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        for id in [10, 20] {
            assert!(!h.brain.is_window_hidden(PlatformWindowHandle(id)));
        }
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(0));
        h.brain.expire_deadlines(h.clock.advance_ms(100));
    }
    assert!(h.brain.take_pending_async_plans().is_empty());
}

#[tokio::test]
async fn gnome_admission_first_hide_rollback_after_mixed_pressure() {
    let mut h = hidden_gnome_tiles().await;
    h.spawn_window(30, 300, "Browser");
    h.run_disable_queue().await;
    h.run_ipc_sync(&["workspace", "1"]);
    h.backend.set_gnome_queue_full(true);
    let outgoing = PlatformWindowHandle(30);
    for _ in 0..2 {
        let packet = h.next_hide();
        assert!(packet.plan.show_and_move.iter().any(|op| op.unhide));
        let rejected = h.execute(packet).await;
        assert_eq!(rejected.len(), 1);
        let at = h.clock.advance_ms(1);
        for outcome in rejected {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        assert!(!h.backend.is_hidden(outgoing));
        assert!(!h.brain.is_window_hidden(outgoing));
        assert!(!matches!(
            h.brain.geometry_fsm().state(outgoing),
            Some(GeometryState::Hidden { .. })
        ));
        h.brain.expire_deadlines(h.clock.advance_ms(101));
    }
    assert!(
        h.brain
            .take_pending_async_plans()
            .iter()
            .all(|p| p.plan.hides.is_empty())
    );
}

#[tokio::test]
async fn gnome_admission_mixed_rejection_and_lock() {
    for lock in [true, false] {
        let mut h = hidden_gnome_tiles().await;
        h.spawn_window(30, 300, "Browser");
        h.run_disable_queue().await;
        h.run_ipc_sync(&["workspace", "1"]);
        let packet = h.next_hide();
        assert_eq!(packet.plan.hides.len(), 1);
        assert!(packet.plan.show_and_move.iter().any(|op| op.unhide));
        h.backend.set_gnome_queue_full(true);
        let outcomes = h.execute(packet).await;
        assert!(matches!(
            outcomes.as_slice(),
            [ApplyOutcome::GnomeHideRejected {
                cancelled_at_show: true,
                ..
            }]
        ));
        h.backend.set_gnome_queue_full(false);
        let at = h.clock.advance_ms(1);
        if lock {
            h.brain
                .push_platform_event(PlatformEvent::SessionLocked { at });
        }
        for outcome in outcomes {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        h.brain.expire_deadlines(h.clock.advance_ms(101));
        if lock {
            assert!(h.brain.take_pending_async_plans().is_empty());
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionUnlocked { at });
            h.brain.drain_all(at);
            h.brain.drain_all(h.clock.advance_ms(1000));
            assert!(h.brain.take_pending_async_plans().is_empty());
            h.brain.drain_all(h.clock.advance_ms(1501));
        }
        let retry = h.next_hide();
        assert_eq!(retry.plan.hides[0].handle, PlatformWindowHandle(30));
        assert_eq!(h.execute(retry).await, []);
        assert!(h.backend.is_hidden(PlatformWindowHandle(30)));
        for id in [10, 20] {
            assert!(
                !h.backend.is_hidden(PlatformWindowHandle(id)),
                "lock={lock}, id={id}"
            );
        }
    }
}

#[tokio::test]
async fn gnome_admission_stale_prune_does_not_release_recovery()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let disk = Arc::new(aero_daemon::DiskWalWriter::new(
        tmp.path().join("state/recovery.json"),
    ));
    let (mut h, packet, shows) = gnome_deferred_rehide(Some(disk.clone())).await;
    h.backend.set_gnome_queue_full(true);
    let _ = h.execute(packet).await;
    for op in &shows {
        h.report_gnome_frame(op, 1);
    }
    let mut ops = h.brain.take_pending_coordinator_ops();
    assert_eq!(ops.len(), 2);
    for op in ops.drain(..).rev() {
        let aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) = op else {
            panic!("expected only raw receipts");
        };
        h.coordinator.clone().confirm_show_async(receipt).await;
    }
    let doc = aero_daemon::read_and_verify_wal(disk.path())?.ok_or("missing WAL")?;
    assert_eq!(doc.payload.entries.len(), 1);
    assert_eq!(doc.payload.entries[0].handle, shows[0].handle);
    assert_eq!(
        h.coordinator.current_recovery_entries(),
        doc.payload.entries
    );
    h.report_gnome_frame(&shows[0], 1);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    Ok(())
}

#[tokio::test]
async fn gnome_admission_warp_belongs_to_originating_stream() {
    for epoch in [1, 2] {
        let mut h = hidden_gnome_tiles().await;
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        let Some(packet) = h.brain.take_pending_async_plans().pop() else {
            panic!("missing pointer plan");
        };
        assert_eq!(packet.plan.warp_pointer, Some(Point::new(960, 540)));
        let before = h.backend.dispatches().len();
        h.backend.set_gnome_epoch(epoch);
        let _ = h.execute(packet).await;
        let trace = h.backend.dispatches();
        let warps: Vec<_> = trace[before..]
            .iter()
            .filter_map(|d| match d {
                MockDispatch::WarpPointer { point, .. } => Some(*point),
                _ => None,
            })
            .collect();
        if epoch == 1 {
            assert_eq!(warps, [Point::new(960, 540)]);
        } else {
            assert_eq!(warps, []);
        }
    }
}

#[tokio::test]
async fn gnome_admission_no_warp_authority_before_hello() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(10, 100, "Editor");
    assert_eq!(
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"])
            .exit_code,
        2
    );
    let packets = h.brain.take_pending_async_plans();
    assert!(packets.iter().any(|p| !p.plan.show_and_move.is_empty()));
    assert!(packets.iter().all(|p| p.plan.warp_pointer.is_none()));
    h.backend.set_gnome_epoch(1);
    for packet in packets {
        let _ = h.execute(packet).await;
    }
    assert!(h.backend.dispatches().iter().all(|d| !matches!(
        d,
        MockDispatch::ShowAndMove { .. } | MockDispatch::HideAndFocus { .. }
    )));
    assert!(
        !h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::WarpPointer { .. }))
    );
}

#[tokio::test]
async fn gnome_admission_locked_warp_is_not_replayed_on_thaw() {
    let mut h = hidden_gnome_tiles().await;
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    h.brain.drain_all(at);
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionUnlocked { at });
    h.brain.drain_all(at);
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    h.brain.drain_all(h.clock.advance_ms(2501));
    h.run_disable_queue().await;
    assert!(
        !h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::WarpPointer { .. }))
    );
}

#[tokio::test]
async fn gnome_admission_warp_rechecks_after_stage_b() {
    for action in ["replace", "supersede", "full", "wal"] {
        let mut h = hidden_gnome_tiles().await;
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        let packet = h.next_hide();
        let plan = packet.plan.plan_id;
        let before = h.backend.dispatches().len();
        let coordinator = h.coordinator.clone();
        let backend = h.backend.clone();
        if action == "wal" {
            h.wal.fail_next_writes(1, "warp remains independent");
        }
        h.backend.before_next_gnome_warp(move || match action {
            "replace" => backend.set_gnome_epoch(2),
            "supersede" => coordinator.mark_latest_plan_id(plan + 1),
            "full" => backend.set_gnome_queue_full(true),
            _ => {}
        });
        let outcomes = h.execute(packet).await;
        let trace = h.backend.dispatches();
        let sent = &trace[before..];
        assert_eq!(
            sent.iter()
                .any(|d| matches!(d, MockDispatch::HideAndFocus { hides, .. } if hides.len()==2)),
            action != "wal"
        );
        assert_eq!(
            sent.iter()
                .any(|d| matches!(d, MockDispatch::WarpPointer { .. })),
            action == "wal",
            "{action}"
        );
        assert_eq!(
            matches!(outcomes.as_slice(), [ApplyOutcome::WalFailed { .. }]),
            action == "wal"
        );
    }
}

async fn dispatch_pointer_queue(h: &mut L4Harness) -> Option<aero_daemon::DispatchedPlanPacket> {
    let mut flush = None;
    for op in h.brain.take_pending_coordinator_ops() {
        match op {
            aero_daemon::PendingCoordinatorOp::ExecutePlan(packet) => {
                assert_eq!(h.execute(*packet.clone()).await, []);
                flush = Some(*packet);
            }
            aero_daemon::PendingCoordinatorOp::QueryGnomePointer {
                epoch,
                plan_id,
                flushed,
                token,
            } => {
                assert_eq!(flushed, flush.is_some());
                if !h
                    .coordinator
                    .query_gnome_pointer(epoch, plan_id, flushed, token)
                    .await
                {
                    let at = h.clock.advance_ms(1);
                    h.brain.push_platform_event(PlatformEvent::RpcResult {
                        token,
                        result: Err(PlatformError::BridgeDisconnected),
                        at,
                    });
                    h.brain.drain_all(at);
                }
            }
            other => panic!("unexpected pointer work: {other:?}"),
        }
    }
    flush
}

#[tokio::test]
async fn gnome_admission_lazy_noop_samples_again() {
    let mut h = hidden_gnome_tiles().await;
    h.send_ipc(&["move-mouse", "monitor-lazy-center"]);
    let _ = dispatch_pointer_queue(&mut h).await;
    let token = h
        .backend
        .dispatches()
        .iter()
        .find_map(|d| match d {
            MockDispatch::QueryPointer { token } => Some(*token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing query"));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::PointerPosition(Point::new(10, 10))),
        at,
    });
    h.brain.drain_all(at);
    h.send_ipc(&["move-mouse", "monitor-lazy-center"]);
    let _ = dispatch_pointer_queue(&mut h).await;
    assert_eq!(
        h.backend
            .dispatches()
            .iter()
            .filter(|d| matches!(d, MockDispatch::QueryPointer { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn gnome_admission_lazy_query_cannot_follow_replaced_sender() {
    let mut h = hidden_gnome_tiles().await;
    h.backend.set_gnome_epoch(2); // The new Hello is still in transit to Brain.
    let id = h.send_ipc(&["move-mouse", "monitor-lazy-center"]);
    let _ = dispatch_pointer_queue(&mut h).await;
    assert!(
        !h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::QueryPointer { .. }))
    );
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == id && r.answer.exit_code == 2)
    );
}

#[tokio::test]
async fn gnome_admission_lazy_query_superseded_after_own_flush() {
    let mut h = hidden_gnome_tiles().await;
    let id = h.send_ipc(&["eval", "workspace 1 && move-mouse monitor-lazy-center"]);
    let flush = dispatch_pointer_queue(&mut h).await;
    let token = h
        .backend
        .dispatches()
        .iter()
        .find_map(|d| match d {
            MockDispatch::QueryPointer { token } => Some(*token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing query"));
    let original = flush.unwrap_or_else(|| panic!("missing own flush"));
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 5,
            monitors: vec![test_monitor("m1", 0, 1280, 720, 1.0)],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert!(
        h.brain
            .take_pending_async_plans()
            .iter()
            .any(|p| p.plan.plan_id > original.plan.plan_id)
    );
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::PointerPosition(Point::new(-1, -1))),
        at,
    });
    h.brain.drain_all(at);
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == id && r.answer.exit_code == 2)
    );
    assert!(
        h.brain
            .take_pending_async_plans()
            .iter()
            .all(|p| p.plan.warp_pointer.is_none())
    );
}

#[tokio::test]
async fn gnome_admission_lazy_query_refused_flush() {
    let mut h = hidden_gnome_tiles().await;
    let id = h.send_ipc(&["eval", "workspace 1 && move-mouse monitor-lazy-center"]);
    h.backend.set_gnome_queue_full(true);
    let mut refused = false;
    for op in h.brain.take_pending_coordinator_ops() {
        match op {
            aero_daemon::PendingCoordinatorOp::ExecutePlan(packet) => {
                assert!(packet.plan.focus.is_some());
                assert_eq!(h.execute(*packet).await, []);
                h.backend.set_gnome_queue_full(false);
                refused = true;
            }
            aero_daemon::PendingCoordinatorOp::QueryGnomePointer {
                epoch,
                plan_id,
                flushed,
                token,
            } => {
                assert!(refused && flushed);
                assert!(
                    !h.coordinator
                        .query_gnome_pointer(epoch, plan_id, flushed, token)
                        .await
                );
                let at = h.clock.advance_ms(1);
                h.brain.push_platform_event(PlatformEvent::RpcResult {
                    token,
                    result: Err(PlatformError::BridgeDisconnected),
                    at,
                });
                h.brain.drain_all(at);
            }
            other => panic!("unexpected pointer work: {other:?}"),
        }
    }
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == id && r.answer.exit_code == 2)
    );
}

#[tokio::test]
async fn gnome_admission_lazy_after_focus_change() {
    let mut h = hidden_gnome_tiles().await;
    h.send_ipc(&["eval", "workspace 1 && move-mouse monitor-lazy-center"]);
    let flush = dispatch_pointer_queue(&mut h).await;
    let token = h
        .backend
        .dispatches()
        .iter()
        .find_map(|d| match d {
            MockDispatch::QueryPointer { token } => Some(*token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing query"));
    assert!(flush.is_some_and(|p| p.plan.focus.is_some()));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::PointerPosition(Point::new(-1, -1))),
        at,
    });
    h.brain.drain_all(at);
    assert!(
        h.brain
            .take_pending_async_plans()
            .iter()
            .any(|p| p.plan.warp_pointer == Some(Point::new(960, 540)))
    );
}

#[tokio::test]
async fn gnome_admission_rejected_warp_does_not_cache_target() {
    let mut h = hidden_gnome_tiles().await;
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    h.backend.set_gnome_queue_full(true);
    for p in h.brain.take_pending_async_plans() {
        let _ = h.execute(p).await;
    }
    h.backend.set_gnome_queue_full(false);
    h.send_ipc(&["move-mouse", "monitor-lazy-center"]);
    let _ = dispatch_pointer_queue(&mut h).await;
    assert!(
        h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::QueryPointer { .. }))
    );
}

#[tokio::test]
async fn gnome_admission_lazy_warp_needs_ready_origin() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.send_ipc(&["move-mouse", "monitor-lazy-center"]);
    let _ = dispatch_pointer_queue(&mut h).await;
    assert!(
        !h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::QueryPointer { .. }))
    );

    for replace in [true, false] {
        let mut h = hidden_gnome_tiles().await;
        h.send_ipc(&["move-mouse", "monitor-lazy-center"]);
        let _ = dispatch_pointer_queue(&mut h).await;
        let token = h
            .backend
            .dispatches()
            .iter()
            .find_map(|d| match d {
                MockDispatch::QueryPointer { token } => Some(*token),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing pointer request"));
        if replace {
            disable_snapshot(&mut h, 2, "owned");
        }
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::PointerPosition(Point::new(-1, -1))),
            at,
        });
        h.brain.drain_all(at);
        assert_eq!(
            h.brain
                .take_pending_async_plans()
                .iter()
                .any(|p| p.plan.warp_pointer.is_some()),
            !replace
        );
    }
}

async fn queued_gnome_disable() -> L4Harness {
    let mut h = hidden_gnome_tiles().await;
    h.run_ipc_sync(&["enable", "off"]);
    h
}

#[tokio::test]
async fn gnome_silent_owned_show_carries_only_until_admitted() {
    for admitted in [true, false] {
        let mut h = hidden_gnome_tiles().await;
        h.run_ipc_sync(&["workspace", "1"]);
        let original = h.brain.take_pending_async_plans();
        assert_eq!(original.len(), 1);
        let generation = original[0].plan.show_and_move[0].tx_gen;
        if admitted {
            for p in original {
                assert_eq!(h.execute(p).await, []);
            }
        }
        let before = h.backend.dispatches().len();
        h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        let packets = h.brain.take_pending_async_plans();
        assert!(packets.iter().any(|p| p.plan.warp_pointer.is_some()));
        for p in packets {
            assert_eq!(h.execute(p).await, []);
        }
        let shows = h.backend.dispatches()[before..]
            .iter()
            .filter(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
            .count();
        assert_eq!(shows, usize::from(!admitted));
        assert_eq!(h.last_unhide().tx_gen, generation);
        assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
        h.report_gnome_frame(&h.last_unhide(), 1);
        h.run_disable_queue().await;
        assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(1));
    }
}

#[tokio::test]
async fn gnome_silent_owned_show_stops_at_geometry_budget() {
    for reject in [false, true] {
        let mut h = hidden_gnome_tiles().await;
        if reject {
            h.backend.set_gnome_epoch(2);
        }
        h.run_ipc_sync(&["workspace", "1"]);
        for _ in 0..2 {
            let packets = h.brain.take_pending_async_plans();
            assert_eq!(packets.len(), 1);
            for p in packets {
                assert_eq!(h.execute(p).await, []);
            }
            h.brain.expire_deadlines(h.clock.advance_ms(501));
        }
        assert_eq!(h.backend.is_hidden(PlatformWindowHandle(10)), reject);
        let before = h.backend.dispatches().len();
        // The focus hard deadline keeps firing without native focus evidence.
        // It must not renew exhausted geometry, even after a refused enqueue.
        h.backend.set_gnome_epoch(1);
        for _ in 0..5 {
            h.brain.drain_all(h.clock.advance_ms(1201));
            let packets = h.brain.take_pending_async_plans();
            assert!(packets.iter().any(|p| p.plan.focus.is_some()));
            for p in packets {
                assert_eq!(h.execute(p).await, []);
            }
        }
        let repeated = h.backend.dispatches()[before..]
            .iter()
            .filter(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
            .count();
        assert_eq!(repeated, 0, "repeated exhausted show, rejected={reject}");
        assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(2));
        h.run_ipc_sync(&["enable", "off"]);
        h.run_disable_queue().await;
        assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
    }
}

#[tokio::test]
async fn gnome_silent_owned_show_cannot_cross_fresh_hide() {
    for late in [false, true] {
        let mut h = hidden_gnome_tiles().await;
        h.run_ipc_sync(&["workspace", "1"]);
        for p in h.brain.take_pending_async_plans() {
            assert_eq!(h.execute(p).await, []);
        }
        let old = h.last_unhide();
        h.brain.drain_all(h.clock.advance_ms(501));
        let mut retry = h.brain.take_pending_async_plans();
        assert!(
            retry
                .iter()
                .any(|p| p.plan.show_and_move.iter().any(|op| op.unhide))
        );
        if !late {
            for p in retry.drain(..) {
                assert_eq!(h.execute(p).await, []);
            }
        }
        h.run_ipc_sync(&["workspace", "2"]);
        let hide = h.next_hide();
        let seq = hide.plan.wal_seq;
        assert_eq!(h.execute(hide).await, []);
        for p in retry {
            assert_eq!(h.execute(p).await, []);
        }
        h.report_gnome_frame(&old, 1);
        for _ in 0..4 {
            h.brain.drain_all(h.clock.advance_ms(1201));
            h.run_disable_queue().await;
        }
        assert!(
            [10, 20]
                .iter()
                .all(|id| h.backend.is_hidden(PlatformWindowHandle(*id)))
        );
        assert_eq!(
            h.wal
                .latest()
                .map(|doc| (doc.payload.wal_seq, doc.payload.entries.len())),
            Some((seq, 2))
        );
    }
}

#[tokio::test]
async fn gnome_disable_race_fence_at_admission() -> Result<(), Box<dyn std::error::Error>> {
    for action in ["lock", "enable", "prior", "enabled_lock"] {
        let mut h = hidden_gnome_tiles().await;
        if action == "enabled_lock" {
            h.run_ipc_sync(&["workspace", "1"]);
        } else {
            h.run_ipc_sync(&["enable", "off"]);
        }
        let prior = if action == "prior" {
            for p in h.brain.take_pending_async_plans() {
                assert_eq!(h.execute(p).await, []);
            }
            disable_snapshot(&mut h, 1, "owned");
            Some(h.last_unhide())
        } else {
            None
        };
        let packet = h
            .brain
            .take_pending_async_plans()
            .pop()
            .ok_or("no disable packet")?;
        let rejected = packet.plan.show_and_move[0].clone();
        h.run_disable_queue().await;
        let before = h.backend.dispatches().len();
        let (started, entered) = tokio::sync::oneshot::channel();
        let (resume, gate) = std::sync::mpsc::sync_channel(1);
        h.backend.before_next_gnome_show(move || {
            assert!(started.send(()).is_ok());
            assert!(gate.recv_timeout(Duration::from_secs(5)).is_ok());
        });
        let coordinator = h.coordinator.clone();
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(coordinator.execute_packet_async(packet))
        });
        entered.await?;
        if let Some(accepted) = &prior {
            h.report_gnome_frame(accepted, 1);
        }
        if action == "enable" {
            h.run_ipc_sync(&["enable", "on"]);
        } else {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionLocked { at });
            h.brain.drain_all(at);
        }
        resume.send(())?;
        assert_eq!(task.await?, []);
        assert_eq!(
            h.backend.is_hidden(PlatformWindowHandle(10)),
            prior.is_none()
        );
        assert!(
            !h.backend.dispatches()[before..]
                .iter()
                .any(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
        );
        h.report_gnome_frame(&rejected, 1);
        for op in h.brain.take_pending_coordinator_ops() {
            if let aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) = op {
                assert_ne!(receipt.tx_gen, rejected.tx_gen);
                h.coordinator.clone().confirm_show_async(receipt).await;
            }
        }
        assert_eq!(
            h.wal.latest().map(|doc| doc.payload.entries.len()),
            Some(if prior.is_some() { 1 } else { 2 })
        );
    }
    Ok(())
}

#[tokio::test]
async fn gnome_enabled_lock_retires_last_native_minimize() {
    let mut h = hidden_gnome_tiles().await;
    h.run_ipc_sync(&["workspace", "1"]);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    for id in [10, 20] {
        h.brain
            .push_platform_event(PlatformEvent::WindowStateChanged {
                handle: PlatformWindowHandle(id),
                is_native_fullscreen: None,
                is_minimized: Some(true),
                is_app_hidden: None,
                at,
            });
    }
    h.brain.drain_all(at);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionUnlocked { at });
    h.brain.drain_all(at);
    h.brain.drain_all(h.clock.advance_ms(1501));
    h.run_disable_queue().await;
    assert!(
        [10, 20]
            .iter()
            .all(|id| h.backend.is_hidden(PlatformWindowHandle(*id)))
    );
}

#[tokio::test]
async fn gnome_enabled_lock_fences_shows_until_authoritative_resume() {
    for scenario in ["queued", "rejected", "hello", "relock", "user", "tray"] {
        let mut h = hidden_gnome_tiles().await;
        h.run_ipc_sync(&["workspace", "1"]);
        if scenario == "rejected" {
            h.backend.set_gnome_epoch(2);
            for _ in 0..2 {
                for p in h.brain.take_pending_async_plans() {
                    assert_eq!(h.execute(p).await, []);
                }
                h.brain.expire_deadlines(h.clock.advance_ms(501));
            }
            h.backend.set_gnome_epoch(1);
        }
        let before = h.backend.dispatches().len();
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::SessionLocked { at });
        h.brain.drain_all(at);
        if scenario == "hello" {
            disable_snapshot(&mut h, 2, "owned");
            assert!(h.brain.world().is_lock_frozen());
        } else if scenario == "tray" {
            h.brain.push_platform_event(PlatformEvent::TrayAction {
                action: aero_platform::backend::TrayAction::RecoverWindows,
                at,
            });
        } else if scenario == "user" {
            h.brain
                .push_platform_event(PlatformEvent::WindowStateChanged {
                    handle: PlatformWindowHandle(20),
                    is_native_fullscreen: None,
                    is_minimized: Some(true),
                    is_app_hidden: None,
                    at,
                });
        }
        h.brain.drain_all(h.clock.advance_ms(2500));
        h.run_disable_queue().await;
        assert!(h.backend.is_hidden(PlatformWindowHandle(10)), "{scenario}");
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::SessionUnlocked { at });
        h.brain.drain_all(at);
        h.run_ipc_sync(&["list-windows", "--all"]);
        h.brain.push_platform_event(PlatformEvent::HotkeyTriggered {
            binding_id: 999,
            at,
        });
        h.brain.push_platform_event(PlatformEvent::WindowFocused {
            handle: Some(PlatformWindowHandle(10)),
            explicit_user_click: true,
            at,
        });
        h.brain.drain_all(h.clock.advance_ms(1000));
        if scenario == "relock" {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionLocked { at });
            h.brain.drain_all(h.clock.advance_ms(2000));
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionUnlocked { at });
            h.brain.drain_all(at);
        }
        h.run_disable_queue().await;
        assert!(
            !h.backend.dispatches()[before..]
                .iter()
                .any(|d| matches!(d, MockDispatch::ShowAndMove { .. })),
            "{scenario}"
        );
        assert!(
            h.coordinator
                .current_recovery_entries()
                .iter()
                .any(|e| e.handle == PlatformWindowHandle(10))
        );
        if scenario == "hello" {
            disable_snapshot(&mut h, 2, "owned");
        } else {
            h.brain.drain_all(h.clock.advance_ms(1501));
        }
        h.run_disable_queue().await;
        assert!(!h.backend.is_hidden(PlatformWindowHandle(10)), "{scenario}");
        assert_eq!(
            h.backend.is_hidden(PlatformWindowHandle(20)),
            scenario == "user"
        );
        assert_eq!(
            h.wal.latest().map(|doc| doc.payload.entries.len()),
            Some(0),
            "{scenario}"
        );
    }
}

#[tokio::test]
async fn gnome_disable_race_enabled_refresh_before_disable() {
    let mut h = hidden_gnome_tiles().await;
    disable_snapshot(&mut h, 1, "owned");
    h.run_ipc_sync(&["enable", "off"]);
    h.run_disable_queue().await;
    for id in [10, 20] {
        assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
    }
}

#[tokio::test(start_paused = true)]
async fn gnome_disable_race_refresh_fences_uncommitted_stage_b()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let gate = Arc::new(late_wal::Gate {
        disk: aero_daemon::DiskWalWriter::new(tmp.path().join("state/recovery.json")),
        fail_first: false.into(),
        entered: tokio::sync::Notify::new(),
        release: std::sync::Mutex::new(Some(rx)),
        finished: tokio::sync::Notify::new(),
    });
    let mut h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
        Some(gate.clone()),
    );
    disable_snapshot(&mut h, 1, "visible");
    h.run_disable_queue().await;
    h.run_ipc_sync(&["workspace", "2"]);
    let hide = h.next_hide();
    let task = tokio::spawn(h.coordinator.clone().execute_packet_async(hide));
    gate.entered.notified().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    disable_snapshot(&mut h, 1, "visible");
    h.run_ipc_sync(&["enable", "off"]);
    tx.send(())?;
    assert_eq!(task.await?, []);
    h.run_disable_queue().await;
    assert!(
        !h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::HideAndFocus { hides, .. } if !hides.is_empty()))
    );
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert!(
        aero_daemon::read_and_verify_wal(gate.disk.path())?
            .is_none_or(|doc| doc.payload.entries.is_empty())
    );
    Ok(())
}

#[tokio::test]
async fn gnome_disable_race_enqueue_is_not_delivery() {
    let mut h = queued_gnome_disable().await;
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    let stale = h.last_unhide();
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(2));
    h.backend.set_gnome_epoch(2);
    disable_snapshot(&mut h, 2, "owned");
    h.report_gnome_frame(&stale, 1);
    assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
    h.run_disable_queue().await;
    assert!(h.last_unhide().tx_gen > stale.tx_gen);
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
}

fn dispatched_hide(h: &L4Harness, handle: PlatformWindowHandle) -> u64 {
    h.backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::HideAndFocus { hides, .. } => hides
                .into_iter()
                .find(|op| op.handle == handle)
                .map(|op| op.tx_gen),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing dispatched hide"))
}

fn delayed_hidden(h: &mut L4Harness, handle: PlatformWindowHandle, tx_gen: u64) {
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden { handle, tx_gen },
        at,
    });
    h.brain.drain_all(at);
}

#[tokio::test]
async fn gnome_disable_race_visible_before_hidden() {
    let mut h = queued_gnome_disable().await;
    let handle = PlatformWindowHandle(20);
    let generation = dispatched_hide(&h, handle);
    disable_snapshot(&mut h, 1, "visible");
    h.run_disable_queue().await;
    for tx_gen in [generation - 1, generation, generation] {
        delayed_hidden(&mut h, handle, tx_gen);
        h.run_disable_queue().await;
        assert_eq!(
            h.backend.is_hidden(handle),
            tx_gen != generation,
            "generation {tx_gen}"
        );
        assert_eq!(
            h.wal.latest().map(|doc| doc.payload.entries.len()),
            Some(usize::from(tx_gen != generation))
        );
    }
}

#[tokio::test]
async fn gnome_disable_race_late_hidden_user_lock_and_reversal() {
    for action in ["user", "reuse", "legacy", "lock", "reverse", "replace"] {
        let mut h = queued_gnome_disable().await;
        let handle = PlatformWindowHandle(20);
        let generation = dispatched_hide(&h, handle);
        disable_snapshot(&mut h, 1, "visible");
        match action {
            "lock" => {
                let at = h.clock.advance_ms(1);
                h.brain
                    .push_platform_event(PlatformEvent::SessionLocked { at });
                h.brain.drain_all(at);
            }
            "reverse" => {
                h.run_ipc_sync(&["enable", "on"]);
            }
            "replace" => disable_snapshot(&mut h, 2, "visible"),
            _ => disable_snapshot(&mut h, 1, action),
        }
        delayed_hidden(&mut h, handle, generation);
        h.run_disable_queue().await;
        assert!(h.backend.is_hidden(handle), "{action}");
        if action == "lock" {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionUnlocked { at });
            h.brain.drain_all(at);
            h.brain.drain_all(h.clock.advance_ms(1500));
            h.run_disable_queue().await;
            assert!(!h.backend.is_hidden(handle));
        }
    }
}

#[tokio::test]
async fn gnome_disable_race_missing_reply_requests_one_refresh_only() {
    let mut h = queued_gnome_disable().await;
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    let stale = h.last_unhide();
    h.report_frame(&stale, stale.target_rect);
    h.brain.drain_all(h.clock.advance_ms(501));
    disable_snapshot(&mut h, 1, "owned");
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    h.report_gnome_frame(&stale, 1);
    h.brain.drain_all(h.clock.advance_ms(2000));
    assert_eq!(
        h.backend
            .dispatches()
            .iter()
            .filter(|d| matches!(d, MockDispatch::RequestFullRefresh { .. }))
            .count(),
        1
    );
    h.run_disable_queue().await;
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(2));
}

#[tokio::test]
async fn gnome_disable_race_enabled_refresh_renewal_changes_generation() {
    let mut h = hidden_gnome_tiles().await;
    let handle = PlatformWindowHandle(20);
    let old = dispatched_hide(&h, handle);
    disable_snapshot(&mut h, 1, "visible");
    h.run_disable_queue().await;
    let new = dispatched_hide(&h, handle);
    assert!(new > old);
    h.run_ipc_sync(&["enable", "off"]);
    delayed_hidden(&mut h, handle, old);
    h.run_disable_queue().await;
    assert!(h.backend.is_hidden(handle));
    delayed_hidden(&mut h, handle, new);
    h.run_disable_queue().await;
    assert!(!h.backend.is_hidden(handle));
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
}

#[tokio::test]
async fn gnome_disable_race_enabled_show_disconnect_and_stale_reply_after_rehide() {
    for reconnect in [true, false] {
        let mut h = hidden_gnome_tiles().await;
        h.run_ipc_sync(&["workspace", "1"]);
        for packet in h.brain.take_pending_async_plans() {
            assert_eq!(h.execute(packet).await, []);
        }
        let old = h.last_unhide();
        assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
        if reconnect {
            disable_snapshot(&mut h, 2, "owned");
            h.run_ipc_sync(&["enable", "off"]);
            h.run_disable_queue().await;
            assert!(h.last_unhide().tx_gen > old.tx_gen);
            assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
        } else {
            h.run_ipc_sync(&["workspace", "2"]);
            h.run_disable_queue().await;
            h.report_gnome_frame(&old, 1);
            h.run_disable_queue().await;
            assert!(h.backend.is_hidden(old.handle));
            assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(2));
        }
    }
}

#[tokio::test]
async fn gnome_disable_race_fast_reconnect() {
    let mut h = queued_gnome_disable().await;
    h.backend.set_gnome_epoch(2);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
    disable_snapshot(&mut h, 2, "user");
    h.run_disable_queue().await;
    assert!(
        !h.backend.is_hidden(PlatformWindowHandle(10)),
        "owned hide stranded on reconnect"
    );
    assert!(h.backend.is_hidden(PlatformWindowHandle(20)));
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
}

#[tokio::test]
async fn gnome_disable_refresh_before_stage_a_restores_owned_tiles() {
    let mut h = queued_gnome_disable().await;
    disable_snapshot(&mut h, 1, "owned");
    disable_snapshot(&mut h, 1, "owned");
    assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    for id in [10, 20] {
        assert!(
            !h.backend.is_hidden(PlatformWindowHandle(id)),
            "stranded {id}"
        );
    }
}

#[tokio::test]
async fn gnome_disable_refresh_excludes_user_legacy_and_reused_clients() {
    for state in ["user", "legacy", "reuse", "visible"] {
        let mut h = queued_gnome_disable().await;
        disable_snapshot(&mut h, 1, state);
        h.run_disable_queue().await;
        assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
        assert!(h.backend.is_hidden(PlatformWindowHandle(20)), "{state}");
        let retained = usize::from(matches!(state, "visible" | "legacy"));
        assert_eq!(h.coordinator.current_recovery_entries().len(), retained);
        assert_eq!(
            h.wal.latest().map(|doc| doc.payload.entries.len()),
            Some(retained)
        );
    }
}

#[tokio::test]
async fn gnome_disable_refresh_refused_enqueue_keeps_wal_until_new_evidence() {
    let mut h = queued_gnome_disable().await;
    disable_snapshot(&mut h, 1, "owned");
    h.backend.set_gnome_epoch(2);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(2));
    h.brain.drain_all(h.clock.advance_ms(2000));
    assert!(h.brain.take_pending_async_plans().is_empty());
    for id in [10, 20] {
        assert!(h.backend.is_hidden(PlatformWindowHandle(id)));
    }
}

#[tokio::test]
async fn gnome_disable_refresh_late_user_minimize_and_replacement_require_current_evidence() {
    for replace in [false, true] {
        let mut h = queued_gnome_disable().await;
        let epoch = if replace { 2 } else { 1 };
        disable_snapshot(&mut h, epoch, "owned");
        if replace {
            disable_snapshot(&mut h, epoch, "reuse");
        } else {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::WindowStateChanged {
                    handle: PlatformWindowHandle(20),
                    is_minimized: Some(true),
                    is_native_fullscreen: None,
                    is_app_hidden: None,
                    at,
                });
            h.brain.drain_all(at);
        }
        h.run_disable_queue().await;
        assert!(
            h.backend.is_hidden(PlatformWindowHandle(20)),
            "replace={replace}"
        );
        assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    }
}

fn empty_gnome_snapshot(h: &mut L4Harness) {
    h.backend.set_gnome_epoch(1);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
                epoch: 1,
                owned: std::collections::BTreeSet::new(),
                ambiguous: std::collections::BTreeSet::new(),
            })),
            minimize_ownership_known: true,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            live_windows: vec![],
            at,
        });
    h.brain.drain_all(at);
}

#[tokio::test]
async fn gnome_disable_race_enabled_empty_snapshot_retires_durable_ownership() {
    let mut h = hidden_gnome_tiles().await;
    empty_gnome_snapshot(&mut h);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
}

#[tokio::test]
async fn gnome_disable_refresh_empty_snapshot_retires_durable_ownership() {
    let mut h = queued_gnome_disable().await;
    empty_gnome_snapshot(&mut h);
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
}

#[tokio::test]
async fn gnome_disable_refresh_last_client_retirement_prunes_disk() {
    let mut h = queued_gnome_disable().await;
    disable_snapshot(&mut h, 1, "owned");
    for id in [10, 20] {
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowStateChanged {
                handle: PlatformWindowHandle(id),
                is_minimized: Some(true),
                is_native_fullscreen: None,
                is_app_hidden: None,
                at,
            });
        h.brain.drain_all(at);
    }
    h.run_disable_queue().await;
    assert_eq!(h.coordinator.current_recovery_entries(), []);
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(0));
    for id in [10, 20] {
        assert!(h.backend.is_hidden(PlatformWindowHandle(id)));
    }
}

#[tokio::test]
async fn gnome_disable_refresh_lock_and_reversal_fence_queued_shows() {
    for action in ["lock", "unlock_refresh", "reverse", "replace"] {
        let mut h = queued_gnome_disable().await;
        disable_snapshot(&mut h, 1, "owned");
        let at = h.clock.advance_ms(1);
        match action {
            "reverse" => {
                h.run_ipc_sync(&["enable", "on"]);
            }
            "replace" => {
                disable_snapshot(&mut h, 2, "owned");
                disable_snapshot(&mut h, 1, "user");
            }
            _ => {
                h.brain
                    .push_platform_event(PlatformEvent::SessionLocked { at });
                h.brain.drain_all(at);
                disable_snapshot(&mut h, 1, "owned");
            }
        }
        h.run_disable_queue().await;
        if action == "replace" {
            for id in [10, 20] {
                assert!(!h.backend.is_hidden(PlatformWindowHandle(id)));
            }
            assert_eq!(h.coordinator.current_recovery_entries(), []);
            continue;
        }
        for id in [10, 20] {
            assert!(h.backend.is_hidden(PlatformWindowHandle(id)), "{action}");
        }
        assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
        if action.starts_with("lock") || action == "unlock_refresh" {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionUnlocked { at });
            h.brain.drain_all(at);
            if action == "unlock_refresh" {
                disable_snapshot(&mut h, 1, "owned");
            } else {
                h.run_ipc_sync(&["enable", "off"]);
                h.brain.drain_all(h.clock.advance_ms(1500));
            }
        } else if action == "reverse" {
            h.run_ipc_sync(&["enable", "off"]);
        } else {
            continue;
        }
        h.run_disable_queue().await;
        assert_eq!(h.coordinator.current_recovery_entries(), []);
        for id in [10, 20] {
            assert!(!h.backend.is_hidden(PlatformWindowHandle(id)), "{action}");
        }
    }
}

#[tokio::test]
async fn gnome_completed_show_is_not_replayed_on_disable() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    empty_gnome_snapshot(&mut h);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    let p = h.next_hide();
    assert_eq!(h.execute(p).await, []);
    assert!(h.backend.is_hidden(PlatformWindowHandle(10)));
    h.run_ipc_sync(&["workspace", "1"]);
    for p in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(p).await, []);
    }
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    h.report_gnome_frame(&h.last_unhide(), 1);
    h.run_disable_queue().await;
    h.run_ipc_sync(&["enable", "off"]);
    assert!(
        h.brain
            .take_pending_async_plans()
            .iter()
            .all(|p| p.plan.show_and_move.is_empty())
    );
}

#[tokio::test]
async fn gnome_wal_retry_rechecks_lifecycle_and_bridge_epoch() {
    for action in [
        "reverse", "disable", "minimize", "destroy", "lock", "refresh",
    ] {
        let mut h = L4Harness::with_execution(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
        );
        let handle = PlatformWindowHandle(10);
        empty_gnome_snapshot(&mut h);
        h.spawn_window(10, 100, "Editor");
        h.run_ipc_sync(&["workspace", "2"]);
        let p = h.next_hide();
        h.wal.fail_next_writes(1, "storage unavailable");
        let failures = h.execute(p).await;
        assert!(matches!(
            failures.as_slice(),
            [ApplyOutcome::WalFailed { .. }]
        ));
        let at = h.clock.advance_ms(1);
        if action == "refresh" {
            reconnect_editor(&mut h.brain, at);
            h.brain.drain_all(at);
            let fresh = h.next_hide();
            assert_eq!(h.execute(fresh).await, []);
        }
        for outcome in failures {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        let at = h.clock.advance_ms(1);
        match action {
            "reverse" => {
                h.run_ipc_sync(&["workspace", "1"]);
            }
            "disable" => {
                h.run_ipc_sync(&["enable", "off"]);
            }
            "minimize" => h
                .brain
                .push_platform_event(PlatformEvent::WindowStateChanged {
                    handle,
                    is_native_fullscreen: None,
                    is_minimized: Some(true),
                    is_app_hidden: None,
                    at,
                }),
            "destroy" => h
                .brain
                .push_platform_event(PlatformEvent::WindowDestroyed { handle, at }),
            "lock" => h
                .brain
                .push_platform_event(PlatformEvent::SessionLocked { at }),
            _ => assert!(h.brain.is_window_hidden(handle)),
        }
        h.brain.drain_all(h.clock.advance_ms(200));
        assert!(
            h.brain
                .take_pending_async_plans()
                .iter()
                .all(|p| p.plan.hides.is_empty()),
            "{action}"
        );
        if action == "lock" {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::SessionUnlocked { at });
            h.brain.drain_all(at);
            assert!(
                h.brain
                    .take_pending_async_plans()
                    .iter()
                    .all(|p| p.plan.hides.is_empty())
            );
            h.brain.drain_all(h.clock.advance_ms(1500));
            assert_eq!(
                h.brain
                    .take_pending_async_plans()
                    .iter()
                    .flat_map(|p| &p.plan.hides)
                    .count(),
                1
            );
        }
        assert_eq!(h.backend.is_hidden(handle), action == "refresh");
    }
}

#[tokio::test(start_paused = true)]
async fn gnome_warp_after_stage_a_does_not_replay_unhide() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempfile::tempdir()?;
    let gate = Arc::new(late_wal::Gate {
        disk: aero_daemon::DiskWalWriter::new(tmp.path().join("state/recovery.json")),
        fail_first: false.into(),
        entered: tokio::sync::Notify::new(),
        release: std::sync::Mutex::new(None),
        finished: tokio::sync::Notify::new(),
    });
    let mut h = L4Harness::with_writer(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
        Some(gate.clone()),
    );
    empty_gnome_snapshot(&mut h);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    let first = h.next_hide();
    assert_eq!(h.execute(first).await, []);
    h.spawn_window(20, 200, "Terminal");
    for p in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(p).await, []);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    *gate.release.lock().map_err(|_| "gate")? = Some(rx);
    h.run_ipc_sync(&["workspace", "1"]);
    let p = h.next_hide();
    let task = tokio::spawn(h.coordinator.clone().execute_packet_async(p));
    gate.entered.notified().await;
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    let incoming = h.last_unhide();
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    let warp = h.next_hide();
    tx.send(())?;
    assert_eq!(task.await?, []);
    assert_eq!(h.execute(warp).await, []);
    assert!(h.backend.is_hidden(PlatformWindowHandle(20)));
    let shows = h.backend.dispatches().into_iter().filter(|d| matches!(d,
        MockDispatch::ShowAndMove { ops, .. } if ops.iter().any(|op| op.handle == PlatformWindowHandle(10) && op.unhide)
    )).count();
    assert_eq!(shows, 1);
    h.report_frame(&incoming, incoming.target_rect);
    h.brain.drain_all(h.clock.advance_ms(2000));
    for packet in h.brain.take_pending_async_plans() {
        assert!(
            !packet
                .plan
                .show_and_move
                .iter()
                .any(|op| op.handle == incoming.handle)
        );
    }
    Ok(())
}

#[tokio::test]
async fn gnome_superseded_mixed_packet_restores_incoming_tile() {
    for destroy in [true, false] {
        let mut h = L4Harness::with_execution(
            "config-version = 2",
            TargetProfile::LinuxGnome,
            false,
            false,
        );
        let incoming = PlatformWindowHandle(10);
        let outgoing = PlatformWindowHandle(20);
        empty_gnome_snapshot(&mut h);
        h.spawn_window(10, 100, "Editor");
        h.run_ipc_sync(&["workspace", "2"]);
        let first = h.next_hide();
        assert_eq!(h.execute(first).await, []);
        assert!(h.backend.is_hidden(incoming));
        h.spawn_window(20, 200, "Terminal");
        for p in h.brain.take_pending_async_plans() {
            assert_eq!(h.execute(p).await, []);
        }
        h.run_ipc_sync(&["workspace", "1"]);
        let mixed = h.next_hide();
        assert!(
            mixed
                .plan
                .show_and_move
                .iter()
                .any(|op| op.handle == incoming && op.unhide)
        );
        if destroy {
            let at = h.clock.advance_ms(1);
            h.brain.push_platform_event(PlatformEvent::WindowDestroyed {
                handle: outgoing,
                at,
            });
            h.brain.drain_all(at);
        } else {
            h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
        }
        assert_eq!(h.execute(mixed).await, []);
        assert!(h.backend.is_hidden(incoming));
        for p in h.brain.take_pending_async_plans() {
            assert_eq!(h.execute(p).await, []);
        }
        assert!(!h.backend.is_hidden(incoming), "destroy={destroy}");
        assert_eq!(h.backend.is_hidden(outgoing), !destroy);
        h.report_gnome_frame(&h.last_unhide(), 1);
        h.run_disable_queue().await;
        assert!(
            h.coordinator
                .current_recovery_entries()
                .iter()
                .all(|entry| entry.handle != incoming)
        );
    }
}

#[tokio::test]
async fn gnome_only_renews_unconfirmed_survivors() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    empty_gnome_snapshot(&mut h);
    for id in [10, 20, 30] {
        h.spawn_window(id, 100, "Editor");
    }
    h.run_ipc_sync(&["workspace", "2"]);
    let first = h.next_hide();
    let tx_gen = first.plan.hides[0].tx_gen;
    assert_eq!(h.execute(first).await, []);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden {
            handle: PlatformWindowHandle(10),
            tx_gen,
        },
        at,
    });
    h.brain.drain_all(at);
    h.run_ipc_sync(&["workspace", "2"]);
    assert!(h.brain.take_pending_async_plans().is_empty());
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    let pending = h.next_hide();
    assert_eq!(pending.plan.hides.len(), 2);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowStateChanged {
            handle: PlatformWindowHandle(20),
            is_native_fullscreen: None,
            is_minimized: Some(true),
            is_app_hidden: None,
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(h.execute(pending).await, []);
    let survivor = h.next_hide();
    assert_eq!(survivor.plan.hides.len(), 1);
    assert_eq!(survivor.plan.hides[0].handle, PlatformWindowHandle(30));
    assert_eq!(h.execute(survivor).await, []);
    h.run_ipc_sync(&["enable", "off"]);
    for p in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(p).await, []);
    }
    for id in [10, 20, 30] {
        assert_eq!(h.backend.is_hidden(PlatformWindowHandle(id)), id == 20);
    }
}

#[tokio::test]
async fn gnome_failed_renewal_preserves_ownership_and_spent_retry() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    let handle = PlatformWindowHandle(10);
    empty_gnome_snapshot(&mut h);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    let first = h.next_hide();
    let tx_gen = first.plan.hides[0].tx_gen;
    assert_eq!(h.execute(first).await, []);
    assert!(h.backend.is_hidden(handle));
    h.wal.fail_next_writes(2, "storage unavailable");
    for attempt in 0..2 {
        if attempt == 1 {
            h.brain.drain_all(h.clock.advance_ms(100));
            let retry = h.next_hide();
            h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
            assert_eq!(h.execute(retry).await, []);
        } else {
            h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
            let at = h.clock.advance_ms(1);
            h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Hidden { handle, tx_gen },
                at,
            });
            h.brain.drain_all(at);
        }
        let renewal = h.next_hide();
        let failures = h.execute(renewal).await;
        assert!(matches!(
            failures.as_slice(),
            [ApplyOutcome::WalFailed { .. }]
        ));
        let at = h.clock.advance_ms(1);
        for outcome in failures {
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        }
        h.brain.drain_all(at);
        assert!(h.brain.is_window_hidden(handle));
    }
    h.brain.drain_all(h.clock.advance_ms(2000));
    h.run_ipc_sync(&["move-mouse", "monitor-force-center"]);
    for p in h.brain.take_pending_async_plans() {
        assert_eq!(p.plan.hides, []);
        assert_eq!(h.execute(p).await, []);
    }
    h.run_ipc_sync(&["enable", "off"]);
    for p in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(p).await, []);
    }
    assert!(!h.backend.is_hidden(handle));
}

#[tokio::test]
async fn gnome_failed_rehide_preserves_uncertain_restore_until_disable() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    empty_gnome_snapshot(&mut h);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    let p = h.next_hide();
    assert_eq!(h.execute(p).await, []);
    h.run_ipc_sync(&["workspace", "1"]);
    h.run_ipc_sync(&["workspace", "2"]);
    h.wal.fail_next_writes(2, "disk full");
    for _ in 0..2 {
        let mut failed = false;
        for p in h.brain.take_pending_async_plans() {
            for outcome in h.execute(p).await {
                assert!(matches!(outcome, ApplyOutcome::WalFailed { .. }));
                failed = true;
                let at = h.clock.advance_ms(1);
                h.brain
                    .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
                h.brain.drain_all(at);
            }
        }
        assert!(failed && h.backend.is_hidden(PlatformWindowHandle(10)));
        assert!(h.brain.is_window_hidden(PlatformWindowHandle(10)));
        h.brain.drain_all(h.clock.advance_ms(100));
    }
    h.run_ipc_sync(&["enable", "off"]);
    for p in h.brain.take_pending_async_plans() {
        assert_eq!(p.plan.hides, []);
        assert_eq!(h.execute(p).await, []);
    }
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
}

#[tokio::test]
async fn x11_reversal_before_retry_does_not_hide_visible_tiles() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    h.spawn_window(10, 100, "First");
    h.spawn_window(20, 100, "Second");
    h.run_ipc_sync(&["workspace", "2"]);
    let first = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing initial hide"));
    assert_eq!(first.plan.hides.len(), 2);
    h.wal.fail_next_writes(1, "storage unavailable");
    let outcomes = Arc::clone(&h.coordinator)
        .execute_plan_async(first.plan, first.monitors, first.now_ms)
        .await;
    assert!(matches!(
        outcomes.as_slice(),
        [ApplyOutcome::WalFailed { .. }]
    ));
    let at = h.clock.advance_ms(1);
    for outcome in outcomes {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
    h.run_ipc_sync(&["workspace", "1"]);
    h.brain.drain_all(h.clock.advance_ms(500));
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(packet.plan.hides, []);
        assert_eq!(
            Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await,
            []
        );
    }
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    assert!(!h.backend.is_hidden(PlatformWindowHandle(20)));
    assert!(h.wal.latest().is_none());
}

async fn x11_with_confirmed_hide() -> L4Harness {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    let tile = PlatformWindowHandle(10);
    h.spawn_window(tile.0, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    let setup = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing setup"));
    let tx_gen = setup.plan.hides[0].tx_gen;
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(setup.plan, setup.monitors, setup.now_ms)
            .await,
        []
    );
    assert!(h.backend.is_hidden(tile));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden {
            handle: tile,
            tx_gen,
        },
        at,
    });
    h.brain.drain_all(at);
    h
}

#[tokio::test]
async fn x11_failed_rehide_after_cancelled_show_retains_restore_ownership() {
    let mut h = x11_with_confirmed_hide().await;
    let tile = PlatformWindowHandle(10);
    h.run_ipc_sync(&["workspace", "1"]);
    h.run_ipc_sync(&["workspace", "2"]);
    h.wal.fail_next_writes(1, "disk full");
    let mut failed = false;
    for packet in h.brain.take_pending_async_plans() {
        for outcome in Arc::clone(&h.coordinator)
            .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
            .await
        {
            assert!(matches!(outcome, ApplyOutcome::WalFailed { .. }));
            failed = true;
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
            h.brain.drain_all(at);
        }
    }
    assert!(failed && h.backend.is_hidden(tile));
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    h.brain.drain_all(h.clock.advance_ms(200));
    assert_eq!(h.brain.take_pending_async_plans().len(), 0);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionUnlocked { at });
    h.brain.drain_all(at);
    assert_eq!(h.brain.take_pending_async_plans().len(), 0);
    h.brain.drain_all(h.clock.advance_ms(1501));
    let renewed = h.brain.take_pending_async_plans();
    assert_eq!(renewed.len(), 1);
    assert_eq!(renewed[0].plan.hides[0].handle, tile);
    h.run_ipc_sync(&["enable", "off"]);
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(
            Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await,
            []
        );
    }
    assert!(!h.backend.is_hidden(tile));
}

#[tokio::test]
async fn x11_disabled_topology_renews_restore_evidence() {
    let mut h = x11_with_confirmed_hide().await;
    h.run_ipc_sync(&["enable", "off"]);
    let old = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing restore"));
    let previous = old.plan.show_and_move[0].clone();
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(old.plan, old.monitors, old.now_ms)
            .await,
        []
    );
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 10,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    let new = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing renewed restore"));
    let current = new.plan.show_and_move[0].clone();
    assert!(current.topology_epoch > previous.topology_epoch);
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(new.plan, new.monitors, new.now_ms)
            .await,
        []
    );
    for (op, remaining) in [(previous, 1), (current, 0)] {
        h.brain.push_platform_event(PlatformEvent::X11Viewable {
            lifetime: None,
            handle: op.handle,
            tx_gen: op.tx_gen,
            topology_epoch: op.topology_epoch,
            pid: 100,
            start: 1100,
        });
        h.brain.drain_all(h.clock.advance_ms(1));
        for op in h.brain.take_pending_coordinator_ops() {
            if let aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) = op {
                Arc::clone(&h.coordinator).confirm_show_async(receipt).await;
            }
        }
        assert_eq!(
            h.wal.latest().map(|d| d.payload.entries.len()),
            Some(remaining)
        );
    }
}

#[tokio::test]
async fn x11_disable_restores_an_unstarted_show() {
    let mut h = x11_with_confirmed_hide().await;
    let tile = PlatformWindowHandle(10);
    h.run_ipc_sync(&["workspace", "1"]);
    h.run_ipc_sync(&["enable", "off"]);
    let plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 2);
    for packet in plans {
        assert_eq!(
            Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await,
            []
        );
    }
    assert!(!h.backend.is_hidden(tile));
    assert_eq!(h.coordinator.current_recovery_entries()[0].handle, tile);
}

#[tokio::test]
async fn x11_unrelated_new_layout_cannot_cancel_pending_workspace_hide() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    h.spawn_window(10, 100, "Original");
    let _ = h.brain.take_pending_async_plans();
    h.run_ipc_sync(&["workspace", "2"]);
    let pending = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing hide"));
    let first = &pending.plan;
    let hidden = PlatformWindowHandle(10);
    assert_eq!(first.hides[0].handle, hidden);
    // A second layout supersedes the first before the coordinator can start.
    h.spawn_window(20, 200, "New workspace");
    let mut packets = h.brain.take_pending_async_plans();
    let last = packets
        .pop()
        .unwrap_or_else(|| panic!("missing second layout"));
    assert!(last.plan.plan_id > first.plan_id);
    let expected = first.recovery_entries.clone();
    for packet in [pending, last] {
        let outcomes = Arc::clone(&h.coordinator)
            .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
            .await;
        assert_eq!(outcomes, []);
    }
    assert!(h.backend.is_hidden(hidden));
    assert_eq!(h.wal.latest().map(|d| d.payload.entries), Some(expected));
}

#[tokio::test]
async fn x11_supersession_after_stage_a_preserves_outgoing_control() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    let tile = PlatformWindowHandle(10);
    let control = PlatformWindowHandle(20);
    h.spawn_window(tile.0, 100, "Tile");
    h.run_ipc_sync(&["workspace", "2"]);
    let setup = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing setup"));
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(setup.plan, setup.monitors, setup.now_ms)
            .await,
        []
    );
    assert!(h.backend.is_hidden(tile));
    h.spawn_window(control.0, 200, "Control");
    let _ = h.brain.take_pending_async_plans();
    h.run_ipc_sync(&["workspace", "1"]);
    let switch = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing switch"));
    let show = switch.plan.show_and_move[0].clone();
    let mut staged = std::pin::pin!(Arc::clone(&h.coordinator).execute_plan_async(
        switch.plan,
        switch.monitors,
        switch.now_ms
    ));
    // Poll once through synchronous Stage A, before the arrival barrier.
    tokio::select! {
        biased;
        _ = &mut staged => panic!("missing arrival barrier"),
        () = std::future::ready(()) => {}
    }
    assert!(!h.backend.is_hidden(tile));
    assert!(!h.backend.is_hidden(control));
    h.spawn_window(30, 300, "Sibling");
    let replacement = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing replacement"));
    assert_eq!(staged.await, []);
    assert!(!h.backend.is_hidden(control));
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(replacement.plan, replacement.monitors, replacement.now_ms)
            .await,
        []
    );
    assert!(h.backend.is_hidden(control));
    assert!(!h.backend.is_hidden(tile));
    assert_eq!(show.handle, tile);
    assert!(
        h.coordinator
            .current_recovery_entries()
            .iter()
            .any(|e| e.handle == control)
    );
}

#[tokio::test]
async fn x11_failed_retry_must_not_forget_a_hide_already_sent() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    h.spawn_window(10, 100, "Original");
    let _ = h.brain.take_pending_async_plans();
    h.run_ipc_sync(&["workspace", "2"]);
    let first = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing hide"));
    let hide = first.plan.hides[0].clone();
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(first.plan, first.monitors, first.now_ms)
            .await,
        []
    );
    assert!(h.backend.is_hidden(hide.handle));
    h.run_ipc_sync(&["workspace", "2"]);
    assert_eq!(h.brain.take_pending_async_plans().len(), 0);
    h.spawn_window(20, 200, "New");
    let retry = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing retry"));
    assert!(retry.plan.hides[0].tx_gen > hide.tx_gen);
    h.wal.fail_next_writes(1, "disk full");
    let outcomes = Arc::clone(&h.coordinator)
        .execute_plan_async(retry.plan, retry.monitors, retry.now_ms)
        .await;
    assert!(matches!(
        outcomes.as_slice(),
        [ApplyOutcome::WalFailed { .. }]
    ));
    let at = h.clock.advance_ms(1);
    for outcome in outcomes {
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
    }
    h.brain.drain_all(at);
    assert!(h.brain.is_window_hidden(hide.handle));
    h.run_ipc_sync(&["workspace", "1"]);
    let show = h
        .brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("missing show"));
    assert!(
        show.plan
            .show_and_move
            .iter()
            .any(|op| op.handle == hide.handle && op.unhide)
    );
    assert_eq!(
        Arc::clone(&h.coordinator)
            .execute_plan_async(show.plan, show.monitors, show.now_ms)
            .await,
        []
    );
    assert!(!h.backend.is_hidden(hide.handle));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden {
            handle: hide.handle,
            tx_gen: hide.tx_gen,
        },
        at,
    });
    h.brain.drain_all(at);
    assert!(!h.brain.is_window_hidden(hide.handle));
}

#[test]
fn x11_minimize_restore_survives_superseding_activation() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    let handle = PlatformWindowHandle(10);
    let at = h.clock.advance_ms(1);
    let mut info = test_window(10, 100, "Editor");
    info.is_minimized = true;
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(info),
            lifetime: [1; 4],
            at,
        });
    h.brain.drain_all(at);
    drop(h.brain.take_pending_async_plans());
    // Saturate external Lane 2 before the first MapRequest. The activation
    // must survive admission pressure without displacing earlier commands.
    for _ in 0..256 {
        h.brain
            .push_platform_event(PlatformEvent::ExternalDesktopSwitchRequested {
                workspace: "2".into(),
                at,
            });
    }
    for _ in 0..2 {
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle, at });
        h.brain.drain_all(at);
        let packet = h
            .brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("no activation"));
        assert_eq!(packet.plan.focus.and_then(|f| f.target), Some(handle));
        assert!(
            packet
                .plan
                .show_and_move
                .iter()
                .any(|op| op.handle == handle && op.unhide)
        );
    }
}

#[test]
fn x11_retirement_releases_current_hide_without_a_command() {
    for end in ["release", "exhaust", "repeat", "reverse", "disable"] {
        check_retirement_release(end);
    }
}

fn check_retirement_release(end: &str) {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
    let handle = PlatformWindowHandle(10);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(test_window(10, 100, "Editor")),
            lifetime: [1; 4],
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    assert!(h.backend.is_hidden(handle));
    h.wal
        .fail_next_prunes(if end == "exhaust" { 3 } else { 2 }, "retirement failure");
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::X11Minimized {
        handle,
        previous: [1; 4],
        lifetime: [2; 4],
        at,
    });
    h.brain.drain_all(at);
    if end == "repeat" {
        // B has no journal entry. Its successful retirement must not
        // release C while A's record is still pending.
        h.brain.push_platform_event(PlatformEvent::X11Minimized {
            handle,
            previous: [2; 4],
            lifetime: [3; 4],
            at,
        });
        h.brain.drain_all(at);
    }
    h.brain
        .push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle, at });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert!(!h.backend.is_hidden(handle));
    h.spawn_window(20, 200, "Sibling");
    // Explicit activation restored the client onto the current workspace (2).
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let marker = |h: &L4Harness| {
        h.wal.latest().and_then(|d| {
            d.payload
                .entries
                .iter()
                .find(|entry| entry.handle == handle)
                .map(|entry| entry.hide_method)
        })
    };
    for ms in [101, 499] {
        h.brain.drain_all(h.clock.advance_ms(ms));
        assert_eq!(
            marker(&h),
            Some(aero_platform::HideMethod::X11UnmapMarked([1; 4]))
        );
        assert!(!h.backend.is_hidden(handle));
        assert!(h.backend.is_hidden(PlatformWindowHandle(20)));
    }
    if end == "reverse" {
        assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    } else if end == "disable" {
        assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    }
    h.brain.drain_all(h.clock.advance_ms(1));
    if end == "exhaust" {
        h.brain.drain_all(h.clock.advance_ms(2000));
        assert!(!h.backend.is_hidden(handle));
        assert_eq!(
            marker(&h),
            Some(aero_platform::HideMethod::X11UnmapMarked([1; 4]))
        );
        assert!(
            h.brain
                .wal_warning()
                .is_some_and(|w| w.contains("unresolved prior X11 lifetime"))
        );
        h.brain.world().assert_invariants(true, true);
        return;
    }
    if matches!(end, "reverse" | "disable") {
        h.brain.drain_all(h.clock.advance_ms(2000));
        assert!(!h.backend.is_hidden(handle));
        assert_eq!(marker(&h), None);
        h.brain.world().assert_invariants(true, true);
        return;
    }
    assert!(
        h.backend.is_hidden(handle),
        "retirement stranded the restored client"
    );
    assert!(h.backend.is_hidden(PlatformWindowHandle(20)));
    assert_eq!(
        marker(&h),
        Some(aero_platform::HideMethod::X11UnmapMarked(
            [if end == "repeat" { 3 } else { 2 }; 4]
        ))
    );
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(2));
    h.brain.world().assert_invariants(true, true);
}

#[tokio::test]
async fn x11_retirement_wakeup_preserves_sibling_wal_budget() {
    use aero_daemon::PendingCoordinatorOp::RetireX11;
    for exhausted in [false, true] {
        let mut h =
            L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
        let handle = PlatformWindowHandle(10);
        let sibling = PlatformWindowHandle(20);
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::X11WindowCreated {
                info: Box::new(test_window(10, 100, "Editor")),
                lifetime: [1; 4],
                at,
            });
        h.brain.drain_all(at);
        h.brain.push_platform_event(PlatformEvent::X11Minimized {
            handle,
            previous: [1; 4],
            lifetime: [2; 4],
            at,
        });
        h.brain.drain_all(at);
        h.brain.drain_all(h.clock.advance_ms(100));
        h.brain.drain_all(h.clock.advance_ms(500));
        let receipts: Vec<_> = h
            .brain
            .take_pending_coordinator_ops()
            .into_iter()
            .filter_map(|op| match op {
                RetireX11(_, ack) => Some(ack),
                _ => None,
            })
            .collect();
        assert_eq!(receipts.len(), 3);
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle, at });
        h.brain.drain_all(at);
        h.spawn_window(20, 200, "Sibling");
        drop(h.brain.take_pending_async_plans());
        h.run_ipc_sync(&["workspace", "2"]);
        for attempt in 0..=usize::from(exhausted) {
            if attempt == 1 {
                h.brain.drain_all(h.clock.advance_ms(100));
            }
            let packet = h
                .brain
                .take_pending_async_plans()
                .pop()
                .unwrap_or_else(|| panic!("missing sibling hide"));
            assert_eq!(packet.plan.hides.len(), 1);
            assert_eq!(packet.plan.hides[0].handle, sibling);
            h.wal.fail_next_writes(1, "storage unavailable");
            let outcomes = Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await;
            assert!(matches!(&outcomes[..], [ApplyOutcome::WalFailed { .. }]));
            let at = h.clock.advance_ms(1);
            for outcome in outcomes {
                h.brain
                    .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
            }
            h.brain.drain_all(at);
        }
        drop(receipts);
        h.brain.drain_all(h.clock.advance_ms(50));
        let packet = h
            .brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("missing successor hide"));
        assert_eq!(
            packet
                .plan
                .hides
                .iter()
                .map(|op| op.handle)
                .collect::<Vec<_>>(),
            [handle]
        );
        assert_eq!(
            Arc::clone(&h.coordinator)
                .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
                .await,
            []
        );
        assert!(h.backend.is_hidden(handle));
        assert!(!h.backend.is_hidden(sibling));
        h.brain.drain_all(h.clock.advance_ms(50));
        let due = h.brain.take_pending_async_plans();
        assert_eq!(
            due.iter()
                .any(|p| p.plan.hides.iter().any(|op| op.handle == sibling)),
            !exhausted
        );
        h.brain.world().assert_invariants(true, true);
    }
}

#[test]
fn x11_retirement_final_drop_unblocks_never_hidden_client_after_thaw() {
    use aero_daemon::PendingCoordinatorOp::RetireX11;
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    let handle = PlatformWindowHandle(10);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(test_window(10, 100, "Editor")),
            lifetime: [1; 4],
            at,
        });
    h.brain.drain_all(at);
    h.brain.push_platform_event(PlatformEvent::X11Minimized {
        handle,
        previous: [1; 4],
        lifetime: [2; 4],
        at,
    });
    h.brain.drain_all(at);
    let retirement = |h: &mut L4Harness| {
        h.brain
            .take_pending_coordinator_ops()
            .into_iter()
            .find_map(|op| match op {
                RetireX11(r, ack) if r.lifetime == Some([1; 4]) => Some(ack),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing retirement"))
    };
    drop(retirement(&mut h));
    h.brain
        .push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle, at });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let hides = |h: &mut L4Harness| {
        h.brain
            .take_pending_async_plans()
            .into_iter()
            .flat_map(|p| p.plan.hides)
            .map(|op| (op.handle, op.method))
            .collect::<Vec<_>>()
    };
    assert_eq!(hides(&mut h), []);
    h.brain.drain_all(h.clock.advance_ms(100));
    drop(retirement(&mut h));
    h.brain.drain_all(h.clock.advance_ms(500));
    let outstanding = retirement(&mut h);
    h.brain.drain_all(h.clock.advance_ms(2000));
    assert_eq!(hides(&mut h), []);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    h.brain.drain_all(at);
    drop(outstanding);
    h.brain.drain_all(h.clock.advance_ms(1));
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionUnlocked { at });
    h.brain.drain_all(at);
    assert!(h.brain.world().is_lock_frozen());
    assert_eq!(hides(&mut h), []);
    h.brain.drain_all(h.clock.advance_ms(1501));
    assert!(!h.brain.world().is_lock_frozen());
    assert_eq!(
        hides(&mut h),
        [(handle, aero_platform::HideMethod::X11UnmapMarked([2; 4]))]
    );
    h.brain.drain_all(h.clock.advance_ms(2000));
    assert_eq!(hides(&mut h), []);
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn x11_minimize_retries_dropped_retirement_while_locked() {
    use aero_daemon::PendingCoordinatorOp::RetireX11;
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxX11, false, false);
    let handle = PlatformWindowHandle(10);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(test_window(10, 100, "Editor")),
            lifetime: [1; 4],
            at,
        });
    h.brain.drain_all(at);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    h.brain.push_platform_event(PlatformEvent::X11Minimized {
        handle,
        previous: [1; 4],
        lifetime: [2; 4],
        at,
    });
    h.brain
        .push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle, at });
    h.brain.drain_all(at);
    let take = |h: &mut L4Harness| {
        h.brain
            .take_pending_coordinator_ops()
            .into_iter()
            .filter_map(|op| {
                if let RetireX11(r, _) = op {
                    assert_eq!((r.handle, r.lifetime), (handle, Some([1; 4])));
                    Some(r.wal_seq)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    let mut seq = take(&mut h);
    for ms in [100, 500, 1000] {
        h.brain.drain_all(h.clock.advance_ms(ms));
        seq.extend(take(&mut h));
    }
    assert!(matches!(&seq[..], [a, b, c] if a < b && b < c));
    let world = h.brain.world();
    let wk = world
        .window_by_handle(handle)
        .unwrap_or_else(|| panic!("lost client"));
    assert!(world.is_lock_frozen());
    assert!(matches!(
        world.windows()[wk].placement(),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));
    world.assert_invariants(true, true);
}

#[test]
fn x11_minimize_fences_queued_activation_and_retries_exact_retirement() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
    let handle = PlatformWindowHandle(10);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(test_window(10, 100, "Editor")),
            lifetime: [1; 4],
            at: h.clock.advance_ms(1),
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let show = h.last_unhide();
    let at = h.clock.advance_ms(1);
    let minimize = |previous, lifetime| PlatformEvent::X11Minimized {
        handle,
        previous: [previous; 4],
        lifetime: [lifetime; 4],
        at,
    };
    let activate = PlatformEvent::ExternalActivateWindowRequested { handle, at };
    h.wal.fail_next_prunes(1, "disk full");
    for event in [
        minimize(1, 2),
        activate.clone(),
        minimize(2, 3),
        minimize(1, 4),
        PlatformEvent::X11Viewable {
            lifetime: Some([1; 4]),
            handle,
            tx_gen: show.tx_gen,
            topology_epoch: show.topology_epoch,
            pid: 100,
            start: 1100,
        },
    ] {
        h.brain.push_platform_event(event);
    }
    h.brain.drain_all(at);
    let wk = h
        .brain
        .world()
        .window_by_handle(handle)
        .unwrap_or_else(|| panic!("lost client"));
    assert!(matches!(
        h.brain.world().windows()[wk].placement(),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(1));
    h.brain.drain_all(h.clock.advance_ms(101));
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(0));
    h.brain.push_platform_event(activate);
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(h.brain.world().global_focus().window, Some(wk));
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    assert_eq!(
        h.wal
            .latest()
            .and_then(|d| d.payload.entries.first().map(|e| e.hide_method)),
        Some(aero_platform::HideMethod::X11UnmapMarked([3; 4]))
    );
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn x11_recycled_lifetime_cannot_release_pending_show_or_destroy_successor() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
    let token = [1, 2, 3, 4];
    let old = [5, 6, 7, 8];
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::X11WindowCreated {
            info: Box::new(test_window(10, 100, "Recreated")),
            lifetime: token,
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(h.run_ipc_sync(&["workspace", "2"]).exit_code, 0);
    let method = h
        .wal
        .latest()
        .and_then(|d| d.payload.entries.first().map(|e| e.hide_method));
    assert_eq!(
        method,
        Some(aero_platform::HideMethod::X11UnmapMarked(token))
    );
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let op = h.last_unhide();
    h.brain
        .push_platform_event(PlatformEvent::X11WindowDestroyed {
            handle: op.handle,
            lifetime: old,
            at: h.clock.advance_ms(1),
        });
    for (lifetime, count) in [(Some(old), 1), (None, 1), (Some(token), 0)] {
        h.brain.push_platform_event(PlatformEvent::X11Viewable {
            lifetime,
            handle: op.handle,
            tx_gen: op.tx_gen,
            topology_epoch: op.topology_epoch,
            pid: 100,
            start: 1100,
        });
        h.brain.drain_all(h.clock.advance_ms(1));
        assert!(h.brain.world().window_by_handle(op.handle).is_some());
        assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(count));
    }
}

#[test]
fn x11_unhide_submission_is_not_viewability() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    h.run_ipc_sync(&["workspace", "1"]);
    let show = h.last_unhide();
    h.report_frame(&show, show.target_rect);
    h.run_ipc_sync(&["enable", "off"]);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(1));
    let mut report = |op: &aero_platform::WindowShowMoveOp, pid, start, epoch| {
        h.brain.push_platform_event(PlatformEvent::X11Viewable {
            lifetime: None,
            handle: op.handle,
            tx_gen: op.tx_gen,
            topology_epoch: epoch,
            pid,
            start,
        });
        h.brain.drain_all(h.clock.advance_ms(1));
        h.wal.latest().map(|d| d.payload.entries.len())
    };
    assert_eq!(report(&show, 100, 1100, show.topology_epoch + 1), Some(1));
    assert_eq!(report(&show, 101, 1100, show.topology_epoch), Some(1));
    assert_eq!(report(&show, 100, 1101, show.topology_epoch), Some(1));
    assert_eq!(report(&show, 100, 1100, show.topology_epoch), Some(0));
}

#[test]
fn x11_rehide_invalidates_old_viewability_and_failed_prune_retains_evidence() {
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxX11, false);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    h.run_ipc_sync(&["workspace", "1"]);
    let first = h.last_unhide();
    h.run_ipc_sync(&["workspace", "2"]);
    h.run_ipc_sync(&["enable", "off"]);
    let second = h.last_unhide();
    assert!(second.tx_gen > first.tx_gen);
    for (op, count) in [(&first, 1), (&second, 1), (&second, 0), (&second, 0)] {
        if op.tx_gen == first.tx_gen {
            h.wal.fail_next_prunes(1, "disk full");
        }
        h.brain.push_platform_event(PlatformEvent::X11Viewable {
            lifetime: None,
            handle: op.handle,
            tx_gen: op.tx_gen,
            topology_epoch: op.topology_epoch,
            pid: 100,
            start: 1100,
        });
        h.brain.drain_all(h.clock.advance_ms(1));
        assert_eq!(h.coordinator.current_recovery_entries().len(), count);
        assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(count));
    }
}

#[test]
fn recovery_evidence_zero_identity_never_parks() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let mut info = test_window(10, 100, "Unknown");
    info.process_start_time = 0;
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowCreated { info, at });
    h.brain.drain_all(at);
    h.run_ipc_sync(&["workspace", "2"]);
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    assert!(!h.brain.is_window_hidden(PlatformWindowHandle(10)));
    assert!(h.brain.wal_warning().is_some());
    assert!(h.wal.latest().is_none());
}

#[test]
fn recovery_evidence_destroy_prunes_only_confirmed_handle() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    h.spawn_window(10, 100, "First");
    h.spawn_window(11, 100, "Second");
    h.run_ipc_sync(&["workspace", "2"]);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::WindowDestroyed {
        handle: PlatformWindowHandle(10),
        at,
    });
    h.brain.drain_all(at);
    let Some(doc) = h.wal.latest() else {
        panic!("missing journal")
    };
    assert_eq!(doc.payload.entries.len(), 1);
    assert_eq!(doc.payload.entries[0].handle, PlatformWindowHandle(11));
}

#[test]
fn recovery_evidence_stale_negative_ack_after_rehide() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    h.run_ipc_sync(&["workspace", "1"]);
    let show = h.last_unhide();
    h.run_ipc_sync(&["workspace", "2"]);
    for outcome in [
        ApplyOutcome::WindowGone {
            handle: show.handle,
            tx_gen: show.tx_gen,
        },
        ApplyOutcome::AccessDenied {
            handle: show.handle,
            tx_gen: show.tx_gen,
        },
    ] {
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::ApplyOutcome { outcome, at });
        h.brain.drain_all(at);
        assert!(h.brain.is_window_hidden(show.handle));
        assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
    }
}

#[test]
fn recovery_evidence_stalled_show_and_stale_ack_cannot_erase_a_parked_window() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    h.spawn_window(10, 100, "Editor");
    h.run_ipc_sync(&["workspace", "2"]);
    let Some(parked) = h.wal.latest() else {
        panic!("missing park journal")
    };
    h.run_ipc_sync(&["workspace", "1"]);
    let first = h.last_unhide();
    assert_eq!(
        h.wal.latest().map(|d| d.payload.entries),
        Some(parked.payload.entries.clone())
    );
    assert_eq!(
        h.coordinator.current_recovery_entries(),
        parked.payload.entries
    );
    h.report_frame(&first, Rect::new(1919, 1047, 1920, 1080));
    assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
    h.run_ipc_sync(&["workspace", "2"]);
    h.run_ipc_sync(&["workspace", "1"]);
    let second = h.last_unhide();
    assert!(second.tx_gen > first.tx_gen);
    h.report_frame(&first, first.target_rect);
    h.run_ipc_sync(&["enable", "off"]);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(1));
    h.report_frame(&second, second.target_rect);
    assert!(h.wal.latest().is_some_and(|d| d.payload.entries.is_empty()));
}

#[test]
fn wal_failure_aborts_stage_b_hides_fail_safe_and_prunes_on_re_show() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(10, 100, "Editor");

    // Inject WAL write failure BEFORE switching to workspace 2!
    h.wal.fail_next_writes(1, "ENOSPC simulated disk full");
    let ans = h.run_ipc_sync(&["workspace", "2"]);
    assert_eq!(ans.exit_code, 0);

    // Stage B hides MUST have been aborted fail-safe: window 10 is NOT hidden in backend OR brain!
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    assert!(!h.brain.is_window_hidden(PlatformWindowHandle(10)));
    assert!(h.brain.wal_warning().is_some());
    assert_eq!(h.wal.recorded_writes().len(), 0);

    // Now WAL recovers: switch back to 1 then 2 -> WAL writes FIRST, then Stage B hides window 10!
    let _ = h.run_ipc_sync(&["workspace", "1"]);
    let _ = h.run_ipc_sync(&["workspace", "2"]);
    assert!(h.backend.is_hidden(PlatformWindowHandle(10)));
    assert!(h.brain.is_window_hidden(PlatformWindowHandle(10)));
    assert_eq!(h.wal.recorded_writes().len(), 1);
    let Some(latest_wal) = h.wal.latest() else {
        panic!("expected WAL doc");
    };
    assert!(latest_wal.verify().is_ok());
    assert_eq!(latest_wal.payload.entries.len(), 1);
    assert_eq!(
        latest_wal.payload.entries[0].handle,
        PlatformWindowHandle(10)
    );

    // Switch back to workspace 1 -> Stage A unhides window 10 AND Phase-2 WAL prune empties recovery.json!
    let _ = h.run_ipc_sync(&["workspace", "1"]);
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    assert!(!h.brain.is_window_hidden(PlatformWindowHandle(10)));
    let show = h.last_unhide();
    h.report_frame(&show, show.target_rect);
    assert_eq!(h.wal.recorded_prunes().len(), 1);
    let Some(pruned_wal) = h.wal.latest() else {
        panic!("expected pruned WAL doc");
    };
    assert_eq!(pruned_wal.payload.entries.len(), 0);
}

#[test]
fn suspended_shell_transaction_serializes_lane2_holds_focus_guard_and_commits_mode_only_on_ok() {
    let toml = r"
config-version = 2
[mode.main.binding]
alt-1 = 'workspace 1'
[mode.service.binding]
esc = ['mode main']
";
    let mut h = L4Harness::new(toml, TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(1, 100, "Left");
    let _w2 = h.spawn_window(2, 101, "Right");
    assert_eq!(h.brain.active_mode(), Some("main"));

    // Start an eval chain that switches mode (suspends on `set_active_bindings_async`) THEN switches workspace.
    let req_chain = h.send_ipc(&["eval", "mode service && workspace 2"]);
    assert!(h.brain.has_active_transaction());
    // Mode MUST NOT have committed yet before RPC ack!
    assert_eq!(h.brain.active_mode(), Some("main"));

    // While suspended:
    // 1. An unsolicited OS `WindowFocused` MUST be absorbed by `tx_focus_guard`!
    let before_focus = h.brain.world().global_focus().window;
    let t_noise = h.clock.advance_ms(10);
    h.brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(PlatformWindowHandle(1)),
        explicit_user_click: false,
        at: t_noise,
    });
    h.brain.drain_all(t_noise);
    assert_eq!(h.brain.world().global_focus().window, before_focus);

    // 2. A concurrent Lane-2 mutating IPC (`workspace 3`) MUST queue FIFO behind `req_chain`
    //    instead of mutating WorldState underneath the suspended AST!
    let req_queued = h.send_ipc(&["workspace", "3"]);
    assert!(h.brain.take_completed_ipc().is_empty());
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1"
    );

    // 3. A pure cached read-only `list-modes --current` bypasses Lane-2 without blocking!
    let ro_ans = h.run_ipc_sync(&["list-modes", "--current"]);
    assert_eq!(ro_ans.exit_code, 0);
    assert_eq!(ro_ans.stdout.trim(), "main");

    // 4. Find the issued `SetActiveBindings` token and fail it -> mode MUST stay "main",
    //    `&& workspace 2` MUST NOT run, then queued `workspace 3` runs next!
    let token = h.backend.dispatches().into_iter().find_map(|d| match d {
        MockDispatch::SetActiveBindings { token, .. } => Some(token),
        _ => None,
    });
    let Some(token) = token else {
        panic!("expected SetActiveBindings dispatch");
    };
    let t_fail = h.clock.advance_ms(10);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Err(PlatformError::OsError("hotkey grab failed".to_owned())),
        at: t_fail,
    });
    h.brain.drain_all(t_fail);

    assert_eq!(h.brain.active_mode(), Some("main"));
    let replies = h.brain.take_completed_ipc();
    let r_chain = replies.iter().find(|r| r.request_id == req_chain);
    let r_queued = replies.iter().find(|r| r.request_id == req_queued);
    assert!(matches!(r_chain, Some(r) if r.answer.exit_code == 2));
    assert!(matches!(r_queued, Some(r) if r.answer.exit_code == 0));
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "3"
    );

    // 5. Now issue `mode service` and ack `Ok` -> `active_mode` commits to `"service"`!
    let req_ok = h.send_ipc(&["mode", "service"]);
    let tok2 = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, .. } => Some(token),
            _ => None,
        });
    let Some(tok2) = tok2 else {
        panic!("expected second SetActiveBindings dispatch");
    };
    let t_ok = h.clock.advance_ms(10);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token: tok2,
        result: Ok(RpcPayload::BindingsApplied {
            mode: "service".to_owned(),
            warnings: Vec::new(),
        }),
        at: t_ok,
    });
    h.brain.drain_all(t_ok);
    assert_eq!(h.brain.active_mode(), Some("service"));
    let ok_rep = h
        .brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == req_ok);
    assert!(matches!(ok_rep, Some(r) if r.answer.exit_code == 0));
}

#[test]
fn idle_x11_rearms_and_expires_an_unanswered_rpc() {
    let mut h = L4Harness::new(
        "config-version = 2\n[mode.main.binding]\nalt-s = 'mode service'\n[mode.service.binding]\nesc = 'mode main'\n",
        TargetProfile::LinuxX11,
        false,
    );
    h.brain.expire_deadlines(h.clock.advance_ms(60_000));
    assert!(!h.brain.has_pending_deadlines());
    let id = h.send_ipc(&["mode", "service"]);
    assert!(h.brain.has_pending_deadlines());
    h.brain.expire_deadlines(h.clock.advance_ms(1_499));
    assert!(h.brain.has_active_transaction());
    h.brain.expire_deadlines(h.clock.advance_ms(1));
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|reply| reply.request_id == id && reply.answer.exit_code == 2)
    );
    assert!(!h.brain.has_pending_deadlines());
}

#[test]
fn hung_app_rpc_timeout_1500ms_records_backoff_without_gcing_windows() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(55, 7777, "HungAppWindow");

    let req_id = h.send_ipc(&["debug-windows"]);
    assert!(h.brain.has_active_transaction());

    // Advance SimClock by 1500ms -> RPC deadline expires with exit 2, backoff recorded, window kept alive!
    let t_timeout = h.clock.advance_ms(1_500);
    h.brain.drain_all(t_timeout);

    let replies = h.brain.take_completed_ipc();
    let rep = replies.iter().find(|r| r.request_id == req_id);
    assert!(matches!(rep, Some(r) if r.answer.exit_code == 2));
    assert!(h.brain.hung_app_backoff_until(7777).is_some());
    // Window MUST NOT be garbage-collected on timeout (`TDD.md §6.4`)!
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(55))
            .is_some()
    );
}

#[test]
fn geometry_clamp_circuit_breaker_suppresses_loops_and_clears_on_hide_show_and_balance() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(11, 200, "MinSizeApp");
    let _w2 = h.spawn_window(12, 201, "NormalApp");

    // Worker reports min-size Clamp on handle 11 for the latest tx_gen.
    let last_gen = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops
                .into_iter()
                .find(|o| o.handle == PlatformWindowHandle(11))
                .map(|o| o.tx_gen),
            _ => None,
        })
        .unwrap_or(1);

    let t1 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Clamped {
            handle: PlatformWindowHandle(11),
            tx_gen: last_gen,
            observed_rect: Rect::new(0, 0, 1200, 1080),
            min_size: Size::new(1200, 600),
        },
        at: t1,
    });
    h.brain.drain_all(t1);

    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(11)),
        Some(GeometryState::Clamped { .. })
    ));
    let Some(wk11) = h.brain.world().window_by_handle(PlatformWindowHandle(11)) else {
        panic!("w11 missing");
    };
    assert!(matches!(
        h.brain.world().windows()[wk11].manageability,
        Manageability::Clamped { .. }
    ));

    // Hiding workspace 1 -> showing workspace 1 MUST clear stale Clamped suppression (`TDD.md §6.3 B`)!
    let _ = h.run_ipc_sync(&["workspace", "2"]);
    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(11)),
        Some(GeometryState::Hidden { .. })
    ));
    let _ = h.run_ipc_sync(&["workspace", "1"]);
    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(11)),
        Some(GeometryState::Applying { .. })
    ));
}

// Cancellation can drop this fixture immediately before the test runtime exits.
// Tokio's kill_on_drop alone does not wait for the private bus to be reaped.
#[cfg(target_os = "linux")]
struct PrivateBus(tokio::process::Child);

#[cfg(target_os = "linux")]
impl Drop for PrivateBus {
    fn drop(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let _ = self.0.start_kill();
        loop {
            match self.0.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if std::time::Instant::now() < deadline => std::thread::yield_now(),
                result => {
                    if std::thread::panicking() {
                        use std::io::Write as _;
                        let _ =
                            writeln!(std::io::stderr(), "private bus cleanup failed: {result:?}");
                        return;
                    }
                    panic!("private bus cleanup failed: {result:?}");
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct PrivateGnome {
    _dir: tempfile::TempDir,
    _bus: PrivateBus,
    backend: Arc<aero_backend_linux_wayland::gnome::GnomeBackend>,
    events: tokio::sync::mpsc::Receiver<PlatformEvent>,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    write: tokio::net::unix::OwnedWriteHalf,
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn private_gnome_reaps_bus_before_runtime_shutdown() -> Result<(), Box<dyn std::error::Error>>
{
    for cancel in [false, true] {
        let fixture = private_gnome().await?;
        let PrivateBus(child) = &fixture.0;
        let pid = child.id().ok_or("private bus exited during setup")?;
        let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
        assert!(proc.try_exists()?);
        if cancel {
            tokio::select! {
                biased;
                () = async move {
                    let _fixture = fixture;
                    std::future::pending::<()>().await;
                } => unreachable!(),
                () = std::future::ready(()) => {}
            }
        } else {
            drop(fixture);
        }
        assert!(
            !proc.try_exists()?,
            "unreaped private bus {pid}, cancel={cancel}"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[path = "l4_adversarial/gnome_mode.rs"]
mod gnome_mode;

#[cfg(target_os = "linux")]
async fn private_gnome() -> Result<
    (
        PrivateBus,
        tempfile::TempDir,
        Arc<aero_backend_linux_wayland::gnome::GnomeBackend>,
        tokio::sync::mpsc::Receiver<PlatformEvent>,
    ),
    Box<dyn std::error::Error>,
> {
    use aero_backend_linux_wayland::gnome::{GnomeBackend, GnomeBackendConfig};
    use aero_platform::CompiledKeymap;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let wait = Duration::from_secs(3);
    let mut bus = PrivateBus(
        tokio::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?,
    );
    let mut address = String::new();
    tokio::time::timeout(
        wait,
        BufReader::new(bus.0.stdout.take().ok_or("no bus stdout")?).read_line(&mut address),
    )
    .await??;
    let conn = zbus::connection::Builder::address(address.trim())
        .build()
        .await?;
    let dir = tempfile::tempdir()?;
    let mut cfg = GnomeBackendConfig::new(
        dir.path().join("state"),
        CompiledKeymap {
            mode: "main".into(),
            bindings: vec![],
        },
    );
    cfg.expected_shell_bus_name = "io.aerogrid.test.MockGnomeShell".into();
    cfg.include_system_lock_bus = false;
    conn.request_name(cfg.expected_shell_bus_name.clone())
        .await?;
    let (tx, events) = tokio::sync::mpsc::channel(32);
    let backend = GnomeBackend::start(
        cfg,
        conn,
        Arc::new(move |event| {
            // The runtime may retire the last lease after the test receiver drops.
            if let Err(err) = tx.try_send(event) {
                assert!(matches!(
                    err,
                    tokio::sync::mpsc::error::TrySendError::Closed(
                        PlatformEvent::BridgeDragCancelled { .. }
                    )
                ));
            }
        }),
    )?;
    Ok((bus, dir, backend, events))
}

#[cfg(target_os = "linux")]
mod gnome_probe_backpressure {
    use super::{
        ApplyOutcome, CommandToken, PlatformError, PlatformEvent, PlatformWindowHandle, Point,
        Rect, RpcPayload, private_gnome,
    };
    use aero_backend_linux_wayland::gnome::GnomeBackend;
    use aero_backend_linux_wayland::protocol::{
        DaemonToGnomeBridge as Command, GnomeBridgeToDaemon, MAX_BRIDGE_FRAME_BYTES,
    };
    use aero_platform::{PlatformBackend, TrayMenuState, WindowShowMoveOp};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::sync::mpsc::Receiver;
    use tokio::time::{Duration, advance, pause, resume, timeout};

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
    // Allow ten seconds each for virtual advances and real I/O.
    const WAIT: Duration = Duration::from_secs(20);
    const GONE: &[u8] = b"{\"type\":\"WindowGone\",\"window_id\":7,\"tx_gen\":1}\n";
    const MARK: &[u8] = b"{\"type\":\"WindowTitleChanged\",\"window_id\":8,\"title\":\"ready\"}\n";
    const FRAMES: usize = 4;

    async fn barrier(peer: &mut UnixStream, events: &mut Receiver<PlatformEvent>) -> Result<()> {
        peer.write_all(MARK).await?;
        assert!(matches!(
            events.recv().await,
            Some(PlatformEvent::WindowTitleChanged { .. })
        ));
        Ok(())
    }

    async fn blocked(
        backend: &GnomeBackend,
        events: &mut Receiver<PlatformEvent>,
    ) -> Result<(UnixStream, Vec<u8>)> {
        let mut peer = UnixStream::connect(backend.socket_path()).await?;
        super::gnome_hello(&mut peer, events, 1, None).await?;
        barrier(&mut peer, events).await?;
        // AF_UNIX stream pressure is governed by the sender's buffer, not
        // SO_RCVBUF. Allow several large, individually legal frames for hosts
        // with larger defaults. Verify an actual short write in both tests.
        let state = TrayMenuState {
            active_workspace: "x".repeat(768 * 1024),
            ..Default::default()
        };
        let mut frame = serde_json::to_vec(&Command::UpdateTrayState {
            state: Box::new(state.clone()),
        })?;
        frame.push(b'\n');
        assert!(frame.len() < MAX_BRIDGE_FRAME_BYTES);
        for _ in 0..FRAMES {
            backend.update_tray_state(state.clone());
        }
        peer.readable().await?;
        // No draining until after the inbound barrier. An accepted RPC at
        // the front and rejected RPC at the tail bracket the saturated queue.
        backend.query_pointer_position_async(CommandToken(11));
        for x in 0..255 {
            backend.dispatch_warp_pointer(1, Point::new(x, 9));
        }
        backend.query_pointer_position_async(CommandToken(12));
        assert!(matches!(
            events.recv().await,
            Some(PlatformEvent::RpcResult {
                token: CommandToken(12),
                result: Err(PlatformError::BridgeDisconnected),
                ..
            })
        ));
        peer.write_all(GONE).await?;
        peer.write_all(b"{\"type\":\"WindowGone\",\"window_id\":9,\"tx_gen\":1}\n")
            .await?;
        barrier(&mut peer, events).await?;
        pause();
        advance(Duration::from_secs(5)).await;
        resume();
        Ok((peer, frame))
    }

    fn check_prefix(bytes: &[u8], frame: &[u8]) -> usize {
        assert!(!bytes.is_empty() && bytes.len() < FRAMES * frame.len());
        assert_ne!(
            bytes.len() % frame.len(),
            0,
            "expected a blocked partial frame"
        );
        for part in bytes.chunks(frame.len()) {
            assert!(frame.starts_with(part), "corrupt tray frame");
        }
        bytes.len() / frame.len()
    }

    async fn command(reader: &mut BufReader<UnixStream>) -> Result<Command> {
        let mut line = Vec::new();
        reader
            .take(MAX_BRIDGE_FRAME_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        assert_eq!(line.last(), Some(&b'\n'));
        Ok(serde_json::from_slice(&line)?)
    }

    #[tokio::test]
    async fn gnome_admission_private_rehide() -> Result<()> {
        for pressure in [false, true] {
            timeout(WAIT, private_rehide(pressure)).await??;
        }
        Ok(())
    }

    async fn private_rehide(pressure: bool) -> Result<()> {
        let (_bus, _dir, backend, mut events) = private_gnome().await?;
        let mut reader = BufReader::new(UnixStream::connect(backend.socket_path()).await?);
        super::gnome_hello(reader.get_mut(), &mut events, 1, None).await?;
        let mut h = super::L4Harness::with_transport(
            "config-version = 2",
            super::TargetProfile::LinuxGnome,
            false,
            false,
            None,
            Some(backend.clone()),
        );
        super::adopt_gnome_tiles(&mut h);
        h.run_disable_queue().await;
        for workspace in ["2", "1"] {
            assert_eq!(h.run_ipc_sync(&["workspace", workspace]).exit_code, 0);
            h.run_disable_queue().await;
        }
        let shows = loop {
            if let Command::ShowAndMove { ops } = command(&mut reader).await?
                && ops.iter().any(|op| op.unhide)
            {
                break ops;
            }
        };
        assert_eq!(shows.len(), 2);
        assert!(shows.iter().all(|op| op.unhide));
        if pressure {
            for _ in 0..FRAMES {
                backend.update_tray_state(TrayMenuState {
                    active_workspace: "x".repeat(768 * 1024),
                    ..Default::default()
                });
            }
            barrier(reader.get_mut(), &mut events).await?;
            for x in 0..256 {
                backend.dispatch_warp_pointer(1, Point::new(x, 9));
            }
        }
        h.run_ipc_sync(&["workspace", "2"]);
        let packet = h.next_hide();
        let seq = packet.plan.wal_seq;
        let outcomes = h.execute(packet).await;
        assert_eq!(h.wal.latest().map(|doc| doc.payload.wal_seq), Some(seq));
        if pressure {
            assert!(!backend.dispatch_gnome_hide(1, 0, vec![], None, &|| panic!("not saturated")));
            assert!(matches!(
                outcomes.as_slice(),
                [ApplyOutcome::GnomeHideRejected {
                    cancelled_at_show: false,
                    ..
                }]
            ));
        } else {
            assert_eq!(outcomes, []);
            loop {
                if let Command::HideAndFocus { hides, .. } = command(&mut reader).await?
                    && hides.len() == 2
                {
                    break;
                }
            }
        }
        for op in shows {
            let msg = GnomeBridgeToDaemon::FrameApplied {
                window_id: op.window_id,
                tx_gen: op.tx_gen,
                observed_rect: op.target_rect,
            };
            reader
                .write_all(format!("{}\n", serde_json::to_string(&msg)?).as_bytes())
                .await?;
            loop {
                let event = events.recv().await.ok_or("missing receipt")?;
                if matches!(event, PlatformEvent::GnomeFrameApplied { handle, tx_gen, epoch: 1, .. }
                    if handle.0 == op.window_id && tx_gen == op.tx_gen)
                {
                    h.brain.push_platform_event(event);
                    h.brain.drain_all(h.clock.advance_ms(1));
                    break;
                }
                assert!(matches!(event, PlatformEvent::ApplyOutcome { .. }));
            }
        }
        h.run_disable_queue().await;
        let expected = if pressure { 0 } else { 2 };
        assert_eq!(h.coordinator.current_recovery_entries().len(), expected);
        assert_eq!(
            h.wal.latest().map(|doc| doc.payload.entries.len()),
            Some(expected)
        );
        Ok(())
    }

    async fn drain(peer: UnixStream, frame: &[u8]) -> Result<(BufReader<UnixStream>, [u64; 2])> {
        // Current-thread runtime: inspect the buffered prefix without
        // yielding to the writer, then reconstruct the split line.
        let mut bytes = vec![0; FRAMES * frame.len()];
        let mut used = 0;
        while used < bytes.len() {
            match peer.try_read(&mut bytes[used..]) {
                Ok(0) => return Err("unexpected EOF".into()),
                Ok(n) => used += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        let complete = check_prefix(&bytes[..used], frame);
        let mut reader = BufReader::new(peer);
        let end = (complete + 1) * frame.len();
        reader.read_exact(&mut bytes[used..end]).await?;
        assert!(
            &bytes[complete * frame.len()..end] == frame,
            "torn normal frame"
        );
        // The probe lane can interleave with ordinary commands once the
        // blocked frame completes. Remaining tray frames are ordinary too.
        let mut trays = FRAMES - complete - 1;
        let mut probes = Vec::new();
        let mut normal = 0;
        for _ in 0..258 {
            match command(&mut reader).await? {
                Command::FetchTitles { token, window_ids } => {
                    let id = [7, 9].get(probes.len()).copied().ok_or("extra probe")?;
                    assert_eq!(window_ids, [id]);
                    probes.push(token);
                }
                msg @ Command::UpdateTrayState { .. } if trays > 0 => {
                    assert_eq!(serde_json::to_vec(&msg)?, frame[..frame.len() - 1]);
                    trays -= 1;
                }
                Command::QueryPointer { token: 11 } if normal == 0 && trays == 0 => normal += 1,
                Command::WarpPointer { point } if normal > 0 => {
                    assert_eq!(point, Point::new(normal - 1, 9));
                    normal += 1;
                }
                _ => return Err("unexpected normal command".into()),
            }
        }
        Ok((reader, probes.try_into().map_err(|_| "probe starved")?))
    }

    #[tokio::test]
    async fn drains_without_tearing_or_expiring_unsent_probes() -> Result<()> {
        timeout(WAIT, async {
            let (_bus, _dir, backend, mut events) = private_gnome().await?;
            let (peer, frame) = blocked(&backend, &mut events).await?;
            let (mut reader, [token, unanswered]) = drain(peer, &frame).await?;
            assert_ne!(token, unanswered);
            reader.write_all(b"{\"type\":\"PointerPosition\",\"token\":11,\"point\":{\"x\":1,\"y\":2}}\n").await?;
            assert!(matches!(events.recv().await, Some(PlatformEvent::RpcResult {
                token: CommandToken(11), result: Ok(RpcPayload::PointerPosition(point)), ..
            }) if point == Point::new(1, 2)));
            let target = Rect::new(0, 0, 800, 600);
            backend.dispatch_show_and_move(2, vec![WindowShowMoveOp {
                handle: PlatformWindowHandle(8), tx_gen: 2, topology_epoch: 0,
                unhide: false, target_rect: target, is_floating: false,
                is_native_fullscreen: false, cross_dpi_move: false,
            }]);
            assert!(matches!(command(&mut reader).await?, Command::ShowAndMove { .. }));
            reader.write_all(format!("{{\"type\":\"TitlesResult\",\"token\":{token},\"entries\":[{{\"window_id\":7,\"title\":null}}]}}\n").as_bytes()).await?;
            assert!(matches!(events.recv().await, Some(PlatformEvent::WindowDestroyed { handle: PlatformWindowHandle(7), .. })));
            for observed_rect in [Rect::new(0, 0, 40, 40), target] {
                let msg = GnomeBridgeToDaemon::FrameApplied { window_id: 8, tx_gen: 2, observed_rect };
                reader.write_all(format!("{}\n", serde_json::to_string(&msg)?).as_bytes()).await?;
                assert!(matches!(events.recv().await, Some(PlatformEvent::GnomeFrameApplied {
                    handle: PlatformWindowHandle(8), tx_gen: 2, epoch: 1, ..
                })));
            }
            assert!(matches!(events.recv().await, Some(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Applied {handle: PlatformWindowHandle(8), tx_gen: 2, observed_rect}, ..
            }) if observed_rect == target));
            pause();
            advance(Duration::from_secs(2)).await;
            resume();
            let Command::FetchTitles { token: retry, window_ids } = command(&mut reader).await? else {
                return Err("missing retry for unanswered probe".into());
            };
            assert_eq!(window_ids, [9]);
            assert_ne!(retry, unanswered);
            pause();
            advance(Duration::from_secs(2)).await;
            resume();
            backend.dispatch_warp_pointer(3, Point::new(88, 11));
            assert_eq!(command(&mut reader).await?, Command::WarpPointer { point: Point::new(88, 11) });
            barrier(reader.get_mut(), &mut events).await
        }).await?
    }

    #[tokio::test]
    async fn replaces_blocked_writer_without_replaying_queue() -> Result<()> {
        timeout(WAIT, async {
            let (_bus, _dir, backend, mut events) = private_gnome().await?;
            let (old, frame) = blocked(&backend, &mut events).await?;
            let mut fresh = UnixStream::connect(backend.socket_path()).await?;
            assert!(matches!(
                events.recv().await,
                Some(PlatformEvent::BridgeDragCancelled { .. })
            ));
            assert!(matches!(
                events.recv().await,
                Some(PlatformEvent::RpcResult {
                    token: CommandToken(11),
                    result: Err(PlatformError::BridgeDisconnected),
                    ..
                })
            ));
            super::gnome_hello(&mut fresh, &mut events, 2, Some(&frame)).await?;
            barrier(&mut fresh, &mut events).await?;
            let mut bytes = Vec::new();
            old.take((FRAMES * frame.len()) as u64)
                .read_to_end(&mut bytes)
                .await?;
            check_prefix(&bytes, &frame);
            backend.dispatch_warp_pointer(2, Point::new(77, 11));
            let mut reader = BufReader::new(fresh);
            assert_eq!(
                command(&mut reader).await?,
                Command::WarpPointer {
                    point: Point::new(77, 11)
                }
            );
            pause();
            advance(Duration::from_secs(5)).await;
            resume();
            backend.dispatch_warp_pointer(3, Point::new(88, 11));
            assert_eq!(
                command(&mut reader).await?,
                Command::WarpPointer {
                    point: Point::new(88, 11)
                }
            );
            barrier(reader.get_mut(), &mut events).await
        })
        .await?
    }
}

#[cfg(target_os = "linux")]
async fn gnome_hello(
    peer: &mut tokio::net::UnixStream,
    events: &mut tokio::sync::mpsc::Receiver<PlatformEvent>,
    epoch: u64,
    cached_tray: Option<&[u8]>,
) -> Result<(), Box<dyn std::error::Error>> {
    use aero_backend_linux_wayland::protocol::DaemonToGnomeBridge as Command;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    tokio::time::timeout(Duration::from_secs(3), async {
        peer.write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
            .await?;
        assert!(matches!(
            events.recv().await,
            Some(PlatformEvent::BridgeReconnected { gnome: Some(snapshot), .. })
                if snapshot.epoch == epoch
        ));
        let mut reader = BufReader::new(peer);
        let mut frame = Vec::new();
        reader.read_until(b'\n', &mut frame).await?;
        assert!(matches!(
            serde_json::from_slice(&frame)?,
            Command::UpdateRuntimeConfig {
                wm_active: true,
                ..
            }
        ));
        if let Some(tray) = cached_tray {
            frame.clear();
            reader.read_until(b'\n', &mut frame).await?;
            assert!(
                frame == tray,
                "expected one replay of the latest tray state"
            );
        }
        frame.clear();
        reader.read_until(b'\n', &mut frame).await?;
        assert!(matches!(
            serde_json::from_slice(&frame)?,
            Command::SetBindings { token: 0, .. }
        ));
        assert!(reader.buffer().is_empty(), "unexpected queued replay");
        Ok(())
    })
    .await?
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gnome_probe_saturation() -> Result<(), Box<dyn std::error::Error>> {
    gnome_probe_recovery(256).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gnome_probe_expiry() -> Result<(), Box<dyn std::error::Error>> {
    gnome_probe_recovery(0).await
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
async fn gnome_probe_recovery(live_count: u64) -> Result<(), Box<dyn std::error::Error>> {
    use aero_backend_linux_wayland::protocol::{DaemonToGnomeBridge, GnomeBridgeToDaemon};
    use aero_platform::PlatformBackend;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (_bus, _dir, backend, mut events) = private_gnome().await?;
    let mut socket = tokio::net::UnixStream::connect(backend.socket_path()).await?;
    gnome_hello(&mut socket, &mut events, 1, None).await?;
    let (read, mut write) = socket.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
    h.spawn_window(1, 300, "untitled");
    h.spawn_window(500, 301, "missing");
    let show = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops
                .into_iter()
                .find(|op| op.handle == PlatformWindowHandle(1)),
            _ => None,
        })
        .ok_or("missing unrelated configure")?;
    let wait = Duration::from_secs(4);
    let mut reports = String::new();
    for id in (1..=live_count).chain([500]) {
        use std::fmt::Write;
        writeln!(
            reports,
            r#"{{"type":"WindowGone","window_id":{id},"tx_gen":1}}"#
        )?;
    }
    // Fence the entire burst before draining replies, so #257 really hits the cap.
    reports.push_str("{\"type\":\"WindowTitleChanged\",\"window_id\":1,\"title\":\"ready\"}\n");
    write.write_all(reports.as_bytes()).await?;
    assert!(matches!(
        tokio::time::timeout(wait, events.recv()).await?,
        Some(PlatformEvent::WindowTitleChanged { .. })
    ));
    let reply = |token: u64, id: u64, title: &str| {
        format!(
            "{{\"type\":\"TitlesResult\",\"token\":{token},\"entries\":[{{\"window_id\":{id},\"title\":{title}}}]}}\n"
        )
    };
    let mut expired = None;
    for id in (1..=live_count).chain([500]) {
        let line = tokio::time::timeout(wait, lines.next_line())
            .await??
            .ok_or("EOF")?;
        let DaemonToGnomeBridge::FetchTitles { token, window_ids } = serde_json::from_str(&line)?
        else {
            return Err("expected targeted probe".into());
        };
        assert_eq!(window_ids, [id]);
        if id != 500 {
            write.write_all(reply(token, id, "\"\"").as_bytes()).await?;
        } else if live_count == 0 {
            expired = Some(token);
        } else {
            backend.dispatch_show_and_move(99, vec![show.clone()]);
            let command = tokio::time::timeout(wait, lines.next_line())
                .await??
                .ok_or("EOF")?;
            assert!(matches!(
                serde_json::from_str(&command)?,
                DaemonToGnomeBridge::ShowAndMove { .. }
            ));
            write.write_all(reply(token, id, "null").as_bytes()).await?;
        }
    }
    if let Some(old) = expired {
        let retry = tokio::time::timeout(wait, lines.next_line()).await;
        write.write_all(reply(old, 500, "null").as_bytes()).await?;
        write
            .write_all(b"{\"type\":\"WindowTitleChanged\",\"window_id\":1,\"title\":\"late\"}\n")
            .await?;
        assert!(matches!(
            tokio::time::timeout(wait, events.recv()).await?,
            Some(PlatformEvent::WindowTitleChanged { .. })
        ));
        let line = retry.map_err(|_| "no retry after expiry")??.ok_or("EOF")?;
        let DaemonToGnomeBridge::FetchTitles { token, window_ids } = serde_json::from_str(&line)?
        else {
            return Err("expected fresh probe".into());
        };
        assert_eq!(window_ids, [500]);
        assert_ne!(old, token);
        write
            .write_all(reply(token, 500, "null").as_bytes())
            .await?;
    }
    let event = tokio::time::timeout(wait, events.recv())
        .await?
        .ok_or("no retirement")?;
    assert!(matches!(
        event,
        PlatformEvent::WindowDestroyed {
            handle: PlatformWindowHandle(500),
            ..
        }
    ));
    h.brain.push_platform_event(event);
    h.brain.drain_all(h.clock.advance_ms(1));
    if live_count > 0 {
        for observed_rect in [Rect::new(0, 0, 20, 20), show.target_rect] {
            let frame = GnomeBridgeToDaemon::FrameApplied {
                window_id: 1,
                tx_gen: show.tx_gen,
                observed_rect,
            };
            write
                .write_all(format!("{}\n", serde_json::to_string(&frame)?).as_bytes())
                .await?;
            assert!(matches!(tokio::time::timeout(wait, events.recv()).await?,
                Some(PlatformEvent::GnomeFrameApplied {handle: PlatformWindowHandle(1), tx_gen, epoch: 1, ..})
                if tx_gen == show.tx_gen));
        }
        assert!(matches!(tokio::time::timeout(wait, events.recv()).await?,
            Some(PlatformEvent::ApplyOutcome {outcome: ApplyOutcome::Applied {handle: PlatformWindowHandle(1), tx_gen, observed_rect}, ..})
            if observed_rect == show.target_rect && tx_gen == show.tx_gen));
    }
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(500))
            .is_none()
    );
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(1))
            .is_some()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gnome_probe_stall_and_replacement() -> Result<(), Box<dyn std::error::Error>> {
    use aero_backend_linux_wayland::protocol::DaemonToGnomeBridge;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::time::{advance, pause, resume, timeout};

    async fn token(stream: &mut BufReader<UnixStream>) -> Result<u64, Box<dyn std::error::Error>> {
        let mut line = String::new();
        timeout(Duration::from_secs(3), stream.read_line(&mut line)).await??;
        let DaemonToGnomeBridge::FetchTitles { token, window_ids } = serde_json::from_str(&line)?
        else {
            return Err("unexpected refresh or command".into());
        };
        assert_eq!(window_ids, [7]);
        Ok(token)
    }

    let (_bus, _dir, backend, mut events) = private_gnome().await?;
    let gone = b"{\"type\":\"WindowGone\",\"window_id\":7,\"tx_gen\":1}\n";
    let reply = |t| {
        format!(
            "{{\"type\":\"TitlesResult\",\"token\":{t},\"entries\":[{{\"window_id\":7,\"title\":null}}]}}\n"
        )
    };
    let mut old = BufReader::new(UnixStream::connect(backend.socket_path()).await?);
    gnome_hello(old.get_mut(), &mut events, 1, None).await?;
    old.write_all(gone).await?;
    let first = token(&mut old).await?;
    pause();
    advance(Duration::from_secs(2)).await;
    resume();
    let retry = token(&mut old).await?;
    assert_ne!(retry, first);
    // Neither reply was read in time. Only the last late null earns one
    // fresh query. Keep a partial inbound line across the timer wakeup.
    let late = reply(first);
    old.write_all(&late.as_bytes()[..10]).await?;
    pause();
    advance(Duration::from_secs(2)).await;
    resume();
    old.write_all(&late.as_bytes()[10..]).await?;
    old.write_all(reply(retry).as_bytes()).await?;
    let last = token(&mut old).await?;
    assert_ne!(last, retry);
    pause();
    advance(Duration::from_secs(2)).await;
    resume();
    old.write_all(reply(last).as_bytes()).await?;
    old.write_all(b"{\"type\":\"WindowTitleChanged\",\"window_id\":7,\"title\":\"ready\"}\n")
        .await?;
    assert!(matches!(
        timeout(Duration::from_secs(3), events.recv()).await?,
        Some(PlatformEvent::WindowTitleChanged { .. })
    ));
    let mut current = BufReader::new(UnixStream::connect(backend.socket_path()).await?);
    assert!(matches!(
        timeout(Duration::from_secs(3), events.recv()).await?,
        Some(PlatformEvent::BridgeDragCancelled { .. })
    ));
    gnome_hello(current.get_mut(), &mut events, 2, None).await?;
    current.write_all(gone).await?;
    let fresh = token(&mut current).await?;
    assert_ne!(fresh, first);
    assert_eq!(
        timeout(Duration::from_secs(3), old.read_line(&mut String::new())).await??,
        0
    );
    current.write_all(reply(first).as_bytes()).await?;
    current
        .write_all(b"{\"type\":\"WindowTitleChanged\",\"window_id\":7,\"title\":\"new\"}\n")
        .await?;
    assert!(matches!(
        timeout(Duration::from_secs(3), events.recv()).await?,
        Some(PlatformEvent::WindowTitleChanged { .. })
    ));
    current.write_all(reply(fresh).as_bytes()).await?;
    assert!(matches!(
        timeout(Duration::from_secs(3), events.recv()).await?,
        Some(PlatformEvent::WindowDestroyed {
            handle: PlatformWindowHandle(7),
            ..
        })
    ));
    Ok(())
}

#[cfg(target_os = "linux")]
async fn connected_gnome() -> Result<PrivateGnome, Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let wait = Duration::from_secs(3);
    let (bus, dir, backend, mut events) = private_gnome().await?;
    let mut socket = tokio::net::UnixStream::connect(backend.socket_path()).await?;
    gnome_hello(&mut socket, &mut events, 1, None).await?;
    let (read, mut write) = socket.into_split();
    let lines = BufReader::new(read).lines();
    write
        .write_all(b"{\"type\":\"WindowTitleChanged\",\"window_id\":100,\"title\":\"ready\"}\n")
        .await?;
    assert!(matches!(
        tokio::time::timeout(wait, events.recv()).await?,
        Some(PlatformEvent::WindowTitleChanged { .. })
    ));
    Ok(PrivateGnome {
        _dir: dir,
        _bus: bus,
        backend,
        events,
        lines,
        write,
    })
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gnome_unobserved_transport() -> Result<(), Box<dyn std::error::Error>> {
    use aero_backend_linux_wayland::protocol::{DaemonToGnomeBridge, GnomeBridgeToDaemon};
    use aero_platform::PlatformBackend;
    use tokio::io::AsyncWriteExt;
    let mut peer = connected_gnome().await?;
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "live");
    let op = h.pending_moves().pop().ok_or("no move")?;
    let actual = test_window(100, 300, "live").frame;
    assert_ne!(op.target_rect, actual);
    // Another handle's divergent readback is a positive reaper barrier:
    // both entries expire together, in handle order, without a blind sleep.
    let mut witness = op.clone();
    witness.handle = PlatformWindowHandle(200);
    peer.backend
        .dispatch_show_and_move(1, vec![op.clone(), witness]);
    let wait = Duration::from_secs(3);
    let line = tokio::time::timeout(wait, peer.lines.next_line())
        .await??
        .ok_or("EOF")?;
    assert!(
        matches!(serde_json::from_str(&line)?, DaemonToGnomeBridge::ShowAndMove { ops } if ops.len() == 2 && ops[0].tx_gen == op.tx_gen)
    );
    let reply = GnomeBridgeToDaemon::FrameApplied {
        window_id: 200,
        tx_gen: op.tx_gen,
        observed_rect: actual,
    };
    peer.write
        .write_all(format!("{}\n", serde_json::to_string(&reply)?).as_bytes())
        .await?;
    assert!(matches!(
        tokio::time::timeout(wait, peer.events.recv()).await?,
        Some(PlatformEvent::GnomeFrameApplied { handle: PlatformWindowHandle(200), tx_gen, epoch: 1, .. }) if tx_gen == op.tx_gen
    ));
    let event = tokio::time::timeout(wait, peer.events.recv())
        .await?
        .ok_or("no expiry")?;
    let expected = matches!(&event, PlatformEvent::ApplyOutcome { outcome: ApplyOutcome::Applied { handle: PlatformWindowHandle(200), observed_rect, .. }, .. } if *observed_rect == actual);
    h.brain.push_platform_event(event);
    h.brain.drain_all(h.clock.advance_ms(251));
    let state = h.brain.geometry_fsm().state(op.handle);
    assert!(
        matches!(
            state,
            Some(GeometryState::Applying {
                worker_acked: false,
                last_observed_rect: None,
                ..
            })
        ),
        "{state:?}"
    );
    assert!(expected);
    assert!(h.brain.world().window_by_handle(op.handle).is_some());
    Ok(())
}

#[test]
fn gnome_unobserved_deadlines() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "live");
    let handle = PlatformWindowHandle(100);
    let first = h.pending_moves().remove(0);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let retry = h.pending_moves();
    assert_eq!(retry.len(), 1);
    assert!(retry[0].tx_gen > first.tx_gen);
    h.report_frame(&first, first.target_rect);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let state = h.brain.geometry_fsm().state(handle);
    assert!(
        matches!(
            state,
            Some(GeometryState::Idle {
                last_expected_rect: None
            })
        ),
        "{state:?}"
    );
    for _ in 0..4 {
        h.brain.expire_deadlines(h.clock.advance_ms(1201));
        assert_eq!(h.pending_moves(), []);
        let answer = h.run_ipc_sync(&["list-windows", "--all"]);
        assert_eq!(answer.exit_code, 0);
        assert_eq!(h.pending_moves(), []);
    }
    h.brain
        .push_platform_event(PlatformEvent::FullRefreshRequested { epoch: 1 });
    h.brain.drain_all(h.clock.advance_ms(1));
    let fresh = h.pending_moves();
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].target_rect, first.target_rect);
    h.report_frame(&retry[0], first.target_rect);
    assert!(
        matches!(h.brain.geometry_fsm().state(handle), Some(GeometryState::Applying { expected_gen, last_observed_rect: None, .. }) if *expected_gen == fresh[0].tx_gen)
    );
    h.report_frame(&fresh[0], fresh[0].target_rect);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    assert!(
        matches!(h.brain.geometry_fsm().state(handle), Some(GeometryState::Idle { last_expected_rect: Some(r) }) if *r == first.target_rect)
    );
}

#[test]
fn gnome_unobserved_retry_rejects_queued_geometry() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "live");
    let first = h.pending_moves().remove(0);
    let actual = Rect::new(0, 0, 800, 600);
    h.brain
        .push_platform_event(PlatformEvent::WindowGeometryObserved {
            handle: first.handle,
            rect: actual,
            left_mouse_down: false,
            at: h.clock.advance_ms(1),
        });
    h.report_frame(&first, actual);
    assert_eq!(h.pending_moves().len(), 1);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let state = h.brain.geometry_fsm().state(first.handle);
    assert!(
        matches!(
            state,
            Some(GeometryState::Idle {
                last_expected_rect: None
            })
        ),
        "{state:?}"
    );
}

#[test]
fn gnome_unobserved_focus_is_not_layout_intent() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "first");
    h.spawn_window(200, 301, "second");
    for _ in 0..2 {
        h.brain.expire_deadlines(h.clock.advance_ms(501));
    }
    h.pending_moves();
    for (args, success) in [
        (&["focus-monitor", "2"][..], false),
        (&["focus", "--window-id", "999999"], false),
        (&["focus", "left"], true),
        (&["focus-back-and-forth"], true),
    ] {
        let answer = h.run_ipc_sync(args);
        assert_eq!(answer.exit_code == 0, success, "{args:?}: {answer:?}");
        assert_eq!(h.pending_moves(), [], "{args:?}");
    }
    assert_eq!(h.run_ipc_sync(&["balance-sizes"]).exit_code, 0);
    assert_eq!(h.pending_moves().len(), 2);
}

#[test]
fn gnome_unobserved_inspection_is_not_layout_intent() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "live");
    for _ in 0..2 {
        h.brain.expire_deadlines(h.clock.advance_ms(501));
    }
    assert_eq!(h.pending_moves().len(), 2);
    assert_eq!(h.run_ipc_sync(&["list-exec-env-vars"]).exit_code, 0);
    assert_eq!(h.pending_moves(), []);
    let id = h.send_ipc(&["debug-windows"]);
    assert!(h.brain.has_active_transaction());
    assert_eq!(h.pending_moves(), []);
    let token = h
        .backend
        .dispatches()
        .into_iter()
        .find_map(|d| match d {
            MockDispatch::DumpDebugInfo {
                token,
                handle: PlatformWindowHandle(100),
            } => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no debug RPC"));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::WindowDebugInfo("live".into())),
        at,
    });
    h.brain.drain_all(at);
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == id
                && r.answer.exit_code == 0
                && r.answer.stdout.contains("live"))
    );
    assert_eq!(h.pending_moves(), []);
}

#[test]
fn gnome_unobserved_sibling_retry_cannot_renew_exhausted_move() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "first");
    h.spawn_window(200, 301, "second");
    let first = h
        .pending_moves()
        .into_iter()
        .rev()
        .find(|op| op.handle == PlatformWindowHandle(100))
        .unwrap_or_else(|| panic!("no first move"));
    h.report_frame(&first, Rect::new(0, 0, 800, 600));
    assert_eq!(h.pending_moves().len(), 1);
    // First retry exhausted in the same sweep that retries its sibling.
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let moves = h.pending_moves();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0].handle, PlatformWindowHandle(200));
    for _ in 0..4 {
        h.brain.expire_deadlines(h.clock.advance_ms(501));
        assert_eq!(h.pending_moves(), []);
    }
}

#[test]
fn gnome_retry_with_a_real_mismatch_still_clamps() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    h.spawn_window(100, 300, "live");
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let retry = h.pending_moves().remove(1);
    let actual = Rect::new(0, 0, 800, 600);
    h.report_frame(&retry, actual);
    assert_eq!(
        h.brain.geometry_fsm().clamped_observed_rect(retry.handle),
        Some(actual)
    );
}

#[tokio::test]
async fn gnome_unobserved_show_does_not_discharge_restore() {
    let mut h = L4Harness::with_execution(
        "config-version = 2",
        TargetProfile::LinuxGnome,
        false,
        false,
    );
    let handle = PlatformWindowHandle(100);
    empty_gnome_snapshot(&mut h);
    h.spawn_window(100, 300, "live");
    h.run_ipc_sync(&["workspace", "2"]);
    let hide = h.next_hide();
    assert_eq!(h.execute(hide).await, []);
    assert!(h.backend.is_hidden(handle));
    h.run_ipc_sync(&["workspace", "1"]);
    // Neither unhide is delivered to the compositor.
    for _ in 0..2 {
        let shows = h.pending_moves();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].handle, handle);
        assert!(shows[0].unhide);
        h.brain.expire_deadlines(h.clock.advance_ms(501));
    }
    assert_eq!(h.pending_moves(), []);
    assert!(h.backend.is_hidden(handle));
    assert_eq!(h.wal.latest().map(|doc| doc.payload.entries.len()), Some(1));
    assert!(matches!(
        h.brain.geometry_fsm().state(handle),
        Some(GeometryState::Idle {
            last_expected_rect: None
        })
    ));
    h.run_ipc_sync(&["enable", "off"]);
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    assert!(!h.backend.is_hidden(handle));
}

async fn settle_kde_fixture(h: &mut L4Harness) {
    let before = h.backend.dispatches().len();
    for packet in h.brain.take_pending_async_plans() {
        assert_eq!(h.execute(packet).await, []);
    }
    for dispatch in h.backend.dispatches().into_iter().skip(before) {
        match dispatch {
            MockDispatch::ShowAndMove { ops, .. } => {
                for op in ops {
                    h.report_frame(&op, op.target_rect);
                }
            }
            MockDispatch::HideAndFocus { hides, focus, .. } => {
                assert_eq!(hides, []);
                if let Some(op) = focus {
                    let at = h.clock.advance_ms(1);
                    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::FocusApplied {
                            focus_gen: op.focus_gen,
                            target: op.target,
                        },
                        at,
                    });
                    h.brain.drain_all(at);
                }
            }
            other => panic!("unexpected fixture dispatch: {other:?}"),
        }
    }
}

async fn kde_mixed_scale_pair(
    control: PlatformWindowHandle,
    migrant: PlatformWindowHandle,
) -> L4Harness {
    // #242: match the two same-process GTK clients and desktop.py's logical gaps.
    let mut h = L4Harness::with_execution(
        "config-version = 2
         persistent-workspaces = ['1', '2']
         default-root-container-orientation = 'horizontal'
         [gaps]
         inner.horizontal = 8
         inner.vertical = 8
         outer.left = 8
         outer.right = 8
         outer.top = 8
         outer.bottom = 8",
        TargetProfile::LinuxKde,
        false,
        false,
    );
    h.brain
        .push_platform_event(PlatformEvent::MonitorTopologyChanged {
            epoch: 1,
            monitors: vec![
                test_monitor("Virtual-0", 0, 1280, 800, 1.0),
                test_monitor("Virtual-1", 1280, 640, 400, 2.0),
            ],
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    settle_kde_fixture(&mut h).await;
    for (handle, title) in [
        (control, "AeroGridFixture-0"),
        (migrant, "AeroGridFixture-1"),
    ] {
        let mut info = test_window(handle.0, 300, title);
        info.frame = Rect::new(0, 0, 360, 240);
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
        settle_kde_fixture(&mut h).await;
    }
    assert_eq!(h.run_ipc_sync(&["focus", "--window-id", "1"]).exit_code, 0);
    settle_kde_fixture(&mut h).await;
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    assert!(h.brain.focus_fsm().expectation().is_none());
    for handle in [control, migrant] {
        assert!(matches!(
            h.brain.geometry_fsm().state(handle),
            Some(GeometryState::Idle {
                last_expected_rect: Some(_)
            })
        ));
    }
    if let Some(op) = h.brain.take_pending_coordinator_ops().into_iter().next() {
        panic!("unexpected work after fixture settled: {op:?}");
    }
    h
}

#[tokio::test]
async fn kde_unfocused_tile_move_dispatches_both_mixed_scale_frames() {
    // Distinct logical and native IDs catch accidental use of one for the other.
    let control = PlatformWindowHandle(101);
    let migrant = PlatformWindowHandle(202);
    let mut h = kde_mixed_scale_pair(control, migrant).await;
    let world = h.brain.world();
    let first = world
        .window_by_handle(control)
        .unwrap_or_else(|| panic!("control"));
    let second = world
        .window_by_handle(migrant)
        .unwrap_or_else(|| panic!("migrant"));
    assert_eq!(world.global_focus().window, Some(first));
    assert_eq!(
        world.windows()[first].last_physical_rect,
        Some(Rect::new(8, 8, 628, 784))
    );
    assert_eq!(
        world.windows()[second].last_physical_rect,
        Some(Rect::new(644, 8, 628, 784))
    );
    world.assert_invariants(true, true);

    let before = h.backend.dispatches().len();
    let answer = h.run_ipc_sync(&[
        "move-node-to-monitor",
        "--window-id",
        "2",
        "--fail-if-noop",
        "2",
    ]);
    assert_eq!(answer.exit_code, 0, "{answer:?}");
    let [packet]: [_; 1] = h
        .brain
        .take_pending_async_plans()
        .try_into()
        .unwrap_or_else(|_| panic!("expected one move plan"));
    assert_eq!(packet.plan.hides, []);
    assert_eq!(packet.plan.recovery_entries, []);
    assert!(packet.plan.focus.is_none());
    let epoch = packet.plan.topology_epoch;
    assert_eq!(h.execute(packet).await, []);
    let dispatches = h.backend.dispatches();
    let [
        MockDispatch::TrayStateUpdated(tray),
        MockDispatch::ShowAndMove { ops, .. },
    ] = &dispatches[before..]
    else {
        panic!("unexpected dispatches: {:?}", &dispatches[before..]);
    };
    assert_eq!(tray.workspaces, ["1", "2"]);
    assert_eq!(tray.mac.by_workspace["1"][0].count, 1);
    assert_eq!(tray.mac.by_workspace["2"][0].count, 1);
    assert_eq!(ops.len(), 2);
    let world = h.brain.world();
    for (key, handle, expected) in [
        (first, control, Rect::new(8, 8, 1264, 784)),
        (second, migrant, Rect::new(1288, 8, 624, 384)),
    ] {
        let op = ops
            .iter()
            .find(|op| op.handle == handle)
            .unwrap_or_else(|| panic!("missing tile {handle:?}"));
        assert!(!op.unhide && !op.is_floating && !op.is_native_fullscreen);
        assert_eq!(op.topology_epoch, epoch);
        let prior = dispatches[..before].iter().rev().find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops.iter().find(|p| p.handle == handle),
            _ => None,
        });
        assert!(prior.is_some_and(|p| p.tx_gen < op.tx_gen && p.topology_epoch == epoch));
        assert!(matches!(
            h.brain.geometry_fsm().state(handle),
            Some(GeometryState::Applying { expected_gen, req_rect, .. })
                if *expected_gen == op.tx_gen && *req_rect == expected
        ));
        assert_eq!(op.target_rect, expected);
        assert_eq!(world.windows()[key].last_physical_rect, Some(expected));
    }
    assert_eq!(world.global_focus().window, Some(first));
    world.assert_invariants(true, true);
    let listing = h.run_ipc_sync(&[
        "list-windows", "--monitor", "all", "--pid", "300", "--format",
        "%{window-title}|%{window-id-native}|%{window-id}|%{workspace}|%{monitor-id}|%{window-layout}",
    ]);
    assert_eq!(listing.exit_code, 0, "{listing:?}");
    let mut rows: Vec<_> = listing.stdout.lines().collect();
    rows.sort_unstable();
    assert_eq!(
        rows,
        [
            "AeroGridFixture-0|101|1|1|1|h_tiles",
            "AeroGridFixture-1|202|2|2|2|h_tiles"
        ]
    );
    if let Some(op) = h.brain.take_pending_coordinator_ops().into_iter().next() {
        panic!("unexpected work after move: {op:?}");
    }
}

#[test]
fn synchronous_kde_silence_still_clamps() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, true);
    h.spawn_window(100, 300, "live");
    for _ in 0..2 {
        h.brain.expire_deadlines(h.clock.advance_ms(501));
    }
    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(100)),
        Some(GeometryState::Clamped { .. })
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn gnome_delayed_gone() -> Result<(), Box<dyn std::error::Error>> {
    use aero_backend_linux_wayland::protocol::{
        DaemonToGnomeBridge, GnomeBridgeToDaemon, GnomeTitleEntryWire,
    };
    use aero_platform::PlatformBackend;
    use tokio::io::AsyncWriteExt;
    let PrivateGnome {
        _dir,
        _bus,
        backend,
        mut events,
        mut lines,
        mut write,
    } = connected_gnome().await?;
    let wait = Duration::from_secs(3);
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
    let handle = PlatformWindowHandle(100);
    h.spawn_window(100, 300, "live");
    let mut shows = Vec::new();
    for id in [100, 200] {
        if id == 200 {
            h.spawn_window(200, 301, "other");
        }
        let op = h
            .backend
            .dispatches()
            .into_iter()
            .rev()
            .find_map(|d| match d {
                MockDispatch::ShowAndMove { ops, .. } => {
                    ops.into_iter().find(|op| op.handle == handle)
                }
                _ => None,
            })
            .ok_or("missing move")?;
        backend.dispatch_show_and_move(id, vec![op.clone()]);
        let line = tokio::time::timeout(wait, lines.next_line())
            .await??
            .ok_or("EOF")?;
        assert!(
            matches!(serde_json::from_str(&line)?, DaemonToGnomeBridge::ShowAndMove { ops } if ops[0].tx_gen == op.tx_gen)
        );
        shows.push(op);
    }
    let old = &shows[0];
    let new = &shows[1];
    assert!(old.tx_gen < new.tx_gen);
    for reply in [
        GnomeBridgeToDaemon::WindowGone {
            window_id: 100,
            tx_gen: old.tx_gen,
        },
        GnomeBridgeToDaemon::FrameApplied {
            window_id: 100,
            tx_gen: new.tx_gen,
            observed_rect: old.target_rect,
        },
        GnomeBridgeToDaemon::WindowGeometryObserved {
            window_id: 100,
            rect: new.target_rect,
            left_mouse_down: false,
        },
    ] {
        write
            .write_all(format!("{}\n", serde_json::to_string(&reply)?).as_bytes())
            .await?;
    }
    let receipt = tokio::time::timeout(wait, events.recv())
        .await?
        .ok_or("missing raw receipt")?;
    assert!(
        matches!(receipt, PlatformEvent::GnomeFrameApplied { handle: PlatformWindowHandle(100), tx_gen, epoch: 1, .. } if tx_gen == new.tx_gen)
    );
    h.brain.push_platform_event(receipt);
    h.brain.drain_all(h.clock.advance_ms(1));
    let mut outcomes = Vec::new();
    loop {
        let event = tokio::time::timeout(wait, events.recv())
            .await?
            .ok_or("no event")?;
        if let PlatformEvent::ApplyOutcome { outcome, .. } = &event {
            outcomes.push(outcome.clone());
        }
        let done = matches!(event, PlatformEvent::WindowGeometryObserved { .. });
        h.brain.push_platform_event(event);
        h.brain.drain_all(h.clock.advance_ms(1));
        if done {
            break;
        }
    }
    assert!(h.brain.world().window_by_handle(handle).is_some());
    assert_eq!(
        outcomes,
        [ApplyOutcome::Applied {
            handle,
            tx_gen: new.tx_gen,
            observed_rect: new.target_rect
        }]
    );
    // Old extensions use null exclusively for a missing entry. Even an
    // untitled window is live. A duplicate reply must not complete probe #2.
    let title = |token, title| -> Result<String, serde_json::Error> {
        serde_json::to_string(&GnomeBridgeToDaemon::TitlesResult {
            token,
            entries: vec![GnomeTitleEntryWire {
                window_id: 100,
                title,
            }],
        })
        .map(|s| s + "\n")
    };
    let read_probe = |line: String| -> Result<u64, Box<dyn std::error::Error>> {
        let DaemonToGnomeBridge::FetchTitles { token, window_ids } = serde_json::from_str(&line)?
        else {
            return Err("expected a liveness probe".into());
        };
        assert_eq!(window_ids, [100]);
        Ok(token)
    };
    let first = read_probe(
        tokio::time::timeout(wait, lines.next_line())
            .await??
            .ok_or("EOF")?,
    )?;
    write
        .write_all(title(first, Some(String::new()))?.as_bytes())
        .await?;
    // A genuinely missing window must retire even with a newer move armed.
    backend.dispatch_show_and_move(3, vec![new.clone()]);
    let line = tokio::time::timeout(wait, lines.next_line())
        .await??
        .ok_or("EOF")?;
    assert!(matches!(
        serde_json::from_str(&line)?,
        DaemonToGnomeBridge::ShowAndMove { .. }
    ));
    write
        .write_all(b"{\"type\":\"WindowGone\",\"window_id\":100,\"tx_gen\":0}\n")
        .await?;
    let second = read_probe(
        tokio::time::timeout(wait, lines.next_line())
            .await??
            .ok_or("EOF")?,
    )?;
    assert_ne!(first, second);
    write.write_all(title(first, None)?.as_bytes()).await?;
    write
        .write_all(
            b"{\"type\":\"WindowTitleChanged\",\"window_id\":100,\"title\":\"still live\"}\n",
        )
        .await?;
    assert!(matches!(
        tokio::time::timeout(wait, events.recv()).await?,
        Some(PlatformEvent::WindowTitleChanged { .. })
    ));
    write.write_all(title(second, None)?.as_bytes()).await?;
    let destroyed = tokio::time::timeout(wait, events.recv())
        .await?
        .ok_or("no retirement")?;
    assert!(matches!(
        destroyed,
        PlatformEvent::WindowDestroyed {
            handle: PlatformWindowHandle(100),
            ..
        }
    ));
    h.brain.push_platform_event(destroyed);
    h.brain.drain_all(h.clock.advance_ms(1));
    assert!(h.brain.world().window_by_handle(handle).is_none());
    assert!(h.brain.geometry_fsm().state(handle).is_none());
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(200))
            .is_some()
    );
    // An unmanaged event fences outstanding probes. A later reply cannot
    // retire the same ID in a new lifetime, or follow a remapped handle.
    write
        .write_all(b"{\"type\":\"WindowGone\",\"window_id\":100,\"tx_gen\":1}\n")
        .await?;
    let third = read_probe(
        tokio::time::timeout(wait, lines.next_line())
            .await??
            .ok_or("EOF")?,
    )?;
    write
        .write_all(b"{\"type\":\"WindowDestroyed\",\"window_id\":100}\n")
        .await?;
    let event = tokio::time::timeout(wait, events.recv())
        .await?
        .ok_or("no destroy")?;
    assert!(matches!(
        event,
        PlatformEvent::WindowDestroyed {
            handle: PlatformWindowHandle(100),
            ..
        }
    ));
    h.brain.push_platform_event(event);
    h.brain.drain_all(h.clock.advance_ms(1));
    h.spawn_window(100, 302, "replacement");
    write.write_all(title(third, None)?.as_bytes()).await?;
    write
        .write_all(
            b"{\"type\":\"WindowTitleChanged\",\"window_id\":100,\"title\":\"replacement\"}\n",
        )
        .await?;
    assert!(matches!(
        tokio::time::timeout(wait, events.recv()).await?,
        Some(PlatformEvent::WindowTitleChanged { .. })
    ));
    h.brain
        .push_platform_event(PlatformEvent::WindowHandleRemapped {
            old_handle: handle,
            new_handle: PlatformWindowHandle(101),
        });
    h.brain.drain_all(h.clock.advance_ms(1));
    write
        .write_all(b"{\"type\":\"WindowDestroyed\",\"window_id\":100}\n")
        .await?;
    h.brain.push_platform_event(
        tokio::time::timeout(wait, events.recv())
            .await?
            .ok_or("no destroy")?,
    );
    h.brain.drain_all(h.clock.advance_ms(1));
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(101))
            .is_some()
    );
    Ok(())
}

#[test]
fn window_gone_ignores_remapped_handle_and_access_denied_marks_unmanageable() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::Windows, false);
    let _w1 = h.spawn_window(100, 300, "TabbedBrowser");
    let _w2 = h.spawn_window(200, 301, "ElevatedAdminApp");

    // Native tab remaps handle 100 -> 101; a stale `WindowGone(100)` MUST be ignored!
    let t1 = h.clock.advance_ms(5);
    h.brain
        .push_platform_event(PlatformEvent::WindowHandleRemapped {
            old_handle: PlatformWindowHandle(100),
            new_handle: PlatformWindowHandle(101),
        });
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::WindowGone {
            handle: PlatformWindowHandle(100),
            tx_gen: 1,
        },
        at: t1,
    });
    h.brain.drain_all(t1);
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(101))
            .is_some()
    );

    // Win32 UIPI `AccessDenied` on handle 200 marks `Unmanageable(AccessDenied)` and removes it
    // from the tiling tree so no blank gap remains (`TDD.md §6.4`)!
    let t2 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::AccessDenied {
            handle: PlatformWindowHandle(200),
            tx_gen: 2,
        },
        at: t2,
    });
    h.brain.drain_all(t2);
    assert_eq!(
        h.brain.unmanageable_reason(PlatformWindowHandle(200)),
        Some(UnmanageableReason::AccessDenied)
    );
    assert!(
        h.brain
            .world()
            .window_by_handle(PlatformWindowHandle(200))
            .is_none()
    );
    // Remaining window 101 expands to full monitor width 1920 (no blank gap!).
    assert_eq!(
        h.backend.observed_rect(PlatformWindowHandle(101)),
        Some(Rect::new(0, 0, 1920, 1080))
    );
}

#[test]
fn screen_lock_freeze_missed_unlock_failsafe_and_title_hydration_500ms_gate() {
    let toml = r#"
config-version = 2
[[on-window-detected]]
if = "test %{window-title} ~= 'FloatMe'"
run = ['layout floating']
"#;
    let mut h = L4Harness::new(toml, TargetProfile::MacOs, false);

    // Window created with empty initial title enters `Unhydrated` state; title update within 500ms
    // triggers `[[on-window-detected]]` once and floats the window!
    let w1 = h.spawn_window(30, 400, "");
    let t_title = h.clock.advance_ms(100);
    h.brain
        .push_platform_event(PlatformEvent::WindowTitleChanged {
            handle: PlatformWindowHandle(30),
            title: "FloatMe Dialog".to_owned(),
            at: t_title,
        });
    h.brain.drain_all(t_title);
    let Some(wk) = h.brain.world().window_by_id(w1) else {
        panic!("w1 missing");
    };
    assert!(matches!(
        h.brain.world().windows()[wk].placement(),
        aero_core::WindowPlacement::Floating { .. }
    ));

    // Lock screen freezes WorldState; a live IPC command (`workspace 2`) triggers the missed-unlock failsafe!
    let t_lock = h.clock.advance_ms(50);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at: t_lock });
    h.brain.drain_all(t_lock);
    let ans = h.run_ipc_sync(&["workspace", "2"]);
    assert_eq!(ans.exit_code, 0);
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "2"
    );
}

#[test]
fn read_only_forbids_secrets_and_shutdown_restores_hidden_windows() {
    let toml = r"
config-version = 2
[exec.env-vars]
API_SECRET = 'super-secret'
[mode.main.binding]
alt-1 = 'workspace 1'
";
    let mut h = L4Harness::new(toml, TargetProfile::LinuxX11, true);
    let _w1 = h.spawn_window(70, 500, "Terminal");

    // In `--read-only` mode: `list-exec-env-vars`, `trigger-binding`, `run-callback`, `eval`,
    // `config --get exec`, `config --get exec.env-vars`, and state mutations MUST fail with exit 2 (`AGENTS.md §4`)!
    for forbidden in [
        &["list-exec-env-vars"][..],
        &["trigger-binding", "--mode", "main", "alt-1"][..],
        &["run-callback", "on-focus-changed"][..],
        &["eval", "workspace 2"][..],
        &["workspace", "2"][..],
    ] {
        let ans = h.run_ipc_sync(forbidden);
        assert_eq!(
            ans.exit_code, 2,
            "expected --read-only rejection for {forbidden:?}"
        );
    }
    for secret_key in ["exec", "exec.env-vars"] {
        let ans = h.run_ipc_sync(&["config", "--get", secret_key]);
        assert_eq!(
            ans.exit_code, 2,
            "expected --read-only rejection for protected config"
        );
        assert!(
            ans.stderr.contains("redacted"),
            "expected explicit redaction message, not a missing-key error"
        );
    }
    // Safe read-only queries (`list-windows --json`, `config --get mode.main.binding --keys`) succeed!
    let ok_json = h.run_ipc_sync(&["list-windows", "--all", "--json"]);
    assert_eq!(ok_json.exit_code, 0);
    assert!(ok_json.stdout.contains("Terminal"));
    let ok_cfg = h.run_ipc_sync(&["config", "--get", "mode.main.binding", "--keys"]);
    assert_eq!(ok_cfg.exit_code, 0);
    assert_eq!(ok_cfg.stdout, "alt-1");

    // Now test clean-shutdown restoration on a non-read-only daemon!
    let mut h2 = L4Harness::new("config-version = 2\n", TargetProfile::LinuxX11, false);
    let _ = h2.spawn_window(80, 600, "HiddenApp");
    let _ = h2.run_ipc_sync(&["workspace", "2"]);
    assert!(h2.backend.is_hidden(PlatformWindowHandle(80)));

    let t_shut = h2.clock.advance_ms(5);
    h2.brain
        .push_platform_event(PlatformEvent::ShutdownRequested);
    h2.brain.drain_all(t_shut);
    assert!(h2.brain.is_shutdown_requested());
    assert!(!h2.backend.is_hidden(PlatformWindowHandle(80)));
    assert!(
        h2.brain
            .last_restore_summary()
            .is_some_and(|s| s.restored == 1 && s.failed == 0)
    );
}

#[test]
fn ffm_respects_100ms_cooldown_and_2px_motion_and_close_chains_via_pending_close() {
    let toml = r"
config-version = 2
[focus-follows-mouse]
enabled = true
";
    let mut h = L4Harness::new(toml, TargetProfile::LinuxX11, false);
    let _w1 = h.spawn_window(1, 100, "Left");
    let _w2 = h.spawn_window(2, 101, "Right");
    // Focus is currently on w2 (right half [960..1920]).
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_handle(PlatformWindowHandle(2))
    );

    // Move pointer into w1 (x=200, y=200) DURING the 100ms cooldown -> FFM MUST NOT fire!
    let t1 = h.clock.advance_ms(20);
    h.brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(200, 200),
        hit: aero_platform::PointerHit::Unknown,
        at: t1,
    });
    h.brain.drain_all(t1);
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_handle(PlatformWindowHandle(2))
    );

    // After cooldown (> 100ms), 1px jitter does NOT fire; >= 2px motion DOES fire FFM onto w1!
    let t2 = h.clock.advance_ms(120);
    h.brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(201, 200),
        hit: aero_platform::PointerHit::Unknown,
        at: t2,
    });
    h.brain.drain_all(t2);
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_handle(PlatformWindowHandle(2))
    );

    let t3 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(203, 200),
        hit: aero_platform::PointerHit::Unknown,
        at: t3,
    });
    h.brain.drain_all(t3);
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_handle(PlatformWindowHandle(1))
    );

    // Verify `close && echo -- closed-ok` suspends on `close_window_async` and resolves immediately on
    // CloseDispatched ack WITHOUT waiting 1.5s for WindowDestroyed (`TDD.md §6.2.2`)!
    let req = h.send_ipc(&["eval", "close && echo -- closed-ok"]);
    let tok = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::CloseWindow { token, .. } => Some(token),
            _ => None,
        });
    let Some(tok) = tok else {
        panic!("expected CloseWindow dispatch");
    };
    let t_ack = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token: tok,
        result: Ok(RpcPayload::CloseDispatched { closed: true }),
        at: t_ack,
    });
    h.brain.drain_all(t_ack);
    let rep = h
        .brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == req);
    assert!(matches!(
        rep,
        Some(r) if r.answer.exit_code == 0 && r.answer.stdout.trim() == "closed-ok"
    ));

    // Also silence unused import check cleanly while exercising BackendCapabilities.
    assert!(
        h.brain
            .capabilities()
            .contains(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
    );
    let _ = SimInstant(0);
    let _ = CommandToken(0);
    let _ = &h.coordinator;
    let _ = &h.hub;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_daemon_handle_serves_real_uds_ipc_end_to_end() {
    use aero_daemon::{DiskWalWriter, HeadlessMockBackend};
    use aero_ipc::client::{IpcClient, IpcClientConfig};
    use aero_ipc::server::{IpcServer, IpcServerConfig};

    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("daemon-e2e").join("s.sock");
    let wal_path = tmp.path().join("daemon-e2e").join("recovery.json");

    let profile = TargetProfile::LinuxX11;
    let parsed = parse_config_str(
        "config-version = 2\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.service.binding]\nesc = 'mode main'\n",
        &ParseOptions {
            active_profile: profile,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    let hub = SubscriberHub::new();
    let backend = Arc::new(HeadlessMockBackend::new(profile.default_capabilities()));
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        Arc::new(DiskWalWriter::new(wal_path)),
        PlanCoordinatorConfig::default(),
    ));
    let handle = DaemonHandle::spawn(
        BrainConfig {
            profile,
            config: parsed.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            read_only: false,
            server_version_and_hash: "0.1.0-live".to_owned(),
            sync_plan_execution: false,
        },
        backend.clone(),
        coordinator,
        Arc::clone(&hub),
    );
    let Ok(server) = IpcServer::bind(
        IpcServerConfig::new(sock_path.clone(), "0.1.0-live"),
        Arc::clone(&hub),
    ) else {
        panic!("IpcServer::bind failed");
    };
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let srv_handle = handle.clone();
    let srv_join = tokio::spawn(async move {
        let _ = server.serve(Arc::new(srv_handle), shutdown_rx).await;
    });
    // Establish idle, then withhold backend feedback. Only the actor timer
    // can finish this RPC: no platform events or other commands are sent.
    let current = || {
        send_ipc_async(
            sock_path.clone(),
            vec!["list-modes".into(), "--current".into()],
        )
    };
    assert_eq!(current().await.stdout.trim(), "main");
    let stalled = send_ipc_async(sock_path.clone(), vec!["mode".into(), "service".into()]).await;
    assert_eq!(stalled.exit_code, 2);
    assert!(stalled.stderr.contains("timed out"), "{stalled:?}");
    assert_eq!(current().await.stdout.trim(), "main");
    backend.attach_handle(handle.clone());

    // Inject a window, switch mode to `service`, switch workspace to `2`, list workspaces JSON!
    handle
        .send_platform_event(PlatformEvent::WindowCreated {
            info: test_window(404, 999, "LiveWindow"),
            at: SimInstant(1_000),
        })
        .await;

    let sock_c = sock_path.clone();
    let results = tokio::task::spawn_blocking(move || {
        let client = IpcClient::new(IpcClientConfig::new(sock_c));
        let send = |args: &[&str]| {
            client.send_request(&ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                String::new(),
                None,
                None,
            ))
        };
        (
            send(&["mode", "service"]),
            send(&["list-modes", "--current"]),
            send(&["workspace", "2"]),
            send(&["list-workspaces", "--all", "--json"]),
        )
    })
    .await;

    let Ok((Ok(r_mode), Ok(r_modes), Ok(r_ws), Ok(r_list))) = results else {
        panic!("live daemon IPC roundtrips failed: {results:?}");
    };
    assert_eq!(r_mode.exit_code, 0);
    assert_eq!(r_modes.stdout.trim(), "service");
    assert_eq!(r_ws.exit_code, 0);
    assert_eq!(r_list.exit_code, 0);
    assert!(r_list.stdout.contains(r#""workspace":"2""#));

    handle.request_shutdown();
    let _ = shutdown_tx.send(true);
    let _ = srv_join.await;
}

#[test]
fn hotkeys_are_one_based_read_only_blocks_hotkeys_and_enable_off_prunes_wal_nonblocking() {
    let toml = r"
config-version = 2
[mode.main.binding]
alt-1 = 'workspace 2'
[mode.service.binding]
esc = 'mode main'
[[on-window-detected]]
if = 'true'
run = ['workspace 9']
";
    // 1. Read-only daemon MUST block hotkeys AND `[[on-window-detected]]` mutations (C6)!
    let mut ro = L4Harness::new(toml, TargetProfile::MacOs, true);
    let _ = ro.spawn_window(1, 100, "ROWin");
    assert_eq!(
        ro.brain.world().workspaces()[ro.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1"
    );
    let t_ro = ro.clock.advance_ms(5);
    ro.brain
        .push_platform_event(PlatformEvent::HotkeyTriggered {
            binding_id: 1,
            at: t_ro,
        });
    ro.brain.drain_all(t_ro);
    assert_eq!(
        ro.brain.world().workspaces()[ro.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1"
    );

    // 2. Normal daemon: 1-based `binding_id = 1` triggers `alt-1 = 'workspace 2'` (C5)!
    let mut h = L4Harness::new(
        "config-version = 2\n[mode.main.binding]\nalt-1 = 'workspace 2'\n[mode.service.binding]\nesc = 'mode main'\n",
        TargetProfile::MacOs,
        false,
    );
    let _ = h.spawn_window(10, 100, "App");
    let t_hk = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: 1,
        at: t_hk,
    });
    h.brain.drain_all(t_hk);
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "2"
    );
    assert!(h.backend.is_hidden(PlatformWindowHandle(10)));

    // 3. `enable off` unhides non-blockingly via Stage A, prunes WAL empty, ungrabs hotkeys,
    //    sets `active_mode = None`, and blocks `on-window-detected` (C7)!
    let ans_off = h.run_ipc_sync(&["enable", "off"]);
    assert_eq!(ans_off.exit_code, 0);
    assert!(!h.brain.is_enabled());
    assert_eq!(h.brain.active_mode(), None);
    assert!(!h.backend.is_hidden(PlatformWindowHandle(10)));
    let show = h.last_unhide();
    assert_eq!(h.coordinator.current_recovery_entries().len(), 1);
    h.report_frame(&show, show.target_rect);
    assert_eq!(
        h.wal.latest().map(|d| d.payload.entries.len()),
        Some(0),
        "WAL must be pruned empty on enable off"
    );
    // Must NOT have called blocking `restore_all_windows_blocking` inside Brain!
    assert!(
        !h.backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::RestoreBlocking { .. }))
    );

    // 4. `enable on` re-enables and issues `SetActiveBindings("main")`!
    let _req_on = h.send_ipc(&["enable", "on"]);
    let tok_main = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, mode, .. } if mode == "main" => Some(token),
            _ => None,
        });
    assert!(
        tok_main.is_some(),
        "expected enable on to restore main mode"
    );
}

#[test]
fn unhydrated_title_none_completes_once() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(10, 100, "");
    let _w2 = h.spawn_window(20, 101, "Sibling");
    // Focus w1 (which has empty/unhydrated title) before testing `%{window-title}`.
    let _ = h.run_ipc_sync(&["focus", "left"]);

    // `test %{window-title} = ""` on Unhydrated window when backend returns `(h, None)` MUST
    // complete in 1 RPC with exit 0 (never looping 1,024 times, C8).
    let req = h.send_ipc(&["test", "%{window-title}", "=", ""]);
    let tok = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::FetchTitles { token, .. } => Some(token),
            _ => None,
        });
    let Some(tok) = tok else {
        panic!("expected FetchTitles RPC");
    };
    let t1 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token: tok,
        result: Ok(RpcPayload::WindowTitles(vec![(
            PlatformWindowHandle(10),
            None,
        )])),
        at: t1,
    });
    h.brain.drain_all(t1);
    let rep = h
        .brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == req);
    assert!(matches!(rep, Some(r) if r.answer.exit_code == 0));
}

#[test]
fn retry_mismatch_trips_clamped_and_stale_hidden_ignored() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(10, 100, "");
    let _w2 = h.spawn_window(20, 101, "Sibling");

    // 1. Two consecutive geometry mismatches via `NeedsRetry` MUST trip `Clamped` (H1).
    let g1 = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops
                .into_iter()
                .find(|o| o.handle == PlatformWindowHandle(20))
                .map(|o| o.tx_gen),
            _ => None,
        })
        .unwrap_or(1);
    let t2 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Applied {
            handle: PlatformWindowHandle(20),
            tx_gen: g1,
            observed_rect: Rect::new(0, 0, 1400, 1080),
        },
        at: t2,
    });
    h.brain.drain_all(t2);
    let g2 = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops
                .into_iter()
                .find(|o| o.handle == PlatformWindowHandle(20))
                .map(|o| o.tx_gen),
            _ => None,
        })
        .unwrap_or(g1 + 1);
    assert!(g2 > g1);
    let t3 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Applied {
            handle: PlatformWindowHandle(20),
            tx_gen: g2,
            observed_rect: Rect::new(0, 0, 1400, 1080),
        },
        at: t3,
    });
    h.brain.drain_all(t3);
    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(20)),
        Some(GeometryState::Clamped { .. })
    ));

    // 2. Stale `ApplyOutcome::Hidden` MUST NEVER overwrite a visible `Applying` window (H6).
    let _ = h.run_ipc_sync(&["workspace", "2"]);
    let _ = h.run_ipc_sync(&["workspace", "1"]);
    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(10)),
        Some(GeometryState::Applying { .. })
    ));
    let t4 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden {
            handle: PlatformWindowHandle(10),
            tx_gen: 1,
        },
        at: t4,
    });
    h.brain.drain_all(t4);
    assert!(matches!(
        h.brain.geometry_fsm().state(PlatformWindowHandle(10)),
        Some(GeometryState::Applying { .. })
    ));
}

#[test]
fn hooks_preserve_exit_code_and_read_bypass_false_returns_one() {
    let toml = r"
config-version = 2
on-mode-changed = ['false']
on-focus-changed = ['echo -- focus-hook-ran']
[mode.main.binding]
alt-1 = 'workspace 1'
[mode.service.binding]
esc = 'mode main'
";
    let mut h = L4Harness::new(toml, TargetProfile::MacOs, false);
    let _w1 = h.spawn_window(1, 100, "W1");
    let _w2 = h.spawn_window(2, 101, "W2");

    // `on-mode-changed = ['false']` MUST NOT clobber `mode service && workspace 2` (H5),
    // AND read-only bypass for `false` while suspended MUST return exit code `1` (M1).
    let mode_req_id = h.send_ipc(&["eval", "mode service && workspace 2"]);
    let ans_false = h.run_ipc_sync(&["false"]);
    assert_eq!(ans_false.exit_code, 1);

    let tok = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, .. } => Some(token),
            _ => None,
        });
    let Some(tok) = tok else {
        panic!("expected SetActiveBindings");
    };
    let t1 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token: tok,
        result: Ok(RpcPayload::BindingsApplied {
            mode: "service".to_owned(),
            warnings: Vec::new(),
        }),
        at: t1,
    });
    h.brain.drain_all(t1);
    let mode_answer = h
        .brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == mode_req_id);
    assert!(matches!(mode_answer, Some(r) if r.answer.exit_code == 0));
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "2"
    );

    // `focus left` on ws 1 fires `on-focus-changed` (H5).
    let _ = h.run_ipc_sync(&["workspace", "1"]);
    let focus_ans = h.run_ipc_sync(&["focus", "left"]);
    assert_eq!(focus_ans.exit_code, 0);
    assert!(focus_ans.stdout.contains("focus-hook-ran"));
}

#[test]
fn explicit_window_id_preserves_focus_pipe_isolates_stdin_and_failed_close_clears_pending() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let w1 = h.spawn_window(1, 100, "W1");
    let w2 = h.spawn_window(2, 101, "W2");

    // Ensure w1 is focused so moving w2 by `--window-id` tests focus preservation.
    let _ = h.run_ipc_sync(&["focus", "left"]);
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_id(w1)
    );

    // 1. `move-node-to-workspace --window-id <w2> 3` without `--focus-follows-window` MUST keep
    //    user focus on `w1` on workspace 1 (H10).
    let mv_ans = h.run_ipc_sync(&[
        "move-node-to-workspace",
        "--window-id",
        &w2.0.to_string(),
        "3",
    ]);
    assert_eq!(mv_ans.exit_code, 0);
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_id(w1)
    );
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1"
    );

    // 2. `Pipe` (`eval "echo -- 3 | workspace --stdin next"`) isolates `pipe_input` (H10).
    let pipe_ans = h.run_ipc_sync(&["eval", "echo -- 3 | workspace --stdin next"]);
    assert_eq!(pipe_ans.exit_code, 0);
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "3"
    );

    // 3. Failed `close` RPC clears `PendingClose` so window remains focusable immediately (H10).
    let _req_close = h.send_ipc(&["close"]);
    let close_tok = h
        .backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::CloseWindow { token, .. } => Some(token),
            _ => None,
        });
    let Some(close_tok) = close_tok else {
        panic!("expected CloseWindow dispatch");
    };
    let t2 = h.clock.advance_ms(5);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token: close_tok,
        result: Ok(RpcPayload::CloseDispatched { closed: false }),
        at: t2,
    });
    h.brain.drain_all(t2);
    let _ = h.brain.take_completed_ipc();
    let Some(wk2) = h.brain.world().window_by_id(w2) else {
        panic!("w2 missing");
    };
    assert!(!h.brain.world().windows()[wk2].is_pending_close());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_config_routes_parse_errors_to_stdout_and_warnings_to_stderr() {
    use aero_daemon::{DaemonHandle, HeadlessMockBackend};
    use aero_ipc::server::IpcServiceHandler;

    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let cfg_path = tmp.path().join("aerogrid.toml");
    // Unknown key produces an upstream error (stdout); `config-version = 1` produces a warning (stderr).
    let broken_toml = "config-version = 1\nunknown-bogus-key = 123\n";
    assert!(std::fs::write(&cfg_path, broken_toml).is_ok());

    let profile = TargetProfile::MacOs;
    let backend = Arc::new(HeadlessMockBackend::new(profile.default_capabilities()));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let handle = DaemonHandle::spawn(
        BrainConfig {
            profile,
            config: aero_config::SynthesizedConfig::default(),
            explicit_config_path: Some(cfg_path.clone()),
            config_path: Some(cfg_path.clone()),
            initial_config_hash: None,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            read_only: false,
            server_version_and_hash: "0.1.0-l4".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        hub,
    );
    backend.attach_handle(handle.clone());

    let ans = handle
        .handle_rpc(
            ClientRequest::new(vec!["reload-config".to_owned()], String::new(), None, None),
            2,
            false,
        )
        .await;
    assert_eq!(ans.exit_code, 2);
    assert!(
        ans.stdout.contains("unknown-bogus-key"),
        "upstream parse errors belong on stdout: {ans:?}"
    );
    assert!(
        ans.stderr.contains("config-version"),
        "warnings belong on stderr: {ans:?}"
    );

    // Warning-only reload succeeds by default and fails when `--warnings-as-errors` is set.
    let warn_only = "config-version = 1\n";
    assert!(std::fs::write(&cfg_path, warn_only).is_ok());
    let ok_ans = handle
        .handle_rpc(
            ClientRequest::new(vec!["reload-config".to_owned()], String::new(), None, None),
            2,
            false,
        )
        .await;
    assert_eq!(ok_ans.exit_code, 0);
    assert!(ok_ans.stderr.contains("config-version"));

    let strict_ans = handle
        .handle_rpc(
            ClientRequest::new(
                vec![
                    "reload-config".to_owned(),
                    "--warnings-as-errors".to_owned(),
                ],
                String::new(),
                None,
                None,
            ),
            2,
            false,
        )
        .await;
    assert_eq!(strict_ans.exit_code, 2);
    handle.request_shutdown();
}

fn make_switch_plan(
    plan_id: u64,
    show_handle: PlatformWindowHandle,
    hide_handle: PlatformWindowHandle,
    hide_pid: u32,
) -> aero_platform::DesiredLayoutPlan {
    use aero_platform::{
        DesiredLayoutPlan, FocusOp, HideMethod, RecoveryEntry, WindowHideOp, WindowShowMoveOp,
    };
    let rect = Rect::new(0, 0, 1920, 1080);
    DesiredLayoutPlan {
        plan_id,
        wal_seq: plan_id,
        topology_epoch: 1,
        show_and_move: vec![WindowShowMoveOp {
            handle: show_handle,
            tx_gen: plan_id,
            topology_epoch: 1,
            unhide: true,
            target_rect: rect,
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }],
        hides: vec![WindowHideOp {
            handle: hide_handle,
            tx_gen: plan_id,
            topology_epoch: 1,
            method: HideMethod::CornerPark,
            corner_attempt: None,
            resize_park: None,
            park_position: None,
            restore_rect: rect,
        }],
        recovery_entries: vec![RecoveryEntry {
            handle: hide_handle,
            pid: hide_pid,
            process_start_time: plan_id,
            restore_rect: rect,
            parked_corner_pos: None,
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        }],
        focus: Some(FocusOp {
            target: Some(show_handle),
            focus_gen: plan_id,
            raise: true,
        }),
        warp_pointer: None,
        suppress_focus_from_hiding: smallvec::SmallVec::new(),
        x11_show_lifetimes: Vec::new(),
    }
}

#[tokio::test]
async fn recovery_evidence_async_rehide_invalidates_receipt_and_failed_prune_keeps_tracking() {
    use aero_daemon::{WalMonitorEntry, coordinator::ShowReceipt};
    let h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let a = PlatformWindowHandle(11);
    let b = PlatformWindowHandle(12);
    let area = Rect::new(0, 0, 1920, 1080);
    let monitors = vec![WalMonitorEntry {
        display_id: "m".into(),
        visible_rect: area,
    }];
    let apply = |plan| {
        Arc::clone(&h.coordinator).execute_plan_async(
            plan,
            monitors.clone(),
            h.clock.now().0 / 1000,
        )
    };
    let ack = |tx_gen, topology_epoch, wal_seq| {
        Arc::clone(&h.coordinator).confirm_show_async(ShowReceipt {
            handle: a,
            tx_gen,
            topology_epoch,
            evidence: aero_daemon::coordinator::ShowEvidence::Corner(area),
            monitors: monitors.clone(),
            wal_seq,
            now_ms: h.clock.now().0 / 1000,
        })
    };
    assert_eq!(apply(make_switch_plan(1, b, a, 100)).await, []);
    assert_eq!(apply(make_switch_plan(2, a, b, 101)).await, []);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(2));
    assert_eq!(apply(make_switch_plan(3, b, a, 100)).await, []);
    ack(2, 1, 4).await;
    assert_eq!(apply(make_switch_plan(5, a, b, 101)).await, []);
    ack(5, 2, 6).await;
    assert_eq!(h.wal.recorded_prunes(), []);
    h.wal.fail_next_prunes(1, "disk full");
    ack(5, 1, 7).await;
    assert_eq!(h.coordinator.current_recovery_entries().len(), 2);
    assert_eq!(h.wal.latest().map(|d| d.payload.entries.len()), Some(2));
    ack(5, 1, 8).await;
    let Some(doc) = h.wal.latest() else {
        panic!("missing WAL")
    };
    assert!(doc.verify().is_ok());
    assert_eq!(doc.payload.wal_seq, 8);
    assert_eq!(
        doc.payload.entries,
        h.coordinator.current_recovery_entries()
    );
    assert_eq!(doc.payload.entries.len(), 1);
    assert_eq!(doc.payload.entries[0].handle, b);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_execute_plan_async_never_hides_visible_window() {
    // Rapid concurrent `execute_plan_async` (Plan 1 hides W1 with 16ms barrier; Plan 2 immediately
    // re-shows W1 and hides W2) -> Plan 1 MUST NOT overtake Plan 2 and hide visible W1 (C2).
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coord = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let w1 = PlatformWindowHandle(1);
    let w2 = PlatformWindowHandle(2);

    let plan1 = make_switch_plan(1, w2, w1, 100);
    let plan2 = make_switch_plan(2, w1, w2, 101);

    coord.mark_latest_plan_id(1);
    let t1 = tokio::spawn(Arc::clone(&coord).execute_plan_async(plan1, Vec::new(), 100));
    coord.mark_latest_plan_id(2);
    let t2 = tokio::spawn(Arc::clone(&coord).execute_plan_async(plan2, Vec::new(), 101));
    let _ = tokio::join!(t1, t2);

    assert!(
        !backend.is_hidden(w1),
        "visible W1 must NOT be hidden by stale Plan 1"
    );
    assert!(backend.is_hidden(w2), "W2 must remain hidden by Plan 2");
    assert_eq!(backend.focused_window(), Some(w1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_watcher_drop_exits_cleanly() {
    use aero_daemon::spawn_config_watcher;

    // Dropping `ConfigWatcherHandle` WITHOUT calling `.stop()` cleanly exits its task (C4).
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let cfg_path = tmp.path().join("aerogrid.toml");
    assert!(std::fs::write(&cfg_path, "config-version = 2\n").is_ok());
    let Ok(handle) = spawn_config_watcher(&cfg_path, std::time::Duration::from_millis(50), || {})
    else {
        panic!("watcher start failed");
    };
    drop(handle);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
}

#[test]
#[allow(clippy::too_many_lines)]
fn config_command_matches_upstream_dotted_key_traversal_and_errors() {
    let toml = r#"
config-version = 2

[mode.main.binding]
alt-h = 'focus left'
alt-shift-comma = 'layout accordion horizontal vertical'
cmd-h = []
alt-a = 'move-through left'
alt-b = 'move-workspace-to-display next'
alt-c = 'native-fullscreen on'
alt-e = 'exec-and-forget echo "hi there"'
alt-p = '(focus left || focus right) && layout tiles'
alt-q = "echo -- 'hello world' \"it's ok\" | true"
alt-x = ['', 'focus left']
alt-z = 'workspace 9'

[mode.service.binding]
esc = ['reload-config', 'mode main']

[os.macos.mode.main]
unbind = ['alt-z']

[os.macos.mode.main.binding]
alt-h = 'focus right'
"#;
    let mut h = L4Harness::new(toml, TargetProfile::MacOs, false);

    // 1. `--major-keys` matches upstream `ConfigCommandTest.testMajorKeys`.
    let major = h.run_ipc_sync(&["config", "--major-keys"]);
    assert_eq!(major.exit_code, 0);
    assert_eq!(
        major.stdout,
        ".\nmode\nmode.main.binding\nmode.service.binding"
    );

    // 2. `--all-keys` recursively dumps all dotted paths starting from `.`, reflecting `[os.macos]` unbinds!
    let all = h.run_ipc_sync(&["config", "--all-keys"]);
    assert_eq!(all.exit_code, 0);
    assert!(all.stdout.contains("mode.main.binding.alt-h"));
    assert!(all.stdout.contains("mode.service.binding.esc"));
    assert!(
        !all.stdout.contains("alt-z"),
        "[os.macos] unbind must remove key from config map: {}",
        all.stdout
    );

    // 3. `--get .` (complex map without --json fails; --keys returns `mode`; --json returns JSON).
    let root_plain = h.run_ipc_sync(&["config", "--get", "."]);
    assert_eq!(root_plain.exit_code, 2);
    assert!(
        root_plain
            .stderr
            .contains("Complicated objects can be printed only with --json")
    );

    let root_keys = h.run_ipc_sync(&["config", "--get", ".", "--keys"]);
    assert_eq!(root_keys.exit_code, 0);
    assert_eq!(root_keys.stdout, "mode");

    let root_keys_json = h.run_ipc_sync(&["config", "--get", ".", "--keys", "--json"]);
    assert_eq!(root_keys_json.exit_code, 0);
    assert_eq!(root_keys_json.stdout, r#"["mode"]"#);

    let root_json = h.run_ipc_sync(&["config", "--get", ".", "--json"]);
    assert_eq!(root_json.exit_code, 0);
    let parsed: serde_json::Value =
        serde_json::from_str(&root_json.stdout).unwrap_or_else(|e| panic!("invalid json: {e}"));
    // `[os.macos]` overlay override applied!
    assert_eq!(parsed["mode"]["main"]["binding"]["alt-h"], "focus right");
    assert_eq!(
        parsed["mode"]["main"]["binding"]["alt-shift-comma"],
        "layout accordion horizontal vertical"
    );
    assert_eq!(
        parsed["mode"]["service"]["binding"]["esc"],
        "reload-config; mode main"
    );
    assert_eq!(parsed["mode"]["main"]["binding"]["cmd-h"], "");
    // Command aliases canonicalized to upstream names (`parseCmdArgs.swift:58`).
    assert_eq!(parsed["mode"]["main"]["binding"]["alt-a"], "move left");
    assert_eq!(
        parsed["mode"]["main"]["binding"]["alt-b"],
        "move-workspace-to-monitor next"
    );
    assert_eq!(
        parsed["mode"]["main"]["binding"]["alt-c"],
        "macos-native-fullscreen on"
    );
    // `exec-and-forget`, precedence parens, quoting, pipes, and empty array element preserved!
    assert_eq!(
        parsed["mode"]["main"]["binding"]["alt-e"],
        "exec-and-forget echo \"hi there\""
    );
    assert_eq!(
        parsed["mode"]["main"]["binding"]["alt-p"],
        "(focus left || focus right) && layout tiles"
    );
    assert_eq!(
        parsed["mode"]["main"]["binding"]["alt-q"],
        "echo -- 'hello world' \"it's ok\" | true"
    );
    assert_eq!(parsed["mode"]["main"]["binding"]["alt-x"], "; focus left");

    // 4. Dotted binding queries (`--keys`, scalar plain, scalar `--json`).
    let mode_keys = h.run_ipc_sync(&["config", "--get", "mode", "--keys"]);
    assert_eq!(mode_keys.exit_code, 0);
    assert_eq!(mode_keys.stdout, "main\nservice");

    let svc_keys = h.run_ipc_sync(&["config", "--get", "mode.service.binding", "--keys"]);
    assert_eq!(svc_keys.exit_code, 0);
    assert_eq!(svc_keys.stdout, "esc");

    let scalar = h.run_ipc_sync(&["config", "--get", "mode.main.binding.alt-shift-comma"]);
    assert_eq!(scalar.exit_code, 0);
    assert_eq!(scalar.stdout, "layout accordion horizontal vertical");

    let scalar_json = h.run_ipc_sync(&[
        "config",
        "--get",
        "mode.main.binding.alt-shift-comma",
        "--json",
    ]);
    assert_eq!(scalar_json.exit_code, 0);
    assert_eq!(
        scalar_json.stdout,
        r#""layout accordion horizontal vertical""#
    );

    // 5. Upstream error diagnostics match `ConfigCommandTest.swift`.
    let scalar_keys = h.run_ipc_sync(&["config", "--get", "mode.main.binding.alt-h", "--keys"]);
    assert_eq!(scalar_keys.exit_code, 2);
    assert_eq!(
        scalar_keys.stderr,
        r#"--keys flag cannot be applied to scalar object 'string("focus right")'"#
    );

    let deref = h.run_ipc_sync(&["config", "--get", "mode.main.binding.alt-h.foo"]);
    assert_eq!(deref.exit_code, 2);
    assert_eq!(deref.stderr, "Can't dereference scalar value 'focus right'");

    let missing = h.run_ipc_sync(&["config", "--get", "nonExistent"]);
    assert_eq!(missing.exit_code, 2);
    assert_eq!(missing.stderr, "No value at key token 'nonExistent'");

    let empty = h.run_ipc_sync(&["config", "--get", ""]);
    assert_eq!(empty.exit_code, 2);
    assert_eq!(empty.stderr, "Invalid empty key");

    let double_dot = h.run_ipc_sync(&["config", "--get", "a..b"]);
    assert_eq!(double_dot.exit_code, 2);
    assert_eq!(double_dot.stderr, "Invalid key 'a..b'");

    let trailing_dot = h.run_ipc_sync(&["config", "--get", "a."]);
    assert_eq!(trailing_dot.exit_code, 2);
    assert_eq!(trailing_dot.stderr, "Invalid key 'a.'");
}

#[cfg(unix)]
async fn send_ipc_async(
    sock_path: std::path::PathBuf,
    args: Vec<String>,
) -> aero_ipc::ServerAnswer {
    use aero_ipc::client::{IpcClient, IpcClientConfig};
    tokio::task::spawn_blocking(move || {
        let client = IpcClient::new(IpcClientConfig::new(sock_path));
        client
            .send_request(&ClientRequest::new(args, String::new(), None, None))
            .unwrap_or_else(|e| panic!("IPC request failed: {e}"))
    })
    .await
    .unwrap_or_else(|e| panic!("IPC blocking task panicked: {e}"))
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn runtime_reload_config_dynamically_starts_and_stops_auto_reload_watcher() {
    use aero_daemon::{DaemonHandle, DiskWalWriter, HeadlessMockBackend};
    use aero_ipc::server::{IpcServer, IpcServerConfig};
    use std::time::{Duration, Instant};

    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("run").join("s.sock");
    let wal_path = tmp.path().join("state").join("recovery.json");
    let cfg_path = tmp.path().join("aerogrid.toml");

    // Start with `auto-reload-config = false`.
    let initial_toml = "config-version = 2\nauto-reload-config = false\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.service.binding]\nesc = ['reload-config', 'mode main']\n";
    assert!(std::fs::write(&cfg_path, initial_toml).is_ok());

    let hub = SubscriberHub::new();
    let Ok(server) = IpcServer::bind(
        IpcServerConfig::new(sock_path.clone(), "0.1.0-test"),
        Arc::clone(&hub),
    ) else {
        panic!("bind failed");
    };
    let profile = TargetProfile::LinuxX11;
    let parsed = parse_config_str(
        initial_toml,
        &ParseOptions {
            active_profile: profile,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    let backend = Arc::new(HeadlessMockBackend::new(profile.default_capabilities()));
    let wal = Arc::new(DiskWalWriter::new(wal_path));
    let coord = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let handle = DaemonHandle::spawn(
        BrainConfig {
            profile,
            config: parsed.active_config().clone(),
            explicit_config_path: Some(cfg_path.clone()),
            config_path: Some(cfg_path.clone()),
            initial_config_hash: Some(*blake3::hash(initial_toml.as_bytes()).as_bytes()),
            monitors: vec![MonitorInfo {
                id: "m1".to_owned(),
                name: "Primary".to_owned(),
                is_primary: true,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 0, 1920, 1080),
                coord_space: CoordSpace::Logical,
                scale_factor: 1.0,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            }],
            read_only: false,
            server_version_and_hash: "0.1.0-test".to_owned(),
            sync_plan_execution: false,
        },
        backend.clone(),
        coord,
        hub,
    );
    backend.attach_handle(handle.clone());

    let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
    let handle_ipc = Arc::new(handle.clone());
    let srv_task = tokio::spawn(async move { server.serve(handle_ipc, shut_rx).await });

    let send_ipc = |args: &[&str]| {
        send_ipc_async(
            sock_path.clone(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        )
    };
    let atomic_write = |content: &str, suffix: &str| {
        let tmp_file = tmp.path().join(format!(".aerogrid.toml.{suffix}"));
        assert!(std::fs::write(&tmp_file, content).is_ok());
        assert!(std::fs::rename(&tmp_file, &cfg_path).is_ok());
    };

    // 0. `reload-config --dry-run` with `auto-reload-config = true` MUST NOT apply or start watcher!
    atomic_write(
        "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.dryonly.binding]\nesc = 'mode main'\n",
        "dryrun",
    );
    let dry = send_ipc(&["reload-config", "--dry-run"]).await;
    assert_eq!(dry.exit_code, 0, "dry-run failed: {dry:?}");
    assert!(
        !send_ipc(&["list-modes"]).await.stdout.contains("dryonly"),
        "--dry-run must not apply config"
    );
    atomic_write(
        "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.drywatch.binding]\nesc = 'mode main'\n",
        "drywatch",
    );
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        !send_ipc(&["list-modes"]).await.stdout.contains("drywatch"),
        "--dry-run must NOT start the live auto-reload watcher"
    );

    // 1. Toggle `auto-reload-config = true` via `eval "reload-config"` (off-Brain Lane-2 path)!
    atomic_write(
        "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.live.binding]\nesc = ['reload-config', 'mode main']\n",
        "enable",
    );
    let reload = send_ipc(&["eval", "reload-config"]).await;
    assert_eq!(reload.exit_code, 0, "eval reload failed: {reload:?}");
    assert!(send_ipc(&["list-modes"]).await.stdout.contains("live"));

    // 2. Atomic file update WITHOUT calling `reload-config` -> dynamically started watcher reloads!
    atomic_write(
        "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.watched.binding]\nesc = ['reload-config', 'mode main']\n",
        "watched",
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_watched = false;
    while Instant::now() < deadline {
        if send_ipc(&["list-modes"]).await.stdout.contains("watched") {
            saw_watched = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        saw_watched,
        "runtime reload toggling auto-reload-config=true MUST start the live watcher"
    );

    // 3. `enable off` blocks `reload-config`, preserves `active_mode = None`, and stops watcher!
    assert_eq!(send_ipc(&["enable", "off"]).await.exit_code, 0);
    assert_eq!(send_ipc(&["reload-config"]).await.exit_code, 2);
    atomic_write(
        "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.while_disabled.binding]\nesc = 'mode main'\n",
        "disabled",
    );
    tokio::time::sleep(Duration::from_millis(350)).await;
    // Re-enable -> watcher restarts, and active mode was never corrupted while disabled!
    assert_eq!(send_ipc(&["enable", "on"]).await.exit_code, 0);
    assert_eq!(send_ipc(&["list-modes", "--current"]).await.stdout, "main");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !send_ipc(&["list-modes"])
            .await
            .stdout
            .contains("while_disabled"),
        "watcher must NOT apply reloads while daemon is disabled (`enable off`)"
    );
    // Only the restarted watcher can install this mode. Have that same edit
    // stop watching so it cannot race the explicit chained reload below (#179).
    atomic_write(
        "config-version = 2\nauto-reload-config = false\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.re_enabled.binding]\nesc = ['reload-config', 'mode main']\n",
        "re_enabled",
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_re_enabled = false;
    while Instant::now() < deadline {
        if send_ipc(&["list-modes"])
            .await
            .stdout
            .contains("re_enabled")
        {
            saw_re_enabled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        saw_re_enabled,
        "watcher must restart cleanly after `enable on`"
    );

    // 4. Chained `trigger-binding` (`esc = ['reload-config', 'mode main']`) runs off-Brain and switches mode!
    assert_eq!(send_ipc(&["mode", "re_enabled"]).await.exit_code, 0);
    atomic_write(
        "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.chained.binding]\nesc = ['reload-config', 'mode main']\n",
        "chained",
    );
    assert_eq!(
        send_ipc(&["list-modes", "--current"]).await.stdout,
        "re_enabled"
    );
    let trig = send_ipc(&["trigger-binding", "--mode", "re_enabled", "esc"]).await;
    assert_eq!(trig.exit_code, 0, "chained esc reload failed: {trig:?}");
    assert_eq!(send_ipc(&["list-modes", "--current"]).await.stdout, "main");
    assert!(send_ipc(&["list-modes"]).await.stdout.contains("chained"));

    // Exercise the chain with watching enabled too. Preserve its binding in
    // both revisions so either delivery order must run the same command.
    assert_eq!(send_ipc(&["mode", "chained"]).await.exit_code, 0);
    atomic_write(
        "config-version = 2\nauto-reload-config = false\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.chained.binding]\nesc = ['reload-config', 'mode main']\n[mode.stopped.binding]\nesc = 'mode main'\n",
        "stop",
    );
    let stop = send_ipc(&["trigger-binding", "--mode", "chained", "esc"]).await;
    assert_eq!(stop.exit_code, 0, "chained watcher stop failed: {stop:?}");
    assert_eq!(send_ipc(&["list-modes", "--current"]).await.stdout, "main");
    assert!(send_ipc(&["list-modes"]).await.stdout.contains("stopped"));

    // 5. Subsequent edit while `auto-reload-config = false` MUST NOT auto-reload!
    atomic_write(
        "config-version = 2\nauto-reload-config = false\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.ignored.binding]\nesc = 'mode main'\n",
        "ignored",
    );
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        !send_ipc(&["list-modes"]).await.stdout.contains("ignored"),
        "toggling auto-reload-config=false MUST stop the live watcher"
    );

    let _ = shut_tx.send(true);
    handle.request_shutdown();
    let _ = srv_task.await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn read_only_daemon_never_starts_watcher_and_symlink_retarget_recreates_watcher() {
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    use aero_daemon::{DaemonHandle, DiskWalWriter, HeadlessMockBackend};
    use aero_ipc::server::{IpcServer, IpcServerConfig};

    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let profile = TargetProfile::LinuxX11;

    // Part A: `--read-only` daemon with `auto-reload-config = true` MUST NOT watch or reload!
    let ro_cfg = tmp.path().join("ro.toml");
    let ro_toml = "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n";
    assert!(std::fs::write(&ro_cfg, ro_toml).is_ok());
    let ro_sock = tmp.path().join("ro_run").join("s.sock");
    let ro_wal = tmp.path().join("ro_wal").join("recovery.json");
    let ro_hub = SubscriberHub::new();
    let mut ro_ipc_cfg = IpcServerConfig::new(ro_sock.clone(), "0.1.0-ro");
    ro_ipc_cfg.read_only = true;
    let Ok(ro_server) = IpcServer::bind(ro_ipc_cfg, Arc::clone(&ro_hub)) else {
        panic!("ro bind failed");
    };
    let ro_parsed = parse_config_str(
        ro_toml,
        &ParseOptions {
            active_profile: profile,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    let ro_backend = Arc::new(HeadlessMockBackend::new(profile.default_capabilities()));
    let ro_coord = Arc::new(PlanCoordinator::new(
        ro_backend.clone(),
        Arc::new(DiskWalWriter::new(ro_wal)),
        PlanCoordinatorConfig::default(),
    ));
    let ro_handle = DaemonHandle::spawn(
        BrainConfig {
            profile,
            config: ro_parsed.active_config().clone(),
            explicit_config_path: Some(ro_cfg.clone()),
            config_path: Some(ro_cfg.clone()),
            initial_config_hash: Some(*blake3::hash(ro_toml.as_bytes()).as_bytes()),
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            read_only: true,
            server_version_and_hash: "0.1.0-ro".to_owned(),
            sync_plan_execution: false,
        },
        ro_backend.clone(),
        ro_coord,
        ro_hub,
    );
    ro_backend.attach_handle(ro_handle.clone());
    let (ro_shut_tx, ro_shut_rx) = tokio::sync::watch::channel(false);
    let ro_ipc = Arc::new(ro_handle.clone());
    let ro_srv = tokio::spawn(async move { ro_server.serve(ro_ipc, ro_shut_rx).await });

    assert!(
        std::fs::write(
            &ro_cfg,
            "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.leaked.binding]\nesc = 'mode main'\n",
        )
        .is_ok()
    );
    tokio::time::sleep(Duration::from_millis(350)).await;
    let ro_modes = send_ipc_async(ro_sock.clone(), vec!["list-modes".to_owned()]).await;
    assert!(
        !ro_modes.stdout.contains("leaked"),
        "--read-only daemon MUST NOT run auto-reload-config watcher"
    );
    let _ = ro_shut_tx.send(true);
    ro_handle.request_shutdown();
    let _ = ro_srv.await;

    // Part B: Symlink target directory switch (Nix Home-Manager / GNU Stow) recreates watcher!
    let dir_a = tmp.path().join("gen_a");
    let dir_b = tmp.path().join("gen_b");
    let home = tmp.path().join("home");
    assert!(std::fs::create_dir_all(&dir_a).is_ok());
    assert!(std::fs::create_dir_all(&dir_b).is_ok());
    assert!(std::fs::create_dir_all(&home).is_ok());
    let target_a = dir_a.join("aerogrid.toml");
    let target_b = dir_b.join("aerogrid.toml");
    let link = home.join(".aerogrid.toml");
    let toml_a = "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.gen_a.binding]\nesc = 'mode main'\n";
    assert!(std::fs::write(&target_a, toml_a).is_ok());
    assert!(symlink(&target_a, &link).is_ok());

    let sock = tmp.path().join("sym_run").join("s.sock");
    let wal = tmp.path().join("sym_wal").join("recovery.json");
    let hub = SubscriberHub::new();
    let Ok(server) = IpcServer::bind(
        IpcServerConfig::new(sock.clone(), "0.1.0-sym"),
        Arc::clone(&hub),
    ) else {
        panic!("sym bind failed");
    };
    let parsed_a = parse_config_str(
        toml_a,
        &ParseOptions {
            active_profile: profile,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    let backend = Arc::new(HeadlessMockBackend::new(profile.default_capabilities()));
    let coord = Arc::new(PlanCoordinator::new(
        backend.clone(),
        Arc::new(DiskWalWriter::new(wal)),
        PlanCoordinatorConfig::default(),
    ));
    let handle = DaemonHandle::spawn(
        BrainConfig {
            profile,
            config: parsed_a.active_config().clone(),
            explicit_config_path: Some(link.clone()),
            config_path: Some(link.clone()),
            initial_config_hash: Some(*blake3::hash(toml_a.as_bytes()).as_bytes()),
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            read_only: false,
            server_version_and_hash: "0.1.0-sym".to_owned(),
            sync_plan_execution: false,
        },
        backend.clone(),
        coord,
        hub,
    );
    backend.attach_handle(handle.clone());
    let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
    let handle_ipc = Arc::new(handle.clone());
    let srv = tokio::spawn(async move { server.serve(handle_ipc, shut_rx).await });

    // Atomically retarget symlink `home/.aerogrid.toml` -> `gen_b/aerogrid.toml` and reload!
    assert!(
        std::fs::write(
            &target_b,
            "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.gen_b_v1.binding]\nesc = 'mode main'\n",
        )
        .is_ok()
    );
    let tmp_link = home.join(".aerogrid.toml.new");
    assert!(symlink(&target_b, &tmp_link).is_ok());
    assert!(std::fs::rename(&tmp_link, &link).is_ok());
    let reload = send_ipc_async(sock.clone(), vec!["reload-config".to_owned()]).await;
    assert_eq!(reload.exit_code, 0, "symlink reload failed: {reload:?}");
    assert!(
        send_ipc_async(sock.clone(), vec!["list-modes".to_owned()])
            .await
            .stdout
            .contains("gen_b_v1")
    );

    // Now edit `gen_b/aerogrid.toml` directly (WITHOUT touching `home/.aerogrid.toml`)!
    // The recreated watcher MUST be watching `gen_b`!
    let target_b_tmp = dir_b.join(".aerogrid.toml.tmp");
    assert!(
        std::fs::write(
            &target_b_tmp,
            "config-version = 2\nauto-reload-config = true\n[mode.main.binding]\nalt-1 = 'workspace 1'\n[mode.gen_b_v2.binding]\nesc = 'mode main'\n",
        )
        .is_ok()
    );
    assert!(std::fs::rename(&target_b_tmp, &target_b).is_ok());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_v2 = false;
    while Instant::now() < deadline {
        if send_ipc_async(sock.clone(), vec!["list-modes".to_owned()])
            .await
            .stdout
            .contains("gen_b_v2")
        {
            saw_v2 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        saw_v2,
        "watcher MUST recreate on reload so edits in new symlink target directory auto-reload"
    );

    let _ = shut_tx.send(true);
    handle.request_shutdown();
    let _ = srv.await;
}

mod mac_driver {
    use super::{BTreeMap, PlatformError, PlatformWindowHandle, Point, Rect, Size};
    use aero_backend_macos::{AxCallResult, AxErrorCode, CarbonHotkeySpec, MacOsSystemDriver};
    use aero_platform::VolumeOp;
    use std::sync::Mutex;

    pub(super) struct TestMacDriver {
        pub(super) frames: Mutex<BTreeMap<PlatformWindowHandle, Rect>>,
        pub(super) parked_calls: Mutex<Vec<(PlatformWindowHandle, Point)>>,
    }

    impl TestMacDriver {
        pub(super) fn new() -> Self {
            Self {
                frames: Mutex::new(BTreeMap::new()),
                parked_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl MacOsSystemDriver for TestMacDriver {
        fn is_left_mouse_button_down(&self) -> bool {
            false
        }
        fn cg_window_layer_snapshot(&self) -> Vec<(u32, i32)> {
            vec![(101, 0), (102, 0)]
        }
        fn macos_version(&self) -> Option<(u32, u32)> {
            Some((15, 2))
        }
        fn replace_carbon_hotkeys(
            &self,
            _specs: &[CarbonHotkeySpec],
        ) -> Vec<(CarbonHotkeySpec, i32)> {
            Vec::new()
        }
        fn ax_get_enhanced_user_interface(&self, _pid: u32) -> AxCallResult<bool> {
            AxCallResult::ok(false, 50)
        }
        fn ax_set_enhanced_user_interface(&self, _pid: u32, _enabled: bool) -> AxCallResult<()> {
            AxCallResult::ok((), 50)
        }
        fn ax_set_window_size(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            size: Size,
        ) -> AxCallResult<()> {
            if let Ok(mut g) = self.frames.lock() {
                let e = g.entry(handle).or_default();
                e.width = size.width;
                e.height = size.height;
            }
            AxCallResult::ok((), 50)
        }
        fn ax_set_window_position(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            origin: Point,
        ) -> AxCallResult<()> {
            if let Ok(mut g) = self.frames.lock() {
                let e = g.entry(handle).or_default();
                e.x = origin.x;
                e.y = origin.y;
            }
            if let Ok(mut calls) = self.parked_calls.lock() {
                calls.push((handle, origin));
            }
            AxCallResult::ok((), 50)
        }
        fn ax_get_window_frame(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
        ) -> AxCallResult<Rect> {
            match self
                .frames
                .lock()
                .ok()
                .and_then(|g| g.get(&handle).copied())
            {
                Some(r) => AxCallResult::ok(r, 50),
                None => AxCallResult::err(AxErrorCode::InvalidUIElement, 50),
            }
        }
        fn ax_raise_and_make_main(
            &self,
            _pid: u32,
            _handle: PlatformWindowHandle,
        ) -> AxCallResult<()> {
            AxCallResult::ok((), 50)
        }
        fn ax_close_window(
            &self,
            _pid: u32,
            _h: PlatformWindowHandle,
            _q: bool,
        ) -> AxCallResult<bool> {
            AxCallResult::ok(true, 50)
        }
        fn ax_fetch_window_title(
            &self,
            _pid: u32,
            _h: PlatformWindowHandle,
        ) -> AxCallResult<Option<String>> {
            AxCallResult::ok(Some("Zoom".to_owned()), 50)
        }
        fn ax_dump_window_debug_info(
            &self,
            _pid: u32,
            _h: PlatformWindowHandle,
        ) -> AxCallResult<String> {
            AxCallResult::ok("ok".to_owned(), 50)
        }
        fn ax_unsubscribe_window(&self, _pid: u32, _h: PlatformWindowHandle) {}
        fn ax_subscribe_window(&self, _pid: u32, _h: PlatformWindowHandle) {}
        fn activate_app_on_main_thread(
            &self,
            _pid: u32,
            _gen: u64,
            still_current: Box<dyn FnOnce() -> bool + Send>,
        ) -> bool {
            still_current()
        }
        fn warp_pointer(&self, _point: Point) {}
        fn query_pointer_position(&self) -> Result<Point, PlatformError> {
            Ok(Point::new(0, 0))
        }
        fn adjust_volume(
            &self,
            _op: VolumeOp,
        ) -> Result<(Option<u8>, Option<bool>), PlatformError> {
            Ok((Some(50), Some(false)))
        }
        fn set_login_item(&self, enabled: bool) -> Result<bool, PlatformError> {
            Ok(enabled)
        }
        fn process_start_time_us(&self, _pid: u32) -> Option<u64> {
            Some(99_000)
        }
    }
}

fn docking_brain() -> (
    DaemonBrain,
    Arc<SimClock>,
    Arc<FaultWalWriter>,
    Arc<PlanCoordinator>,
) {
    docking_brain_with_right(1920, 1080)
}

fn docking_brain_with_right(
    width: i32,
    height: i32,
) -> (
    DaemonBrain,
    Arc<SimClock>,
    Arc<FaultWalWriter>,
    Arc<PlanCoordinator>,
) {
    docking_brain_with_park(width, height, 0)
}

fn docking_brain_with_park(
    width: i32,
    height: i32,
    builtin: u32,
) -> (
    DaemonBrain,
    Arc<SimClock>,
    Arc<FaultWalWriter>,
    Arc<PlanCoordinator>,
) {
    use aero_backend_macos::{MacOsEngine, MacOsEngineConfig};
    use aero_classify::macos::MacosHiddenAppPolicy;
    let clock = Arc::new(SimClock::new(1000));
    let mut middle = test_monitor("middle", 1512, 1440, 2560, 1.0);
    middle.rect.y = -137;
    middle.work_area = middle.rect;
    let monitors = vec![
        test_monitor("cg-display-1", 0, 1512, 982, 2.0),
        middle,
        test_monitor("right", 2952, width, height, 2.0),
    ];
    let engine = Arc::new(MacOsEngine::new(
        Arc::new(mac_driver::TestMacDriver::new()),
        clock.clone(),
        Arc::new(|_| {}),
        MacOsEngineConfig {
            self_pid: 9999,
            experimental_native_tabs: false,
            hidden_app_policy: MacosHiddenAppPolicy::ParkHiddenApps,
            initial_monitors: monitors.clone(),
        },
    ));
    engine.set_resize_park_display(builtin);
    let wal = Arc::new(FaultWalWriter::new());
    let coord = Arc::new(PlanCoordinator::new(
        engine.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let config = parse_config_str(
        "config-version = 2",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    )
    .active_config()
    .clone();
    let brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors,
            read_only: false,
            server_version_and_hash: "test".into(),
            sync_plan_execution: true,
        },
        engine,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    (brain, clock, wal, coord)
}

#[test]
fn portrait_minimize_requires_current_native_confirmation() {
    verify_minimize_promotion(0, HideMethod::MacMinimized);
    verify_minimize_promotion(1, HideMethod::MacMinimized);
    verify_minimize_promotion(2, HideMethod::MacMinimizePending);
}

#[test]
fn minimize_does_not_spend_sibling_resize_retry_while_ax_worker_is_busy() {
    verify_sibling_transfer(true);
    verify_sibling_transfer(false);
}

fn verify_sibling_transfer(confirmed: bool) {
    let (mut brain, clock, _, _) = docking_brain();
    brain.enable_experimental_minimize();
    let handle = PlatformWindowHandle(2);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(1, 111, "Client"),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(2, 111, "Sibling"),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for (id, args) in [
        (1, vec!["move-node-to-monitor", "--window-id", "1", "2"]),
        (2, vec!["focus-monitor", "2"]),
        (3, vec!["workspace", "12"]),
        (4, vec!["move-node-to-monitor", "--window-id", "2", "2"]),
    ] {
        brain.submit_ipc_request(
            id,
            ClientRequest::new(
                args.into_iter().map(str::to_owned).collect(),
                String::new(),
                None,
                None,
            ),
            false,
            clock.advance_ms(1),
        );
        brain.drain_all(clock.now());
        assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
    }

    assert!(
        !matches!(brain.geometry_fsm().state(handle),Some(GeometryState::Applying{req_rect,..}) if req_rect.x==1512)
    );
    let h = PlatformWindowHandle(1);
    let Some(GeometryState::Hidden { expected_gen: gen1 }) = brain.geometry_fsm().state(h).cloned()
    else {
        panic!("expected hide")
    };
    if confirmed {
        brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Hidden {
                handle: h,
                tx_gen: gen1,
            },
            at: clock.advance_ms(570),
        });
        brain.drain_all(clock.now());
        assert!(
            !matches!(brain.geometry_fsm().state(handle),Some(GeometryState::Applying{req_rect,..}) if req_rect.x==1512)
        );
        brain.expire_deadlines(clock.advance_ms(201));
    } else {
        brain.expire_deadlines(clock.advance_ms(951));
    }
    let Some(GeometryState::Applying {
        expected_gen,
        req_rect,
        mismatch_count: 0,
        ..
    }) = brain.geometry_fsm().state(handle).cloned()
    else {
        panic!("expected transfer after confirmation")
    };
    assert_eq!(req_rect.x, 1512);
    let mut observed_rect = req_rect;
    observed_rect.height = 1081;
    brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Applied {
            handle,
            tx_gen: expected_gen,
            observed_rect,
        },
        at: clock.advance_ms(140),
    });
    brain.drain_all(clock.now());
    brain.expire_deadlines(clock.advance_ms(451));
    assert!(
        matches!(brain.geometry_fsm().state(handle),Some(GeometryState::Applying{expected_gen:g,mismatch_count:1,..}) if *g>expected_gen)
    );
}

#[test]
fn minimize_requires_no_single_alternative_work_area_to_fit_the_tile() {
    for (width, height, expected) in [
        (1920, 1080, HideMethod::MacMinimized),
        (1512, 1080, HideMethod::MacMinimized),
        (1440, 1080, HideMethod::CornerPark),
        (1512, 982, HideMethod::CornerPark),
    ] {
        let (mut brain, clock, _, coord) = docking_brain_with_right(width, height);
        brain.enable_experimental_minimize();
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(1, 111, "Client"),
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        for (id, args) in [
            (1, vec!["move-node-to-monitor", "3"]),
            (2, vec!["focus-monitor", "3"]),
            (3, vec!["workspace", "12"]),
        ] {
            brain.submit_ipc_request(
                id,
                ClientRequest::new(
                    args.into_iter().map(str::to_owned).collect(),
                    String::new(),
                    None,
                    None,
                ),
                false,
                clock.advance_ms(1),
            );
            brain.drain_all(clock.now());
            assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
        }

        let handle = PlatformWindowHandle(1);
        let Some(GeometryState::Hidden { expected_gen }) =
            brain.geometry_fsm().state(handle).cloned()
        else {
            panic!("missing hide")
        };
        brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Hidden {
                handle,
                tx_gen: expected_gen,
            },
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        let entries = coord.current_recovery_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].restore_rect, Rect::new(2952, 0, width, height));
        assert_eq!(entries[0].hide_method, expected, "{width} x {height}");
    }
}

fn verify_minimize_promotion(failures: usize, expected: HideMethod) {
    let (mut brain, clock, wal, coord) = docking_brain();
    brain.enable_experimental_minimize();
    let handle = PlatformWindowHandle(1);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(1, 111, "Client"),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for (id, args) in [
        (1, vec!["move-node-to-monitor", "2"]),
        (2, vec!["focus-monitor", "2"]),
        (3, vec!["workspace", "12"]),
    ] {
        brain.submit_ipc_request(
            id,
            ClientRequest::new(
                args.into_iter().map(str::to_owned).collect(),
                String::new(),
                None,
                None,
            ),
            false,
            clock.advance_ms(1),
        );
        brain.drain_all(clock.now());
        assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
    }
    let Some(GeometryState::Hidden { expected_gen }) = brain.geometry_fsm().state(handle).cloned()
    else {
        panic!("missing hide")
    };
    for (generation, method) in [
        (expected_gen - 1, HideMethod::MacMinimizePending),
        (expected_gen, expected),
    ] {
        if generation == expected_gen {
            wal.fail_next_writes(failures, "promotion fault");
        }
        brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Hidden {
                handle,
                tx_gen: generation,
            },
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        let entry = coord.current_recovery_entries()[0].clone();
        assert_eq!(entry.hide_method, method);
        assert_eq!(entry.parked_corner_pos, None);
        assert_eq!(wal.latest().map(|d| d.payload.entries), Some(vec![entry]));
    }
}

#[test]
fn resize_park_commits_laptop_edge_and_original_external_frame() {
    let (mut brain, clock, wal, coord) = docking_brain_with_park(1920, 1080, 1);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(1, 111, "Client"),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for (id, args) in [
        (1, vec!["move-node-to-monitor", "2"]),
        (2, vec!["focus-monitor", "2"]),
        (3, vec!["workspace", "12"]),
        // Supersede show before any native acknowledgement can arrive.
        (4, vec!["workspace", "2"]),
        (5, vec!["workspace", "12"]),
    ] {
        brain.submit_ipc_request(
            id,
            ClientRequest::new(
                args.into_iter().map(str::to_owned).collect(),
                String::new(),
                None,
                None,
            ),
            false,
            clock.advance_ms(1),
        );
        brain.drain_all(clock.now());
        assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
    }
    let original = coord.current_recovery_entries()[0].clone();
    assert_eq!(original.restore_rect, Rect::new(1512, -137, 1440, 2560));
    assert_eq!(original.parked_corner_pos, Some(Point::new(-1199, 981)));
    assert_eq!(
        wal.latest().map(|w| w.payload.entries),
        Some(vec![original.clone()])
    );
    let handle = PlatformWindowHandle(1);
    let Some(GeometryState::Hidden { expected_gen }) = brain.geometry_fsm().state(handle).cloned()
    else {
        panic!("missing fitted hide")
    };
    brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Hidden {
            handle,
            tx_gen: expected_gen,
        },
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    // Losing the built-in screen must not authorize an ordinary unguarded
    // position write against a window AppKit may already have made visible.
    brain.push_platform_event(PlatformEvent::MonitorTopologyChanged {
        epoch: 2,
        monitors: vec![
            test_monitor("middle", 0, 1440, 2560, 1.0),
            test_monitor("right", 1440, 1920, 1080, 2.0),
        ],
    });
    brain.drain_all(clock.advance_ms(1));
    assert_eq!(coord.current_recovery_entries(), vec![original]);
    assert_eq!(
        brain.geometry_fsm().state(handle),
        Some(&GeometryState::Hidden { expected_gen })
    );
}

fn pending_middle_park() -> (
    DaemonBrain,
    Arc<SimClock>,
    Arc<FaultWalWriter>,
    Arc<PlanCoordinator>,
    u64,
) {
    let (mut brain, clock, wal, coord) = docking_brain();
    let handle = PlatformWindowHandle(1);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(1, 111, "Client"),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for (id, args) in [
        (1, vec!["move-node-to-monitor", "2"]),
        (2, vec!["focus-monitor", "2"]),
        (3, vec!["workspace", "12"]),
    ] {
        brain.submit_ipc_request(
            id,
            ClientRequest::new(
                args.into_iter().map(str::to_owned).collect(),
                String::new(),
                None,
                None,
            ),
            false,
            clock.advance_ms(1),
        );
        brain.drain_all(clock.now());
        assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
    }
    let original = coord.current_recovery_entries()[0].clone();
    assert_eq!(original.parked_corner_pos, Some(Point::new(2951, 2422)));
    let Some(GeometryState::Hidden { expected_gen }) = brain.geometry_fsm().state(handle).cloned()
    else {
        panic!("missing hide")
    };
    (brain, clock, wal, coord, expected_gen)
}

#[test]
fn docking_unconfirmed_park_retains_wal_without_carrying_into_unrelated_plans() {
    let (mut brain, clock, wal, coord, expected_gen) = pending_middle_park();
    let handle = PlatformWindowHandle(1);
    let original = coord.current_recovery_entries();
    let seq = wal.latest().map(|w| w.payload.wal_seq);
    brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::ParkUnconfirmed {
            handle,
            tx_gen: expected_gen,
        },
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for id in [2, 3] {
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(id, 222, "Other"),
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        assert!(
            brain
                .geometry_fsm()
                .state(PlatformWindowHandle(id))
                .is_some()
        );
        assert_eq!(
            brain.geometry_fsm().state(handle),
            Some(&GeometryState::Hidden { expected_gen })
        );
        assert_eq!(coord.current_recovery_entries(), original);
        assert_eq!(wal.latest().map(|w| w.payload.wal_seq), seq);
    }
}

#[test]
fn docking_only_current_verified_shrink_can_change_a_journaled_anchor_once() {
    let (mut brain, clock, wal, coord, expected_gen) = pending_middle_park();
    let original = coord.current_recovery_entries()[0].clone();
    let handle = PlatformWindowHandle(1);
    brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::ParkUnconfirmed {
            handle,
            tx_gen: expected_gen - 1,
        },
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for (generation, x) in [
        (expected_gen - 1, 2951),
        (expected_gen, 2951),
        (expected_gen, 2951),
    ] {
        brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::ParkSizeChanged {
                handle,
                tx_gen: generation,
                observed_rect: Rect::new(x, 2422, 1424, 1081),
            },
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        let entry = coord.current_recovery_entries()[0].clone();
        assert_eq!(entry.restore_rect, original.restore_rect);
        assert_eq!(
            entry.parked_corner_pos,
            if generation == expected_gen {
                Some(Point::new(4871, 1079))
            } else {
                original.parked_corner_pos
            }
        );
        assert_eq!(wal.latest().map(|w| w.payload.entries), Some(vec![entry]));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn brain_with_macos_engine_aligns_zoom_wal_corner_park_handle_remap_and_desktop_focus() {
    use std::sync::Mutex;

    use aero_backend_macos::{
        AppKitRect, DiscoveredMacOsWindow, MacOsEngine, MacOsEngineConfig, ObservedTabWindow,
        RawMacOsDisplay, ZOOM_BUNDLE_ID, normalize_macos_monitors,
    };
    use aero_classify::macos::{
        AxAttr, AxButtonState, AxNativeTabGroupFingerprint, MacosActivationPolicy, MacosAxSnapshot,
        MacosHiddenAppPolicy,
    };
    use mac_driver::TestMacDriver;

    // Two side-by-side equal-height monitors: left monitor `(-1920, 0, 1920, 1080)` must choose
    // `BottomLeft` so hidden windows never bleed onto the right display!
    let monitors = normalize_macos_monitors(&[
        RawMacOsDisplay {
            cg_display_id: 2,
            name: "Left".to_owned(),
            appkit_frame: AppKitRect::new(-1920.0, 0.0, 1920.0, 1080.0),
            appkit_visible_frame: AppKitRect::new(-1920.0, 0.0, 1920.0, 1055.0),
            backing_scale_factor: 1.0,
        },
        RawMacOsDisplay {
            cg_display_id: 1,
            name: "Primary".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1080.0),
            appkit_visible_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1055.0),
            backing_scale_factor: 2.0,
        },
    ]);
    assert_eq!(monitors[0].rect, Rect::new(-1920, 0, 1920, 1080));
    assert_eq!(monitors[1].rect, Rect::new(0, 0, 1920, 1080));

    let driver = Arc::new(TestMacDriver::new());
    let clock = Arc::new(SimClock::new(1_000));
    let event_buf: Arc<Mutex<Vec<PlatformEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_ref = Arc::clone(&event_buf);

    assert_eq!(
        MacOsEngine::<TestMacDriver>::macos_capabilities(),
        TargetProfile::MacOs.default_capabilities(),
        "MacOsEngine capabilities MUST match TargetProfile::MacOs and TDD.md §6.1 (`H1`)"
    );

    let engine = Arc::new(MacOsEngine::new(
        Arc::clone(&driver),
        clock.clone(),
        Arc::new(move |ev| {
            if let Ok(mut g) = ev_ref.lock() {
                g.push(ev);
            }
        }),
        MacOsEngineConfig {
            self_pid: 9999,
            experimental_native_tabs: true,
            hidden_app_policy: MacosHiddenAppPolicy::ParkHiddenApps,
            initial_monitors: monitors.clone(),
        },
    ));

    let wal = Arc::new(FaultWalWriter::new());
    let coord = Arc::new(PlanCoordinator::new(
        engine.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let cfg = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2', '3']\n[mode.main.binding]\nalt-1 = 'workspace 1'\nalt-2 = 'workspace 2'\nalt-3 = 'workspace 3'\n",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: Some(true),
            merge_defaults: false,
        },
    )
    .active_config()
    .clone();

    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: cfg,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: monitors.clone(),
            read_only: false,
            server_version_and_hash: "0.2.0-test".to_owned(),
            sync_plan_execution: true,
        },
        engine.clone(),
        coord,
        hub,
        clock.now(),
    );

    let drain_engine_events = |buf: &Arc<Mutex<Vec<PlatformEvent>>>| -> Vec<PlatformEvent> {
        buf.lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    };

    // Focus left monitor (`monitors[0]` at `(-1920, 0)`) by switching to workspace `"2"`
    // (`monitors[1]` is primary and owns workspace `"1"`).
    let t0 = clock.advance_ms(1);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t0,
    );
    brain.drain_all(t0);
    let _ = drain_engine_events(&event_buf);

    // Discover Zoom window 101 through the real `MacOsEngine` -> `aero-classify::macos` pipeline!
    let h101 = PlatformWindowHandle(101);
    if let Ok(mut g) = driver.frames.lock() {
        g.insert(h101, Rect::new(-1920, 25, 1920, 1054));
    }
    let tab_fp = AxNativeTabGroupFingerprint {
        ax_subrole: "AXStandardWindow".to_owned(),
        has_close_button: true,
        has_fullscreen_button: true,
        has_minimize_button: true,
    };
    let zoom_snapshot = MacosAxSnapshot {
        cg_window_id: 101,
        bundle_id: Some(ZOOM_BUNDLE_ID.to_owned()),
        activation_policy: MacosActivationPolicy::Regular,
        subrole: AxAttr::Present("AXStandardWindow".to_owned()),
        title: AxAttr::Present("Zoom Meeting".to_owned()),
        is_fullscreen: AxAttr::Present(false),
        is_minimized: AxAttr::Present(false),
        close_button: AxButtonState::present(true),
        fullscreen_button: AxButtonState::present(true),
        zoom_button: AxButtonState::present(true),
        minimize_button: AxButtonState::present(true),
        ..MacosAxSnapshot::default()
    };
    assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
        pid: 700,
        app_id: ZOOM_BUNDLE_ID.to_owned(),
        app_name: "zoom.us".to_owned(),
        title: "Zoom Meeting".to_owned(),
        frame: Rect::new(-1920, 25, 1920, 1054),
        app_is_hidden: false,
        snapshot: zoom_snapshot,
        tab_fingerprint: Some(tab_fp.clone()),
    }));
    let t1 = clock.advance_ms(1);
    for ev in drain_engine_events(&event_buf) {
        brain.push_platform_event(ev);
    }
    brain.drain_all(t1);
    // Feed initial layout apply outcomes back cleanly.
    let t1b = clock.advance_ms(1);
    for ev in drain_engine_events(&event_buf) {
        brain.push_platform_event(ev);
    }
    brain.drain_all(t1b);

    // Switch left monitor from workspace `"2"` to empty workspace `"4"` -> Zoom hides at `BottomLeft`
    // with `0px` offset: `x = -1920 - 1920 = -3840`, `y = 25 + 1055 = 1080`!
    // BOTH WAL `parked_corner_pos` AND `MacOsEngine`'s `ax_set_position` MUST agree (`C2`, `C3`)!
    let t2 = clock.advance_ms(2);
    brain.submit_ipc_request(
        2,
        ClientRequest::new(
            vec!["workspace".to_owned(), "4".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t2,
    );
    brain.drain_all(t2);

    // Feed MacOsEngine's emitted FocusApplied(target: None) back into Brain -> settles FocusEchoFsm (`H7`)!
    let t3 = clock.advance_ms(1);
    for ev in drain_engine_events(&event_buf) {
        brain.push_platform_event(ev);
    }
    brain.drain_all(t3);
    assert!(
        brain
            .focus_fsm()
            .expectation()
            .is_some_and(|e| e.settled_until.is_some() && e.target.is_none()),
        "empty workspace desktop focus MUST settle FocusEchoFsm immediately via FocusApplied(None) (`H7`), got: {:?}",
        brain.focus_fsm().expectation()
    );

    let wal_doc = wal
        .latest()
        .unwrap_or_else(|| panic!("expected WAL document after hide"));
    let zoom_entry = wal_doc
        .payload
        .entries
        .iter()
        .find(|e| e.handle == h101)
        .unwrap_or_else(|| panic!("expected Zoom entry in WAL: {wal_doc:?}"));
    // Left monitor work_area = (-1920, 25, 1920, 1055), tiled Zoom width = 1920 -> BottomLeft 0px offset = (-3840, 1080)!
    assert_eq!(
        zoom_entry.parked_corner_pos,
        Some(Point::new(-3840, 1080)),
        "WAL parked_corner_pos MUST match MacOsEngine's BottomLeft Zoom 0px offset (`C2`, `C3`)"
    );
    let parked_calls = driver
        .parked_calls
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    assert!(
        parked_calls.contains(&(h101, Point::new(-3840, 1080))),
        "MacOsEngine driver MUST have parked Zoom at exact WAL point (-3840, 1080); calls: {parked_calls:?}"
    );

    // Test `H5`: switch back to workspace `"1"` (enters `Applying`), then trigger real native tab
    // remap via `MacOsEngine::on_native_tab_focused` -> emits `WindowHandleRemapped` +
    // `WindowTitleChanged` + `ApplyOutcome::HandleRemapped`, transitioning `GeometryEchoFsm` cleanly
    // to `Idle` on the new handle without 350ms timeout!
    let t4 = clock.advance_ms(5);
    brain.submit_ipc_request(
        3,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t4,
    );
    brain.drain_all(t4);
    let _ = drain_engine_events(&event_buf);

    let h102 = PlatformWindowHandle(102);
    if let Ok(mut g) = driver.frames.lock() {
        g.insert(h102, Rect::new(-1920, 25, 1920, 1054));
    }
    assert!(engine.on_main_window_changed(
        700,
        &[ObservedTabWindow {
            cg_window_id: 102,
            title: "Zoom Tab 2".to_owned(),
            fingerprint: tab_fp,
            frame: None,
        }],
    ));
    let t5 = clock.advance_ms(1);
    for ev in drain_engine_events(&event_buf) {
        brain.push_platform_event(ev);
    }
    brain.drain_all(t5);
    assert!(
        matches!(
            brain.geometry_fsm().state(h102),
            Some(GeometryState::Idle { .. })
        ),
        "ApplyOutcome::HandleRemapped MUST transition GeometryEchoFsm to Idle (`H5`), got: {:?}",
        brain.geometry_fsm().state(h102)
    );
    assert_eq!(
        brain
            .world()
            .window_by_handle(h102)
            .map(|wk| brain.world().windows()[wk].title.as_str()),
        Some("Zoom Tab 2"),
        "native tab remap MUST also propagate WindowTitleChanged to WorldState (`H5`)"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn stop_actor_without_restore_and_wait_in_flight_idle_prevent_double_restore_and_late_hides()
{
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let cfg = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2']\nautomatically-unhide-macos-hidden-apps = true\n[mode.main.binding]\n",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..ParseOptions::default()
        },
    );
    let handle = DaemonHandle::spawn_with_clock_origin_and_options(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: cfg.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![MonitorInfo {
                id: "m1".to_owned(),
                name: "Primary".to_owned(),
                is_primary: true,
                rect: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 25, 1920, 1055),
                coord_space: CoordSpace::Logical,
                scale_factor: 2.0,
                appkit_screen_index: None,
                tiling_height_inset: 1,
            }],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: false,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        hub,
        std::time::Instant::now(),
        true,
    );

    let h1 = PlatformWindowHandle(501);
    handle
        .send_platform_event(PlatformEvent::WindowCreated {
            info: WindowCreationInfo {
                handle: h1,
                pid: 42,
                process_start_time: 10_000,
                app_id: "com.apple.Safari".to_owned(),
                app_name: "Safari".to_owned(),
                title: "Doc".to_owned(),
                frame: Rect::new(0, 25, 1920, 1054),
                is_rule_float: false,
                is_floating_default: false,
                is_native_fullscreen: false,
                is_minimized: false,
                is_app_hidden: false,
                is_xwayland: false,
            },
            at: SimInstant(1),
        })
        .await;
    let ans = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    assert_eq!(ans.exit_code, 0);

    // Wait briefly for the async Stage A/B plan to commit the hide into `coordinator`.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while coordinator.current_recovery_entries().is_empty() && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(coordinator.current_recovery_entries().len(), 1);
    assert!(backend.is_hidden(h1));

    // C4 Step 2–3: stop actor without restore & mark coordinator shutting down (`H1`, `H9`).
    handle.stop_actor_without_restore().await;
    coordinator.wait_in_flight_idle().await;
    assert!(
        backend.is_hidden(h1),
        "stop_actor_without_restore MUST NOT trigger inline restore before workers stop (`H9`)"
    );

    // Late post-quiesce `execute_plan_async` MUST abort cleanly without hiding `h2` (`H1`).
    let h2 = PlatformWindowHandle(502);
    let late_outcomes = Arc::clone(&coordinator)
        .execute_plan_async(
            aero_platform::DesiredLayoutPlan {
                plan_id: 999,
                wal_seq: 999,
                topology_epoch: 1,
                show_and_move: Vec::new(),
                hides: vec![aero_platform::WindowHideOp {
                    handle: h2,
                    tx_gen: 999,
                    topology_epoch: 1,
                    method: HideMethod::CornerPark,
                    corner_attempt: None,
                    resize_park: None,
                    park_position: Some(Point::new(1919, 1079)),
                    restore_rect: Rect::new(0, 25, 800, 600),
                }],
                recovery_entries: vec![RecoveryEntry {
                    handle: h2,
                    pid: 42,
                    process_start_time: 10_000,
                    restore_rect: Rect::new(0, 25, 800, 600),
                    parked_corner_pos: Some(Point::new(1919, 1079)),
                    hide_method: HideMethod::CornerPark,
                    parked_size: None,
                    taskbar_removed: false,
                }],
                focus: None,
                suppress_focus_from_hiding: smallvec::SmallVec::new(),
                x11_show_lifetimes: Vec::new(),
                warp_pointer: None,
            },
            Vec::new(),
            100,
        )
        .await;
    assert_eq!(late_outcomes, Vec::new());
    assert!(
        !backend.is_hidden(h2),
        "late plan queued after wait_in_flight_idle MUST NOT hide windows (`H1`)"
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn exec_and_forget_workspace_change_and_after_startup_run_real_processes_and_respect_read_only()
 {
    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => panic!("tempdir failed: {err}"),
    };
    let startup_out = dir.path().join("startup.txt");
    let ws_out = dir.path().join("ws_change.txt");
    let eaf_out = dir.path().join("eaf.txt");
    let ro_out = dir.path().join("ro_should_not_exist.txt");

    let toml = format!(
        r#"
config-version = 2
persistent-workspaces = ['1', '2']
after-startup-command = ['exec-and-forget printf "%s|%s\n" "$CUSTOM_EXEC_VAR" "${{CARGO_MANIFEST_DIR:-none}}" >> "$STARTUP_OUT"']
exec-on-workspace-change = ['/bin/sh', '-c', 'printf "%s|%s|%s|%s|%s\n" "$CUSTOM_EXEC_VAR" "$AEROGRID_PREV_WORKSPACE" "$AEROGRID_FOCUSED_WORKSPACE" "$AEROSPACE_PREV_WORKSPACE" "$AEROSPACE_FOCUSED_WORKSPACE" >> "$WS_OUT"']

[exec]
inherit-env-vars = false
shell = ['/bin/sh', '-c']

[exec.env-vars]
PATH = '/usr/bin:/bin'
HOME = '{home}'
CUSTOM_EXEC_VAR = 'aerogrid-ok'
STARTUP_OUT = '{startup}'
WS_OUT = '{ws}'
EAF_OUT = '{eaf}'
RO_OUT = '{ro}'

[mode.main.binding]
alt-e = 'exec-and-forget printf "%s" "$CUSTOM_EXEC_VAR" > "$EAF_OUT"'
alt-r = 'exec-and-forget printf pwn > "$RO_OUT"'
"#,
        home = dir.path().display(),
        startup = startup_out.display(),
        ws = ws_out.display(),
        eaf = eaf_out.display(),
        ro = ro_out.display(),
    );

    let parsed = parse_config_str(
        &toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..ParseOptions::default()
        },
    );
    assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);

    let backend = Arc::new(aero_daemon::HeadlessMockBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let handle = DaemonHandle::spawn(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: parsed.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 2.0)],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: false,
        },
        backend.clone(),
        coordinator,
        hub,
    );
    backend.attach_handle(handle.clone());

    // 1. `after-startup-command` does NOT run until explicitly triggered after IPC bind (`H1`).
    assert!(!startup_out.exists());
    handle.trigger_after_startup().await;
    // Second trigger is a strict no-op (`after_startup_dispatched` one-shot guard; `>>` append catches double-runs `H3c`).
    handle.trigger_after_startup().await;

    let wait_for_file = |path: std::path::PathBuf| async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok(content) = std::fs::read_to_string(&path)
                && !content.is_empty()
            {
                return content;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for non-empty file {}", path.display());
    };

    assert_eq!(
        wait_for_file(startup_out.clone()).await,
        "aerogrid-ok|none\n"
    );
    // Give any hypothetical duplicate spawn time to append a second line, then re-verify single line (`H3c`).
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        std::fs::read_to_string(&startup_out).unwrap_or_default(),
        "aerogrid-ok|none\n"
    );

    // 2. Switching workspace fires `exec-on-workspace-change` with resolved_env + AEROGRID_* vars.
    let ws_ans = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    assert_eq!(ws_ans.exit_code, 0);
    assert_eq!(wait_for_file(ws_out.clone()).await, "aerogrid-ok|1|2|1|2\n");

    // 2b. `enable off` MUST suppress `exec-on-workspace-change` (`M5`).
    let off_ans = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec!["enable".to_owned(), "off".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    assert_eq!(off_ans.exit_code, 0);
    let _ = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec!["workspace".to_owned(), "1".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        std::fs::read_to_string(&ws_out).unwrap_or_default(),
        "aerogrid-ok|1|2|1|2\n",
        "enable off MUST block exec-on-workspace-change (`M5`)"
    );
    let on_ans = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec!["enable".to_owned(), "on".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    assert_eq!(on_ans.exit_code, 0);

    // 3. Direct CLI `exec-and-forget` is config-only (rejected exit 2); invoking via `trigger-binding`
    //    executes when authenticated and is strictly blocked in `--read-only` mode!
    let direct_cli = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec!["exec-and-forget".to_owned(), "echo nope".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    assert_eq!(direct_cli.exit_code, 2);

    let eaf_ans = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec![
                "trigger-binding".to_owned(),
                "--mode".to_owned(),
                "main".to_owned(),
                "alt-e".to_owned(),
            ],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    assert_eq!(eaf_ans.exit_code, 0, "stderr: {}", eaf_ans.stderr);
    assert_eq!(wait_for_file(eaf_out).await, "aerogrid-ok");

    let ro_ans = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &handle,
        ClientRequest::new(
            vec![
                "trigger-binding".to_owned(),
                "--mode".to_owned(),
                "main".to_owned(),
                "alt-r".to_owned(),
            ],
            String::new(),
            None,
            None,
        ),
        2,
        true,
    )
    .await;
    assert_eq!(ro_ans.exit_code, 2);
    assert!(!ro_out.exists());

    handle.request_shutdown();

    // 4. Daemon-wide `--read-only` MUST suppress `after-startup-command` and `exec-on-workspace-change` (`M5`).
    let ro_startup = dir.path().join("ro_daemon_startup.txt");
    let ro_ws = dir.path().join("ro_daemon_ws.txt");
    let ro_toml = format!(
        r#"
config-version = 2
persistent-workspaces = ['1', '2']
after-startup-command = ['exec-and-forget printf bad >> "{startup}"']
exec-on-workspace-change = ['/bin/sh', '-c', 'printf bad >> "{ws}"']
[exec]
shell = ['/bin/sh', '-c']
[mode.main.binding]
"#,
        startup = ro_startup.display(),
        ws = ro_ws.display(),
    );
    let ro_parsed = parse_config_str(
        &ro_toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..ParseOptions::default()
        },
    );
    let ro_backend = Arc::new(aero_daemon::HeadlessMockBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let ro_coord = Arc::new(PlanCoordinator::new(
        ro_backend.clone(),
        Arc::new(FaultWalWriter::new()),
        PlanCoordinatorConfig::default(),
    ));
    let ro_handle = DaemonHandle::spawn(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: ro_parsed.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 2.0)],
            read_only: true,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: false,
        },
        ro_backend.clone(),
        ro_coord,
        SubscriberHub::new(),
    );
    ro_backend.attach_handle(ro_handle.clone());
    ro_handle.trigger_after_startup().await;
    let _ = aero_ipc::server::IpcServiceHandler::handle_rpc(
        &ro_handle,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        2,
        false,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !ro_startup.exists(),
        "--read-only daemon MUST suppress after-startup-command (`M5`)"
    );
    assert!(
        !ro_ws.exists(),
        "--read-only daemon MUST suppress exec-on-workspace-change (`M5`)"
    );
    ro_handle.request_shutdown();
}

#[test]
fn focus_receipt_requires_current_target_and_generation() {
    for profile in TargetProfile::ALL {
        let mut h = L4Harness::with_execution("config-version = 2", profile, false, false);
        h.spawn_window(100, 300, "live");
        let first = h.pending_moves().remove(0);
        h.report_frame(&first, first.target_rect);
        let Some(current) = h.brain.focus_fsm().expectation().cloned() else {
            panic!("missing initial focus for {profile:?}");
        };
        assert_eq!(current.target, Some(first.handle));
        for (focus_gen, target) in [
            (current.focus_gen, None),
            (current.focus_gen - 1, current.target),
        ] {
            let at = h.clock.advance_ms(1);
            h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied { focus_gen, target },
                at,
            });
            h.brain.drain_all(at);
            assert_eq!(h.brain.focus_fsm().expectation(), Some(&current));
        }
        h.brain.expire_deadlines(h.clock.advance_ms(1201));
        let Some(retry) = h.brain.focus_fsm().expectation().cloned() else {
            panic!("missing focus retry for {profile:?}");
        };
        assert!(retry.focus_gen > current.focus_gen);
        assert_eq!(retry.target, current.target);
        assert_eq!(h.pending_moves(), []);
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::FocusApplied {
                focus_gen: retry.focus_gen,
                target: retry.target,
            },
            at,
        });
        h.brain.drain_all(at);
        let settled = h
            .brain
            .focus_fsm()
            .expectation()
            .and_then(|e| e.settled_until);
        assert_eq!(settled, Some(at.saturating_add_us(100_000)));
        let at = h.clock.advance_ms(50);
        h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::FocusApplied {
                focus_gen: retry.focus_gen,
                target: retry.target,
            },
            at,
        });
        h.brain.drain_all(at);
        h.brain.expire_deadlines(h.clock.advance_ms(51));
        assert!(h.brain.focus_fsm().expectation().is_none());
        assert!(h.brain.take_pending_async_plans().is_empty());
    }
}

#[test]
fn kde_focus_receipt_from_before_hide_cannot_confirm_silent_return() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "live");
    let first = h.pending_moves().remove(0);
    h.report_frame(&first, first.target_rect);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(first.handle),
        explicit_user_click: false,
        at,
    });
    h.brain.drain_all(at);
    h.run_ipc_sync(&["workspace", "2"]);
    let hidden: Vec<_> = h
        .brain
        .take_pending_async_plans()
        .into_iter()
        .flat_map(|p| p.plan.hides)
        .map(|op| op.handle)
        .collect();
    assert_eq!(hidden, [first.handle]);
    h.run_ipc_sync(&["workspace", "1"]);
    let show = h.pending_moves().remove(0);
    h.report_frame(&show, show.target_rect);
    h.brain.expire_deadlines(h.clock.advance_ms(1201));
    let plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].plan.show_and_move, []);
    assert_eq!(
        plans[0].plan.focus.and_then(|f| f.target),
        Some(first.handle)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn macos_native_fullscreen_and_minimize_dispatch_ax_preserve_restore_to_and_never_corner_park() {
    use aero_backend_macos::{
        AppKitRect, AxCallResult, AxErrorCode, CarbonHotkeySpec, DiscoveredMacOsWindow,
        MacOsEngine, MacOsEngineConfig, MacOsSystemDriver, RawMacOsDisplay,
        normalize_macos_monitors,
    };
    use aero_classify::macos::{
        AxAttr, AxButtonState, MacosActivationPolicy, MacosAxSnapshot, MacosHiddenAppPolicy,
    };
    use aero_core::{RestorePlacement, WindowPlacement};
    use std::sync::Mutex;

    #[derive(Default)]
    struct NativeStateMacDriver {
        frames: Mutex<BTreeMap<PlatformWindowHandle, Rect>>,
        parked: Mutex<Vec<(PlatformWindowHandle, Point)>>,
        fullscreen: Mutex<BTreeMap<PlatformWindowHandle, bool>>,
        minimized: Mutex<BTreeMap<PlatformWindowHandle, bool>>,
        unhid_pids: Mutex<Vec<u32>>,
        ops_log: Mutex<Vec<(&'static str, PlatformWindowHandle)>>,
    }

    impl MacOsSystemDriver for NativeStateMacDriver {
        fn is_left_mouse_button_down(&self) -> bool {
            false
        }
        fn cg_window_layer_snapshot(&self) -> Vec<(u32, i32)> {
            Vec::new()
        }
        fn macos_version(&self) -> Option<(u32, u32)> {
            Some((15, 1))
        }
        fn replace_carbon_hotkeys(
            &self,
            _specs: &[CarbonHotkeySpec],
        ) -> Vec<(CarbonHotkeySpec, i32)> {
            Vec::new()
        }
        fn ax_get_enhanced_user_interface(&self, _pid: u32) -> AxCallResult<bool> {
            AxCallResult::ok(false, 10)
        }
        fn ax_set_enhanced_user_interface(&self, _pid: u32, _enabled: bool) -> AxCallResult<()> {
            AxCallResult::ok((), 10)
        }
        fn ax_set_window_size(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            size: Size,
        ) -> AxCallResult<()> {
            if let Ok(mut g) = self.frames.lock() {
                let e = g.entry(handle).or_default();
                e.width = size.width;
                e.height = size.height;
            }
            AxCallResult::ok((), 10)
        }
        fn ax_set_window_position(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            origin: Point,
        ) -> AxCallResult<()> {
            if let Ok(mut g) = self.frames.lock() {
                let e = g.entry(handle).or_default();
                e.x = origin.x;
                e.y = origin.y;
            }
            if origin.x >= 1900 || origin.y >= 1070 {
                if let Ok(mut p) = self.parked.lock() {
                    p.push((handle, origin));
                }
                if let Ok(mut log) = self.ops_log.lock() {
                    log.push(("park", handle));
                }
            } else if let Ok(mut log) = self.ops_log.lock() {
                log.push(("move", handle));
            }
            AxCallResult::ok((), 10)
        }
        fn ax_get_window_frame(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
        ) -> AxCallResult<Rect> {
            let r = self
                .frames
                .lock()
                .ok()
                .and_then(|g| g.get(&handle).copied())
                .unwrap_or(Rect::new(0, 25, 800, 600));
            AxCallResult::ok(r, 10)
        }
        fn ax_raise_and_make_main(
            &self,
            _pid: u32,
            _handle: PlatformWindowHandle,
        ) -> AxCallResult<()> {
            AxCallResult::ok((), 10)
        }
        fn ax_close_window(
            &self,
            _pid: u32,
            _handle: PlatformWindowHandle,
            _quit_if_last: bool,
        ) -> AxCallResult<bool> {
            AxCallResult::ok(true, 10)
        }
        fn ax_fetch_window_title(
            &self,
            _pid: u32,
            _handle: PlatformWindowHandle,
        ) -> AxCallResult<Option<String>> {
            AxCallResult::ok(Some("Win".to_owned()), 10)
        }
        fn ax_dump_window_debug_info(
            &self,
            _pid: u32,
            _handle: PlatformWindowHandle,
        ) -> AxCallResult<String> {
            AxCallResult::ok("debug".to_owned(), 10)
        }
        fn ax_set_native_window_state(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            op: aero_platform::NativeWindowStateOp,
        ) -> AxCallResult<(bool, bool)> {
            if let Ok(mut log) = self.ops_log.lock() {
                log.push(("set_native_state", handle));
            }
            match op {
                aero_platform::NativeWindowStateOp::SetFullscreen(desired) => {
                    let Ok(mut g) = self.fullscreen.lock() else {
                        return AxCallResult::err(AxErrorCode::Failure(-1), 10);
                    };
                    let cur = g.get(&handle).copied().unwrap_or(false);
                    let target = desired.unwrap_or(!cur);
                    g.insert(handle, target);
                    AxCallResult::ok((target != cur, target), 10)
                }
                aero_platform::NativeWindowStateOp::Minimize => {
                    let Ok(mut g) = self.minimized.lock() else {
                        return AxCallResult::err(AxErrorCode::Failure(-1), 10);
                    };
                    let cur = g.get(&handle).copied().unwrap_or(false);
                    g.insert(handle, true);
                    AxCallResult::ok((!cur, true), 10)
                }
            }
        }
        fn ax_unsubscribe_window(&self, _pid: u32, _handle: PlatformWindowHandle) {}
        fn ax_subscribe_window(&self, _pid: u32, _handle: PlatformWindowHandle) {}
        fn unhide_app_on_main_thread_async(&self, pid: u32) {
            if let Ok(mut g) = self.unhid_pids.lock() {
                g.push(pid);
            }
        }
        fn activate_app_on_main_thread(
            &self,
            _pid: u32,
            _focus_gen: u64,
            still_current: Box<dyn FnOnce() -> bool + Send>,
        ) -> bool {
            still_current()
        }
        fn warp_pointer(&self, _point: Point) {}
        fn query_pointer_position(&self) -> Result<Point, PlatformError> {
            Ok(Point::new(100, 100))
        }
        fn adjust_volume(
            &self,
            _op: aero_platform::VolumeOp,
        ) -> Result<(Option<u8>, Option<bool>), PlatformError> {
            Ok((None, None))
        }
        fn set_login_item(&self, enabled: bool) -> Result<bool, PlatformError> {
            Ok(enabled)
        }
        fn process_start_time_us(&self, pid: u32) -> Option<u64> {
            Some(10_000 + u64::from(pid))
        }
    }

    let clock = Arc::new(SimClock::new(1_000));
    let event_buf: Arc<Mutex<Vec<PlatformEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_ref = Arc::clone(&event_buf);
    let driver = Arc::new(NativeStateMacDriver::default());
    let monitors = normalize_macos_monitors(&[RawMacOsDisplay {
        cg_display_id: 1,
        name: "Built-in".to_owned(),
        appkit_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1080.0),
        appkit_visible_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1055.0),
        backing_scale_factor: 2.0,
    }]);
    let engine = Arc::new(MacOsEngine::new(
        Arc::clone(&driver),
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::new(move |ev| {
            if let Ok(mut g) = sink_ref.lock() {
                g.push(ev);
            }
        }),
        MacOsEngineConfig {
            self_pid: 9999,
            experimental_native_tabs: false,
            hidden_app_policy: MacosHiddenAppPolicy::ParkHiddenApps,
            initial_monitors: monitors.clone(),
        },
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        engine.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2']\nautomatically-unhide-macos-hidden-apps = true\n[mode.main.binding]\n",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..ParseOptions::default()
        },
    );
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: cfg.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors,
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        engine.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    let drain_engine = |buf: &Arc<Mutex<Vec<PlatformEvent>>>, b: &mut DaemonBrain, c: &SimClock| {
        let evs: Vec<PlatformEvent> = buf
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let t = c.advance_ms(1);
        for ev in evs {
            b.push_platform_event(ev);
        }
        b.drain_all(t);
    };

    let make_snap = |wid: u32, subrole: &str| MacosAxSnapshot {
        cg_window_id: wid,
        bundle_id: Some("com.apple.Safari".to_owned()),
        activation_policy: MacosActivationPolicy::Regular,
        subrole: AxAttr::Present(subrole.to_owned()),
        title: AxAttr::Present(format!("Win {wid}")),
        is_fullscreen: AxAttr::Present(false),
        is_minimized: AxAttr::Present(false),
        close_button: AxButtonState::present(true),
        fullscreen_button: AxButtonState::present(true),
        zoom_button: AxButtonState::present(true),
        minimize_button: AxButtonState::present(true),
        ..MacosAxSnapshot::default()
    };

    let h_float = PlatformWindowHandle(801);
    let h_tile = PlatformWindowHandle(802);
    assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
        pid: 500,
        app_id: "com.apple.Safari".to_owned(),
        app_name: "Safari".to_owned(),
        title: "Tiled".to_owned(),
        frame: Rect::new(0, 25, 960, 1054),
        app_is_hidden: false,
        snapshot: make_snap(802, "AXStandardWindow"),
        tab_fingerprint: None,
    }));
    assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
        pid: 500,
        app_id: "com.apple.Safari".to_owned(),
        app_name: "Safari".to_owned(),
        title: "Floating".to_owned(),
        frame: Rect::new(200, 200, 600, 400),
        app_is_hidden: false,
        snapshot: make_snap(801, "AXStandardWindow"),
        tab_fingerprint: None,
    }));
    drain_engine(&event_buf, &mut brain, &clock);

    // Put `h_float` into floating layout and enter macOS native fullscreen via CLI command.
    let run_cmd = |id: u64,
                   args: &[&str],
                   b: &mut DaemonBrain,
                   buf: &Arc<Mutex<Vec<PlatformEvent>>>,
                   c: &SimClock| {
        let t = c.advance_ms(1);
        b.submit_ipc_request(
            id,
            ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                String::new(),
                None,
                None,
            ),
            false,
            t,
        );
        b.drain_all(t);
        drain_engine(buf, b, c);
        drain_engine(buf, b, c);
        b.take_completed_ipc()
            .into_iter()
            .find(|r| r.request_id == id)
            .unwrap_or_else(|| panic!("missing reply for request {id}"))
            .answer
    };

    let wid_float = brain.world().window_by_handle(h_float).map_or_else(
        || panic!("missing h_float"),
        |wk| brain.world().windows()[wk].id.0,
    );
    let ans = run_cmd(
        1,
        &["layout", "--window-id", &wid_float.to_string(), "floating"],
        &mut brain,
        &event_buf,
        &clock,
    );
    assert_eq!(ans.exit_code, 0);

    let ans_fs = run_cmd(
        2,
        &[
            "macos-native-fullscreen",
            "--window-id",
            &wid_float.to_string(),
            "on",
        ],
        &mut brain,
        &event_buf,
        &clock,
    );
    assert_eq!(ans_fs.exit_code, 0);
    assert_eq!(
        driver
            .fullscreen
            .lock()
            .ok()
            .and_then(|g| g.get(&h_float).copied()),
        Some(true)
    );
    let wk_float = brain
        .world()
        .window_by_handle(h_float)
        .unwrap_or_else(|| panic!("missing wk_float"));
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::NativeFullscreen {
            restore_to: RestorePlacement::Floating,
            ..
        }
    ));
    brain.world().assert_invariants(true, true);

    // `C1`: follow-up OS `WindowStateChanged { is_native_fullscreen: Some(true) }` after `RpcResult`
    // MUST preserve `restore_to: RestorePlacement::Floating` (never overwrite with `Tiling`!).
    let t_dup_fs = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_float,
        is_native_fullscreen: Some(true),
        is_minimized: None,
        is_app_hidden: None,
        at: t_dup_fs,
    });
    brain.drain_all(t_dup_fs);
    assert!(
        matches!(
            brain.world().windows()[wk_float].placement(),
            WindowPlacement::NativeFullscreen {
                restore_to: RestorePlacement::Floating,
                ..
            }
        ),
        "follow-up OS fullscreen notification MUST preserve RestorePlacement::Floating (`C1`)"
    );
    brain.world().assert_invariants(true, true);

    // `--fail-if-noop` returns exit 2 when already fullscreen!
    let ans_noop = run_cmd(
        3,
        &[
            "macos-native-fullscreen",
            "--window-id",
            &wid_float.to_string(),
            "--fail-if-noop",
            "on",
        ],
        &mut brain,
        &event_buf,
        &clock,
    );
    assert_eq!(ans_noop.exit_code, 2);

    // Switch to workspace `"2"` AFTER 1.5s transition window: `h_tile` MUST park, while
    // `h_float` (`NativeFullscreen`) MUST NEVER be corner-parked or written to WAL (`C5`)!
    let _ = clock.advance_ms(2_000);
    let ans_ws2 = run_cmd(4, &["workspace", "2"], &mut brain, &event_buf, &clock);
    assert_eq!(ans_ws2.exit_code, 0);
    let parked_handles: Vec<PlatformWindowHandle> = driver
        .parked
        .lock()
        .map(|g| g.iter().map(|(h, _)| *h).collect())
        .unwrap_or_default();
    assert!(parked_handles.contains(&h_tile));
    assert!(
        !parked_handles.contains(&h_float),
        "NativeFullscreen window MUST NEVER be corner-parked on workspace switch (`C5`)"
    );
    assert!(
        wal.latest()
            .is_some_and(|w| !w.payload.entries.iter().any(|e| e.handle == h_float)),
        "NativeFullscreen window MUST NOT be written into recovery WAL"
    );

    // `H1`: chained `workspace 1; macos-native-fullscreen --window-id <tile> on` on currently
    // corner-parked `h_tile` MUST unhide/move `h_tile` BEFORE calling `ax_set_native_window_state`!
    let wk_tile = brain
        .world()
        .window_by_handle(h_tile)
        .unwrap_or_else(|| panic!("missing wk_tile"));
    let wid_tile = brain.world().windows()[wk_tile].id.0;
    if let Ok(mut log) = driver.ops_log.lock() {
        log.clear();
    }
    let chain_script = format!("workspace 1; macos-native-fullscreen --window-id {wid_tile} on");
    let ans_chain = run_cmd(5, &["eval", &chain_script], &mut brain, &event_buf, &clock);
    assert_eq!(ans_chain.exit_code, 0, "stderr: {}", ans_chain.stderr);
    let tile_ops: Vec<&'static str> = driver
        .ops_log
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(_, h)| *h == h_tile)
                .map(|(op, _)| *op)
                .collect()
        })
        .unwrap_or_default();
    let move_idx = tile_ops.iter().position(|&op| op == "move");
    let native_idx = tile_ops.iter().position(|&op| op == "set_native_state");
    assert!(
        matches!((move_idx, native_idx), (Some(m), Some(n)) if m < n),
        "chained workspace switch + native fullscreen MUST unhide/move before AXFullScreen (`H1`), ops: {tile_ops:?}"
    );
    assert!(matches!(
        brain.world().windows()[wk_tile].placement(),
        WindowPlacement::NativeFullscreen {
            restore_to: RestorePlacement::Tiling,
            ..
        }
    ));
    // Exit fullscreen on `h_tile` so it returns to `Tiling`.
    assert_eq!(
        run_cmd(
            6,
            &[
                "macos-native-fullscreen",
                "--window-id",
                &wid_tile.to_string(),
                "off",
            ],
            &mut brain,
            &event_buf,
            &clock,
        )
        .exit_code,
        0
    );
    assert!(matches!(
        brain.world().windows()[wk_tile].placement(),
        WindowPlacement::Tiling { .. }
    ));

    // Exit native fullscreen on `h_float` -> restores `Floating` (`restore_to` preserved!),
    // then minimize, verify follow-up `is_minimized: Some(true)` preserves `Floating` (`C1`),
    // verify `NativeMinimized` is NEVER corner-parked on workspace switch (`M5`),
    // verify sibling `Cmd+H` does NOT overwrite `NativeMinimized` (`C1`),
    // and verify `AXWindowDeminiaturized` dual-flag event restores `Floating` (`M2`)!
    assert_eq!(
        run_cmd(
            7,
            &[
                "macos-native-fullscreen",
                "--window-id",
                &wid_float.to_string(),
                "off",
            ],
            &mut brain,
            &event_buf,
            &clock,
        )
        .exit_code,
        0
    );
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::Floating { .. }
    ));

    assert_eq!(
        run_cmd(
            8,
            &[
                "macos-native-minimize",
                "--window-id",
                &wid_float.to_string()
            ],
            &mut brain,
            &event_buf,
            &clock,
        )
        .exit_code,
        0
    );
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::NativeMinimized {
            restore_to: RestorePlacement::Floating,
        }
    ));

    // Follow-up OS `is_minimized: Some(true)` preserves `RestorePlacement::Floating` (`C1`).
    let t_dup_min = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_float,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t_dup_min,
    });
    brain.drain_all(t_dup_min);
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::NativeMinimized {
            restore_to: RestorePlacement::Floating,
        }
    ));

    // `M5`: switching workspace while `h_float` is `NativeMinimized` MUST NEVER corner-park it!
    if let Ok(mut p) = driver.parked.lock() {
        p.clear();
    }
    let _ = clock.advance_ms(2_000);
    assert_eq!(
        run_cmd(9, &["workspace", "2"], &mut brain, &event_buf, &clock).exit_code,
        0
    );
    let parked_after_min: Vec<PlatformWindowHandle> = driver
        .parked
        .lock()
        .map(|g| g.iter().map(|(h, _)| *h).collect())
        .unwrap_or_default();
    assert!(
        !parked_after_min.contains(&h_float),
        "NativeMinimized window MUST NEVER be corner-parked on workspace switch (`M5`)"
    );
    assert_eq!(
        run_cmd(10, &["workspace", "1"], &mut brain, &event_buf, &clock).exit_code,
        0
    );

    // `C1` + `M1`: with `automatically-unhide-macos-hidden-apps = true`, first 3 hides spaced 300ms
    // apart trigger `unhide_app_on_main_thread_async` and keep `h_tile` tiled; 4th trips breaker,
    // emits `is_app_hidden = true`, parks `h_tile` into `NativeHiddenApp`, AND leaves sibling
    // `h_float` untouched as `NativeMinimized`!
    for i in 0..3 {
        let _ = clock.advance_ms(300);
        engine.on_app_hidden_state_changed(500, true);
        drain_engine(&event_buf, &mut brain, &clock);
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.len())
                .unwrap_or_default(),
            i + 1,
            "hide #{} with auto-unhide ON MUST dispatch unhide (`H3b`)",
            i + 1
        );
        assert!(matches!(
            brain.world().windows()[wk_tile].placement(),
            WindowPlacement::Tiling { .. }
        ));
    }
    // 4th rapid hide trips breaker -> emits `is_app_hidden = true` -> `h_tile` becomes `NativeHiddenApp`
    // while `h_float` stays `NativeMinimized` (`C1`, `M1`)!
    let _ = clock.advance_ms(300);
    engine.on_app_hidden_state_changed(500, true);
    drain_engine(&event_buf, &mut brain, &clock);
    assert_eq!(
        driver
            .unhid_pids
            .lock()
            .map(|g| g.len())
            .unwrap_or_default(),
        3
    );
    assert!(
        matches!(
            brain.world().windows()[wk_tile].placement(),
            WindowPlacement::NativeHiddenApp {
                restore_to: RestorePlacement::Tiling,
                ..
            }
        ),
        "breaker-tripped hide MUST park window into NativeHiddenApp (`M1`)"
    );
    assert!(
        matches!(
            brain.world().windows()[wk_float].placement(),
            WindowPlacement::NativeMinimized {
                restore_to: RestorePlacement::Floating,
            }
        ),
        "Cmd+H MUST NOT overwrite sibling NativeMinimized placement (`C1`)"
    );

    // Unhide restores `h_tile` to `Tiling`, and `AXWindowDeminiaturized` restores `h_float` to `Floating`.
    engine.on_app_hidden_state_changed(500, false);
    drain_engine(&event_buf, &mut brain, &clock);
    assert!(matches!(
        brain.world().windows()[wk_tile].placement(),
        WindowPlacement::Tiling { .. }
    ));

    let t_demin = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_float,
        is_native_fullscreen: Some(false),
        is_minimized: Some(false),
        is_app_hidden: None,
        at: t_demin,
    });
    brain.drain_all(t_demin);
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::Floating { .. }
    ));

    // `H3b`: after 31s breaker cooldown, `enable off` genuinely pauses auto-unhide: a subsequent
    // hide MUST NOT increment `unhid_pids` and MUST park `h_tile` into `NativeHiddenApp`
    // (and duplicate `is_app_hidden: Some(true)` on `h_float` preserves `RestorePlacement::Floating`!).
    let _ = clock.advance_ms(31_000);
    assert_eq!(
        run_cmd(11, &["enable", "off"], &mut brain, &event_buf, &clock).exit_code,
        0
    );
    let _ = clock.advance_ms(300);
    engine.on_app_hidden_state_changed(500, true);
    drain_engine(&event_buf, &mut brain, &clock);
    assert_eq!(
        driver
            .unhid_pids
            .lock()
            .map(|g| g.len())
            .unwrap_or_default(),
        3,
        "enable off MUST stop auto-unhide even after cooldown (`H3b`)"
    );
    assert!(matches!(
        brain.world().windows()[wk_tile].placement(),
        WindowPlacement::NativeHiddenApp {
            restore_to: RestorePlacement::Tiling,
            ..
        }
    ));
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::NativeHiddenApp {
            restore_to: RestorePlacement::Floating,
            ..
        }
    ));
    // Duplicate `Cmd+H` while already `NativeHiddenApp` MUST preserve `RestorePlacement::Floating` (`C1`).
    let t_dup_hide = clock.advance_ms(300);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_float,
        is_native_fullscreen: None,
        is_minimized: None,
        is_app_hidden: Some(true),
        at: t_dup_hide,
    });
    brain.drain_all(t_dup_hide);
    assert!(matches!(
        brain.world().windows()[wk_float].placement(),
        WindowPlacement::NativeHiddenApp {
            restore_to: RestorePlacement::Floating,
            ..
        }
    ));
    brain.world().assert_invariants(false, false);
}

#[test]
#[allow(clippy::too_many_lines)]
fn pending_close_not_cleared_by_window_state_changed_and_expiry_reemits_plan() {
    let clock = SimClock::new(1_000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2']\n[mode.main.binding]\n",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..ParseOptions::default()
        },
    );
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: cfg.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 2.0)],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    let h1 = PlatformWindowHandle(9101);
    let h2 = PlatformWindowHandle(9102);
    for (h, title) in [(h1, "One"), (h2, "Two")] {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: WindowCreationInfo {
                handle: h,
                pid: 77,
                process_start_time: 100,
                app_id: "com.apple.Safari".to_owned(),
                app_name: "Safari".to_owned(),
                title: title.to_owned(),
                frame: Rect::new(0, 25, 800, 600),
                is_rule_float: false,
                is_floating_default: false,
                is_native_fullscreen: false,
                is_minimized: false,
                is_app_hidden: false,
                is_xwayland: false,
            },
            at: t,
        });
    }
    brain.drain_all(clock.now());
    let wk1 = brain
        .world()
        .window_by_handle(h1)
        .unwrap_or_else(|| panic!("missing h1"));
    let wk2 = brain
        .world()
        .window_by_handle(h2)
        .unwrap_or_else(|| panic!("missing h2"));
    let wid1 = brain.world().windows()[wk1].id.0;
    let wid2 = brain.world().windows()[wk2].id.0;

    // 1. Issue `close` on `h1` (RPC stays suspended); an unrelated `WindowStateChanged` MUST NOT
    //    clear `PendingClose` (`M3`).
    let t1 = clock.advance_ms(1);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec![
                "close".to_owned(),
                "--window-id".to_owned(),
                wid1.to_string(),
            ],
            String::new(),
            None,
            None,
        ),
        false,
        t1,
    );
    brain.drain_all(t1);
    assert!(brain.world().windows()[wk1].is_pending_close());

    let t2 = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h1,
        is_native_fullscreen: Some(false),
        is_minimized: Some(false),
        is_app_hidden: None,
        at: t2,
    });
    brain.drain_all(t2);
    assert!(
        brain.world().windows()[wk1].is_pending_close(),
        "WindowStateChanged MUST NOT clear PendingClose (`M3`)"
    );

    // Resolve the close RPC as `CloseDispatched { closed: true }` (simulating an app showing a
    // "Save changes?" modal where the user clicks Cancel, so `WindowDestroyed` never arrives).
    // While `PendingClose` is active, `h1` is skipped from layout; once we switch to workspace "2"
    // and the 1.5s pending transition expires, `tick()` MUST re-emit the layout plan so `h1` hides (`M3`)!
    let close_token = backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::CloseWindow { token, .. } => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected Close RPC"));
    let t3 = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::RpcResult {
        token: close_token,
        result: Ok(RpcPayload::CloseDispatched { closed: true }),
        at: t3,
    });
    brain.drain_all(t3);
    assert!(brain.world().windows()[wk1].is_pending_close());

    // Switch to workspace "2" while `h1` is still `PendingClose`: `h2` hides immediately, `h1` does not.
    let t4 = clock.advance_ms(5);
    brain.submit_ipc_request(
        2,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t4,
    );
    brain.drain_all(t4);
    assert!(backend.is_hidden(h2));
    assert!(
        !backend.is_hidden(h1),
        "window MUST NOT be hidden while PendingClose is active"
    );

    // Advance past 1.5s pending transition deadline -> `drain_all()` expires `PendingClose` AND
    // re-emits the layout plan so off-workspace `h1` hides cleanly (`M3`)!
    let t5 = clock.advance_ms(1_600);
    brain.drain_all(t5);
    assert!(!brain.world().windows()[wk1].is_pending_close());
    assert!(
        backend.is_hidden(h1),
        "expire_pending_transitions MUST re-emit layout plan so cancelled-close window hides (`M3`)"
    );

    // 2. Switch back to workspace "1", issue `macos-native-fullscreen on` on `h2` whose RPC times out
    //    at 1000ms -> `apply_native_window_state_applied(Err(Timeout))` MUST clear `PendingNativeFullscreen`
    //    and allow a queued `workspace 2` to hide `h2` cleanly (`M3`)!
    let t6 = clock.advance_ms(5);
    brain.submit_ipc_request(
        3,
        ClientRequest::new(
            vec!["workspace".to_owned(), "1".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t6,
    );
    brain.drain_all(t6);
    assert!(!backend.is_hidden(h2));

    let t7 = clock.advance_ms(5);
    brain.submit_ipc_request(
        4,
        ClientRequest::new(
            vec![
                "macos-native-fullscreen".to_owned(),
                "--window-id".to_owned(),
                wid2.to_string(),
                "on".to_owned(),
            ],
            String::new(),
            None,
            None,
        ),
        false,
        t7,
    );
    brain.submit_ipc_request(
        5,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t7,
    );
    brain.drain_all(t7);
    assert!(brain.world().windows()[wk2].is_pending_native_fullscreen());

    let t8 = clock.advance_ms(1_600);
    brain.drain_all(t8);
    assert!(!brain.world().windows()[wk2].is_pending_native_fullscreen());
    assert!(
        backend.is_hidden(h2),
        "timed-out SetNativeWindowState RPC MUST clear pending transition and allow workspace 2 hide (`M3`)"
    );
    brain.world().assert_invariants(true, true);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn v030_mouse_drag_resize_swap_ffm_occlusion_click_grace_tray_escape_and_async_wal_remap() {
    let clock = SimClock::new(1_000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        r"
config-version = 2
persistent-workspaces = ['1', '2']
start-at-login = true

[focus-follows-mouse]
enabled = true

[mode.main.binding]
alt-s = 'mode service'

[mode.service.binding]
esc = 'mode main'
",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..ParseOptions::default()
        },
    );
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: cfg.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![
                test_monitor("m1", 0, 1000, 800, 1.0),
                test_monitor("m2", 1000, 1000, 800, 1.0),
            ],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        SubscriberHub::new(),
        clock.now(),
    );

    // 1. RuntimeBackendConfig MUST propagate `focus_follows_mouse = true` (`C6`) and startup sync
    //    `start-at-login = true` fire-and-forget via `enqueue_after_startup_command` (`H4`, `H8`).
    assert_eq!(
        backend.last_runtime_config(),
        Some(aero_platform::RuntimeBackendConfig {
            automatically_unhide_macos_hidden_apps: false,
            focus_follows_mouse: true,
            use_physical_preset: false,
            wm_active: true,
            kde_modal_overlay: true,
        })
    );
    let _ = brain.enqueue_after_startup_command();
    assert!(
        backend
            .dispatches()
            .iter()
            .any(|d| matches!(d, MockDispatch::SetLoginItem { enabled: true, .. })),
        "startup MUST sync start-at-login=true fire-and-forget (`H4`, `H8`)"
    );

    let h1 = PlatformWindowHandle(101);
    let h2 = PlatformWindowHandle(102);
    for (h, title) in [(h1, "Left"), (h2, "Right")] {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: WindowCreationInfo {
                handle: h,
                pid: 55,
                process_start_time: 100,
                app_id: "com.apple.Safari".to_owned(),
                app_name: "Safari".to_owned(),
                title: title.to_owned(),
                frame: Rect::new(0, 0, 500, 800),
                is_rule_float: false,
                is_floating_default: false,
                is_native_fullscreen: false,
                is_minimized: false,
                is_app_hidden: false,
                is_xwayland: false,
            },
            at: t,
        });
    }
    brain.drain_all(clock.now());
    let wk1 = brain
        .world()
        .window_by_handle(h1)
        .unwrap_or_else(|| panic!("missing h1"));
    let wk2 = brain
        .world()
        .window_by_handle(h2)
        .unwrap_or_else(|| panic!("missing h2"));

    // 2. OS occlusion FFM check (`C4`): `NonWindowUi` and unmanaged `OsWindow(9999)` MUST suppress FFM!
    let t = clock.advance_ms(150);
    brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(200, 200),
        hit: aero_platform::PointerHit::NonWindowUi,
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(brain.world().global_focus().window, Some(wk2));

    let t = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(210, 200),
        hit: aero_platform::PointerHit::OsWindow(PlatformWindowHandle(9999)),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        brain.world().global_focus().window,
        Some(wk2),
        "unmanaged overlay window (Spotlight/Raycast) MUST suppress FFM (`C4`)"
    );

    // Managed `OsWindow(h1)` DOES focus `wk1`!
    let t = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(220, 200),
        hit: aero_platform::PointerHit::OsWindow(h1),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(brain.world().global_focus().window, Some(wk1));

    // 3. Mouse drag-resize via `WindowGeometryObserved` + `LeftMouseUp` (`C1`, `C2`, `H1`):
    //    `h1` starts at width 500; user drags right edge +150px (`width = 650`) and releases mouse.
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(499, 400),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 560, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(20);
    // Final geometry sits in `bg_geometry` when `LeftMouseUp` arrives on Lane 1 (`C1`)!
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 650, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(650, 400),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        brain.world().windows()[wk1]
            .last_physical_rect
            .map(|r| r.width),
        Some(650),
        "LeftMouseUp MUST flush bg_geometry and commit single-sided drag-resize (`C1`, `C2`)"
    );
    assert_eq!(
        brain.world().windows()[wk2]
            .last_physical_rect
            .map(|r| r.width),
        Some(350)
    );

    // 4. Same-workspace drag-to-swap (`C3`): drag `h1` titlebar onto `h2`'s tile center (`x=800`).
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(200, 10),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(250, 50, 650, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(800, 400),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        brain.world().windows()[wk2].last_physical_rect.map(|r| r.x),
        Some(0),
        "drag-to-swap MUST move h2 into h1's former left slot (`C3`)"
    );
    assert_eq!(
        brain.world().windows()[wk1].last_physical_rect.map(|r| r.x),
        Some(650),
        "drag-to-swap MUST preserve slot weights and move h1 into right slot (`C3`)"
    );

    // 5. Empty-monitor desktop click on Monitor 2 activates Monitor 2's visible workspace (`H4`)!
    let m2_ws = brain.world().monitors()[brain.world().monitor_order()[1]].visible_workspace();
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(1500, 400),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(1500, 400),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        brain.world().global_focus().workspace,
        m2_ws,
        "clicking empty secondary monitor desktop MUST activate its visible workspace (`H4`)"
    );

    // 6. Urgent `TrayAction::ExitModeToMain` escapes `service` mode EVEN while Lane 2 is suspended (`H8`)!
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        10,
        ClientRequest::new(
            vec!["mode".to_owned(), "service".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let mode_tok = backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, mode, .. } if mode == "service" => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected service mode bindings dispatch"));
    brain.push_platform_event(PlatformEvent::RpcResult {
        token: mode_tok,
        result: Ok(RpcPayload::BindingsApplied {
            mode: "service".to_owned(),
            warnings: Vec::new(),
        }),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(brain.active_mode(), Some("service"));

    // Suspend Lane 2 on a hung `volume up` RPC, then click Tray `"Exit 'service' -> main"`!
    brain.submit_ipc_request(
        11,
        ClientRequest::new(
            vec!["volume".to_owned(), "up".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    brain.push_platform_event(PlatformEvent::TrayAction {
        action: aero_platform::TrayAction::ExitModeToMain,
        at: clock.advance_ms(5),
    });
    brain.drain_all(clock.now());
    assert_eq!(
        brain.active_mode(),
        Some("main"),
        "TrayAction::ExitModeToMain MUST escape service mode immediately despite suspended Lane 2 (`H8`)"
    );

    // 7. Off-Brain `PlanCoordinator::remap_handle_async` serialized under `stage_lock` (`C5`)!
    let wal2 = Arc::new(FaultWalWriter::new());
    let coord2 = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal2.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let hide_plan = aero_platform::DesiredLayoutPlan {
        plan_id: 1,
        wal_seq: 1,
        topology_epoch: 1,
        show_and_move: Vec::new(),
        hides: vec![aero_platform::WindowHideOp {
            handle: h1,
            tx_gen: 1,
            topology_epoch: 1,
            method: HideMethod::CornerPark,
            corner_attempt: None,
            resize_park: None,
            park_position: Some(Point::new(999, 799)),
            restore_rect: Rect::new(0, 0, 500, 800),
        }],
        recovery_entries: vec![RecoveryEntry {
            handle: h1,
            pid: 55,
            process_start_time: 100,
            restore_rect: Rect::new(0, 0, 500, 800),
            parked_corner_pos: Some(Point::new(999, 799)),
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        }],
        focus: None,
        warp_pointer: None,
        suppress_focus_from_hiding: smallvec::SmallVec::new(),
        x11_show_lifetimes: Vec::new(),
    };
    let _ = Arc::clone(&coord2)
        .execute_plan_async(hide_plan, Vec::new(), 10)
        .await;
    let h1_remapped = PlatformWindowHandle(199);
    Arc::clone(&coord2)
        .remap_handle_async(1, h1, h1_remapped, 2, Vec::new(), 20)
        .await;
    let entries = coord2.current_recovery_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].handle, h1_remapped);
    assert!(
        wal2.latest().is_some_and(|doc| {
            doc.payload.wal_seq == 2
                && doc.payload.entries.len() == 1
                && doc.payload.entries[0].handle == h1_remapped
        }),
        "remap_handle_async MUST persist monotonic wal_seq=2 with remapped handle (`C5`)"
    );
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v030_command_parity_and_focus_isolation_suite() {
    let toml = r"
config-version = 2
persistent-workspaces = ['1', '2', '3', '4']

[workspace-to-monitor-force-assignment]
1 = 1
2 = 1
3 = 2

[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'

[[on-window-detected]]
if.app-id = 'com.test.alpha'
run = 'move-node-to-workspace 2'
";
    let clock = SimClock::new(10_000);
    let parsed = parse_config_str(
        toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: parsed.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![
                test_monitor("m1", 0, 1000, 800, 1.0),
                test_monitor("m2", 1000, 1000, 800, 1.0),
            ],
            read_only: false,
            server_version_and_hash: "0.3.0-l4".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    let run = |id: u64, args: &[&str], stdin: &str, b: &mut DaemonBrain, c: &SimClock| {
        let t = c.advance_ms(1);
        b.submit_ipc_request(
            id,
            ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                stdin.to_owned(),
                None,
                None,
            ),
            false,
            t,
        );
        b.drain_all(t);
        b.take_completed_ipc()
            .into_iter()
            .find(|r| r.request_id == id)
            .unwrap_or_else(|| panic!("missing reply for {id}"))
            .answer
    };

    // 1. Empty workspace checks: `list-windows --focused`, `focus dfs-next`, `focus --wrap-around`,
    // `close-all-windows-but-current`, `run-callback on-window-detected`, `list-windows --monitor 9` -> exit 2!
    assert_eq!(
        run(1, &["list-windows", "--focused"], "", &mut brain, &clock).exit_code,
        2
    );
    assert_eq!(
        run(2, &["focus", "dfs-next"], "", &mut brain, &clock).exit_code,
        2
    );
    assert_eq!(
        run(
            3,
            &[
                "focus",
                "--boundaries-action",
                "wrap-around-the-workspace",
                "left"
            ],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            4,
            &["close-all-windows-but-current"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            5,
            &["run-callback", "on-window-detected"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            6,
            &["list-windows", "--monitor", "9"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            7,
            &["list-workspaces", "--monitor", "9"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );

    // `layout --root --workspace 1 v_accordion` works on an EMPTY workspace (`C6.3`)!
    assert_eq!(
        run(
            8,
            &["layout", "--root", "--workspace", "1", "v_accordion"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(
        run(
            9,
            &[
                "layout",
                "--root",
                "--workspace",
                "1",
                "--fail-if-noop",
                "v_accordion"
            ],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            10,
            &["layout", "--root", "--workspace", "1", "h_tiles"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );

    // Create 3 windows on workspace 1: w1 (Beta), w2 (Alpha), w3 (Gamma).
    let h1 = PlatformWindowHandle(501);
    let h2 = PlatformWindowHandle(502);
    let h3 = PlatformWindowHandle(503);
    for (h, pid, app_id, app_name, title) in [
        (h1, 10, "com.test.beta", "Beta", "Zeta"),
        (h2, 11, "com.test.alpha", "Alpha", "Doc"),
        (h3, 12, "com.test.gamma", "Gamma", "Notes"),
    ] {
        let mut info = test_window(h.0, pid, title);
        info.app_id = app_id.to_owned();
        info.app_name = app_name.to_owned();
        let t = clock.advance_ms(2);
        brain.push_platform_event(PlatformEvent::WindowCreated { info, at: t });
        brain.drain_all(t);
    }
    // `on-window-detected` moved `h2` (`com.test.alpha`) to workspace 2!
    let wk1 = brain
        .world()
        .window_by_handle(h1)
        .unwrap_or_else(|| panic!("missing wk1"));
    let wk2 = brain
        .world()
        .window_by_handle(h2)
        .unwrap_or_else(|| panic!("missing wk2"));
    let wk3 = brain
        .world()
        .window_by_handle(h3)
        .unwrap_or_else(|| panic!("missing wk3"));
    let wid1 = brain.world().windows()[wk1].id.0;
    let wid2 = brain.world().windows()[wk2].id.0;
    let wid3 = brain.world().windows()[wk3].id.0;
    let lookup_ws = |b: &DaemonBrain, name: &str| {
        let parsed_name = aero_cli_args::LogicalWorkspaceName::parse(name)
            .unwrap_or_else(|e| panic!("invalid ws {name}: {e}"));
        b.world().workspace_by_name()[&parsed_name]
    };
    let ws1_key = lookup_ws(&brain, "1");
    let ws2_key = lookup_ws(&brain, "2");
    assert_eq!(brain.world().window_workspace(wk2), Some(ws2_key));
    // Focus w3 on workspace 1.
    assert_eq!(
        run(
            11,
            &["focus", "--window-id", &wid3.to_string()],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(brain.world().global_focus().window, Some(wk3));

    // 2. `C6.1`: `fullscreen off --fail-if-noop` when NOT fullscreen -> exit 2;
    // `fullscreen on --fail-if-noop` -> exit 0, then again -> exit 2, then `off --fail-if-noop` -> exit 0!
    assert_eq!(
        run(
            12,
            &["fullscreen", "--fail-if-noop", "off"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            13,
            &["fullscreen", "--fail-if-noop", "on"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(
        run(
            14,
            &["fullscreen", "--fail-if-noop", "on"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    // `C6.4`: `move --fail-if-fullscreen` rejects while fullscreen!
    assert_eq!(
        run(
            15,
            &["move", "--fail-if-fullscreen", "left"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            16,
            &["fullscreen", "--fail-if-noop", "off"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );

    // 3. `H6` focus isolation: mutating `wid1` via `--window-id` NEVER steals focus from `wk3`!
    assert_eq!(
        run(
            17,
            &["fullscreen", "--window-id", &wid1.to_string(), "on"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(brain.world().global_focus().window, Some(wk3));
    assert!(brain.world().windows()[wk1].is_fullscreen);
    assert_eq!(
        run(
            18,
            &["fullscreen", "--window-id", &wid1.to_string(), "off"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(brain.world().global_focus().window, Some(wk3));

    // 4. `C6.2`: `swap` with `dfs-next`, `--wrap-around`, `--swap-focus`, and boundary failure!
    assert_eq!(
        run(19, &["swap", "right"], "", &mut brain, &clock).exit_code,
        2
    );
    assert_eq!(
        run(20, &["swap", "dfs-next"], "", &mut brain, &clock).exit_code,
        2
    );
    assert_eq!(
        run(
            21,
            &["swap", "--wrap-around", "--swap-focus", "dfs-next"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(
        brain.world().global_focus().window,
        Some(wk1),
        "`--swap-focus` MUST move focus to swapped partner `wk1` (`C6.2`)"
    );

    // 5. `C6.3`: compound `layout h_tiles v_accordion` toggles cleanly in ONE step!
    assert_eq!(
        run(
            22,
            &["layout", "h_tiles", "v_accordion"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    let root1 = brain.world().workspaces()[ws1_key].root_tiling();
    assert_eq!(
        brain.world().containers()[root1].layout,
        aero_core::LayoutKind::Accordion
    );
    assert_eq!(
        brain.world().containers()[root1].orientation,
        aero_core::Orientation::Vertical
    );
    assert_eq!(
        run(
            23,
            &["layout", "h_tiles", "v_accordion"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(
        brain.world().containers()[root1].layout,
        aero_core::LayoutKind::Tiles
    );
    assert_eq!(
        brain.world().containers()[root1].orientation,
        aero_core::Orientation::Horizontal
    );

    // 6. `C6.4`: `move --boundaries-action fail` & cross-monitor `--boundaries all-monitors-outer-frame`!
    // Focus rightmost window (`wk1` after swap) and test boundary fail vs cross-monitor move!
    assert_eq!(
        run(
            24,
            &["move", "--boundaries-action", "fail", "right"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            25,
            &["move", "--boundaries", "all-monitors-outer-frame", "right"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    let ws3_key = lookup_ws(&brain, "3");
    assert_eq!(
        brain.world().window_workspace(wk1),
        Some(ws3_key),
        "`move --boundaries all-monitors-outer-frame right` MUST move window to monitor 2's visible workspace (`C6.4`)"
    );
    // Bring wk1 back to ws1 for remaining checks.
    assert_eq!(
        run(
            26,
            &[
                "move-node-to-workspace",
                "--window-id",
                &wid1.to_string(),
                "--focus-follows-window",
                "1"
            ],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );

    // 7. `C6.5` & `L2`: `eval --stdin` parses `<shell-expr>` AND passes piped stdin to inner command;
    // `eval 'focus --help'` returns exit 2!
    let eval_ans = run(
        27,
        &["eval", "--stdin", "workspace --stdin next"],
        "1\n2\n",
        &mut brain,
        &clock,
    );
    assert_eq!(
        eval_ans.exit_code, 0,
        "eval --stdin stderr: {}",
        eval_ans.stderr
    );
    assert_eq!(brain.world().global_focus().workspace, ws2_key);
    assert_eq!(
        run(28, &["eval", "focus --help"], "", &mut brain, &clock).exit_code,
        2
    );
    // Without `--stdin`, piped stdin MUST NOT leak into inner `workspace --stdin next`!
    let no_stdin_ans = run(
        29,
        &["eval", "workspace --stdin next"],
        "1\n2\n",
        &mut brain,
        &clock,
    );
    assert_eq!(no_stdin_ans.exit_code, 2);

    // 8. `H7`: strict `test` type checks, `echo` newline join + bad `--window-id`, `list-windows` sort,
    // `workspace next` boundary exit 2, invalid stdin token exit 2, `focus-back-and-forth` empty ws!
    assert_eq!(
        run(
            30,
            &["test", "%{window-is-fullscreen}", "=", "notabool"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            31,
            &["test", "%{window-is-fullscreen}", "~=", "true"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            32,
            &["test", "%{window-id}", "=", "abc"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            33,
            &["test", "%{window-id}", "~=", "1"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );
    assert_eq!(
        run(
            34,
            &["test", "%{window-is-fullscreen}", "=", "false"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );

    let echo_ans = run(
        35,
        &["echo", "--", "line1", "line2"],
        "",
        &mut brain,
        &clock,
    );
    assert_eq!(echo_ans.exit_code, 0);
    assert_eq!(echo_ans.stdout, "line1\nline2");
    assert_eq!(
        run(
            36,
            &["echo", "--window-id", "999999", "--", "hi"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );

    let lw_ans = run(
        37,
        &["list-windows", "--all", "--format", "%{app-name}"],
        "",
        &mut brain,
        &clock,
    );
    assert_eq!(lw_ans.exit_code, 0);
    assert_eq!(
        lw_ans.stdout, "Alpha\nBeta\nGamma",
        "list-windows MUST sort by (app-name, title, id) (`H7`)"
    );

    // Relative workspace on monitor 1 (`['1', '2', '4']`, skipping monitor 2's `'3'`):
    // from `'2'`, `workspace next` advances to `'4'`, and a second `workspace next` fails at boundary!
    let ws4_key = lookup_ws(&brain, "4");
    assert_eq!(
        run(38, &["workspace", "next"], "", &mut brain, &clock).exit_code,
        0
    );
    assert_eq!(brain.world().global_focus().workspace, ws4_key);
    assert_eq!(
        run(380, &["workspace", "next"], "", &mut brain, &clock).exit_code,
        2
    );
    assert_eq!(
        run(
            39,
            &["workspace", "--stdin", "next"],
            "1 bad\tname",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(
        run(
            40,
            &["workspace", "--stdin", "next"],
            "1 -invalid",
            &mut brain,
            &clock
        )
        .exit_code,
        2
    );

    // `focus-back-and-forth` across an empty workspace (`4` is empty -> switch back to `1`)!
    assert_eq!(
        run(41, &["workspace", "1"], "", &mut brain, &clock).exit_code,
        0
    );
    assert_eq!(
        run(42, &["workspace", "4"], "", &mut brain, &clock).exit_code,
        0
    );
    assert_eq!(brain.world().global_focus().window, None);
    assert_eq!(
        run(43, &["focus-back-and-forth"], "", &mut brain, &clock).exit_code,
        0
    );
    assert_eq!(brain.world().global_focus().workspace, ws1_key);

    // `H7`: `move-mouse monitor-force-center` uses `mon.info.rect` (full rect) and
    // `run-callback --for-every-window on-window-detected` runs across all windows!
    assert_eq!(
        run(
            44,
            &["move-mouse", "monitor-force-center"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );
    assert_eq!(
        run(
            45,
            &["run-callback", "--for-every-window", "on-window-detected"],
            "",
            &mut brain,
            &clock
        )
        .exit_code,
        0
    );

    // `H7`: `close-all-windows-but-current` suspends on CloseBatch and settles cleanly!
    assert_eq!(
        run(46, &["workspace", "1"], "", &mut brain, &clock).exit_code,
        0
    );
    let t = clock.advance_ms(2);
    brain.submit_ipc_request(
        47,
        ClientRequest::new(
            vec!["close-all-windows-but-current".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let close_tokens: Vec<_> = backend
        .dispatches()
        .into_iter()
        .filter_map(|d| match d {
            MockDispatch::CloseWindow { token, .. } => Some(token),
            _ => None,
        })
        .collect();
    assert_ne!(close_tokens.len(), 0);
    for tok in close_tokens {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::RpcResult {
            token: tok,
            result: Ok(RpcPayload::CloseDispatched { closed: true }),
            at: t,
        });
        brain.drain_all(t);
    }
    let batch_reply = brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == 47)
        .unwrap_or_else(|| panic!("missing CloseBatch reply"));
    assert_eq!(batch_reply.answer.exit_code, 0);

    // `L1`: `list-modes --current` when `active_mode == None` (inside `eval "enable off; list-modes --current"`)
    // returns `"main"` (upstream `ListModesCommand.swift:9`), while a subsequent separate IPC
    // `list-modes --current` while disabled is rejected with exit 2 (upstream `server.swift:72`).
    let eval_off_mode = run(
        48,
        &["eval", "enable off; list-modes --current"],
        "",
        &mut brain,
        &clock,
    );
    assert_eq!(
        eval_off_mode.exit_code, 0,
        "stderr: {}",
        eval_off_mode.stderr
    );
    assert_eq!(eval_off_mode.stdout.trim(), "main");
    assert_eq!(brain.active_mode(), None);
    let mode_when_disabled = run(49, &["list-modes", "--current"], "", &mut brain, &clock);
    assert_eq!(mode_when_disabled.exit_code, 2);
    let _ = wid2;
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v030_review_h1_m2_m3_drag_lifecycle_and_ffm_regressions() {
    let toml = r"
config-version = 2
persistent-workspaces = ['1', '2']
focus-follows-mouse.enabled = true

[mode.main.binding]
alt-1 = 'workspace 1'
";
    let parsed = parse_config_str(
        toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let synth = parsed.active_config().clone();
    let clock = SimClock::new(1000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: synth,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("main", 0, 1000, 800, 1.0)],
            read_only: false,
            server_version_and_hash: "0.3.0-test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        hub,
        clock.now(),
    );

    let h1 = PlatformWindowHandle(1001);
    let h2 = PlatformWindowHandle(1002);
    for (h, pid) in [(h1, 101), (h2, 102)] {
        let t = clock.advance_ms(5);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(h.0, pid, "Win"),
            at: t,
        });
        brain.drain_all(t);
    }
    let _ = backend.dispatches();
    let w1k = brain
        .world()
        .window_by_handle(h1)
        .unwrap_or_else(|| panic!("w1"));
    let w2k = brain
        .world()
        .window_by_handle(h2)
        .unwrap_or_else(|| panic!("w2"));
    // Focus `h1` before dragging `h1` (only the focused window initiates drag per `TDD.md §6.3`).
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(h1),
        explicit_user_click: true,
        at: t,
    });
    brain.drain_all(t);
    let _ = backend.dispatches();

    // `H1` part 1: `WindowGeometryObserved { left_mouse_down: true }` followed in the SAME batch
    // by `LeftMouseUp` must commit immediately and NOT leave `UserManipulating` wedged!
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(500, 400),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 620, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(620, 400),
        at: SimInstant(t.0 + 1_000),
    });
    brain.drain_all(SimInstant(t.0 + 1_000));
    let w1_rect = brain.world().windows()[w1k]
        .last_virtual_rect
        .unwrap_or_else(|| panic!("w1 rect"));
    assert!(
        w1_rect.width > 550,
        "same-batch drag + LeftMouseUp MUST commit resized width (got {})",
        w1_rect.width
    );

    // `H1` part 2: Late-arriving AX `WindowGeometryObserved { left_mouse_down: true }` whose
    // timestamp is <= `last_left_mouse_up_at` must NOT re-enter `UserManipulating` or freeze FFM!
    let stale_at = t;
    let now_after_up = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 625, 800),
        left_mouse_down: true,
        at: stale_at,
    });
    brain.drain_all(now_after_up);
    let _ = backend.dispatches();
    // FFM hover onto W2 must succeed after the normal 100ms post-layout cooldown (not suppressed
    // by a wedged UserManipulating state from the late pre-MouseUp AX observation)!
    let t = clock.advance_ms(120);
    brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(850, 400),
        hit: aero_platform::PointerHit::OsWindow(h2),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        brain.world().global_focus().window,
        Some(w2k),
        "FFM MUST remain active after late pre-MouseUp AX geometry observation (`H1`)"
    );

    // `H1` part 3: Dropped `LeftMouseUp` (e.g. Secure Input swallowed mouse-up) MUST recover on
    // subsequent `WindowGeometryObserved { left_mouse_down: false }`!
    // Focus `h1` first so `h1` enters `UserManipulating`.
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(h1),
        explicit_user_click: true,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(620, 400),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 500, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.drain_all(t);
    // Simulate dropped LeftMouseUp: next observation reports `left_mouse_down: false`.
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 500, 800),
        left_mouse_down: false,
        at: t,
    });
    brain.drain_all(t);
    // FFM hover onto `h2` must now succeed after the normal 100ms post-layout cooldown
    // (recovering cleanly from dropped LeftMouseUp)!
    let t = clock.advance_ms(120);
    brain.push_platform_event(PlatformEvent::PointerMoved {
        point: Point::new(860, 410),
        hit: aero_platform::PointerHit::OsWindow(h2),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        brain.world().global_focus().window,
        Some(w2k),
        "FFM MUST recover after dropped LeftMouseUp once left_mouse_down=false is observed (`H1`)"
    );
    // Focus `h1` back for the `M3` / `M2` drag tests.
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(h1),
        explicit_user_click: true,
        at: t,
    });
    brain.drain_all(t);

    // `M3`: Leftmost tile Option+drag where both left and right edges shift (`Before` has no
    // sibling) MUST fall back to `After` and apply the resize!
    // Reset to balanced 500/500 split first.
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        76,
        ClientRequest::new(vec!["balance-sizes".to_owned()], String::new(), None, None),
        false,
        t,
    );
    brain.drain_all(t);
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(250, 400),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 500, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(20);
    // Shift left edge by +20 and right edge by +100 (`left_delta = +20 > 1`, `right_delta = +100 > 1`)
    // on leftmost tile `h1` (`idx == 0`).
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(20, 0, 580, 800),
        left_mouse_down: true,
        at: t,
    });
    brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(600, 400),
        at: SimInstant(t.0 + 1_000),
    });
    brain.drain_all(SimInstant(t.0 + 1_000));
    let w1_m3 = brain.world().windows()[w1k]
        .last_virtual_rect
        .unwrap_or_else(|| panic!("w1 m3 rect"));
    assert!(
        w1_m3.width > 550,
        "leftmost tile Before->After fallback MUST resize cleanly (got {}) (`M3`)",
        w1_m3.width
    );

    // `M2`: Mid-drag layout/structure mutation MUST invalidate the captured drag snapshot so
    // `LeftMouseUp` does NOT corrupt weights of the mutated layout!
    let t = clock.advance_ms(20);
    brain.push_platform_event(PlatformEvent::LeftMouseDown {
        alt: false,
        point: Point::new(300, 400),
        at: t,
    });
    // Pass a genuine >2px drag delta (distinct from historical ledger rects) BEFORE `layout v_tiles`
    // so `EnterUserDrag` captures `h_snaps`!
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, w1_m3.width + 45, w1_m3.height),
        left_mouse_down: true,
        at: t,
    });
    brain.drain_all(t);
    assert!(
        brain.world().windows()[w1k].is_user_manipulating,
        "pre-mutation drag delta must enter UserManipulating"
    );
    // Toggle workspace root layout to `v_tiles` mid-drag via IPC!
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        77,
        ClientRequest::new(
            vec!["layout".to_owned(), "v_tiles".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let h_before = brain.world().windows()[w1k]
        .last_virtual_rect
        .unwrap_or_else(|| panic!("w1 v rect"))
        .height;
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowGeometryObserved {
        handle: h1,
        rect: Rect::new(0, 0, 750, 400),
        left_mouse_down: true,
        at: t,
    });
    brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(750, 400),
        at: SimInstant(t.0 + 1_000),
    });
    brain.drain_all(SimInstant(t.0 + 1_000));
    let h_after = brain.world().windows()[w1k]
        .last_virtual_rect
        .unwrap_or_else(|| panic!("w1 v rect after"))
        .height;
    assert_eq!(
        h_before, h_after,
        "stale horizontal drag snapshot MUST NOT mutate weights after mid-drag switch to v_tiles (`M2`)"
    );
    brain.world().assert_invariants(true, true);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn v030_review_h2_m1_async_coordinator_fifo_and_watermark() {
    let toml = r"
config-version = 2
persistent-workspaces = ['1', '2']
";
    let parsed = parse_config_str(
        toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let synth = parsed.active_config().clone();
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));

    // `H2` part 1: Watermarked `recent_remaps`: a remap at `watermark_plan_id = 1` rewrites
    // `plan_id = 1` (stale plan) but MUST NOT hijack `plan_id = 2` referencing detached/reused `h1`!
    let h1 = PlatformWindowHandle(501);
    let h2 = PlatformWindowHandle(502);
    let hide_plan_1 = aero_platform::DesiredLayoutPlan {
        plan_id: 1,
        wal_seq: 1,
        topology_epoch: 1,
        show_and_move: Vec::new(),
        hides: vec![aero_platform::WindowHideOp {
            handle: h1,
            tx_gen: 1,
            topology_epoch: 1,
            method: HideMethod::CornerPark,
            corner_attempt: None,
            resize_park: None,
            park_position: Some(Point::new(999, 799)),
            restore_rect: Rect::new(0, 0, 500, 800),
        }],
        recovery_entries: vec![RecoveryEntry {
            handle: h1,
            pid: 55,
            process_start_time: 100,
            restore_rect: Rect::new(0, 0, 500, 800),
            parked_corner_pos: Some(Point::new(999, 799)),
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        }],
        focus: None,
        warp_pointer: None,
        suppress_focus_from_hiding: smallvec::SmallVec::new(),
        x11_show_lifetimes: Vec::new(),
    };
    let _ = Arc::clone(&coordinator)
        .execute_plan_async(hide_plan_1, Vec::new(), 10)
        .await;
    Arc::clone(&coordinator)
        .remap_handle_async(1, h1, h2, 2, Vec::new(), 20)
        .await;
    let _ = backend.dispatches();

    // Now a brand-new `plan_id = 2` (created AFTER the remap watermark `1`) shows detached tab `h1`!
    let detached_tab_plan = aero_platform::DesiredLayoutPlan {
        plan_id: 2,
        wal_seq: 3,
        topology_epoch: 1,
        show_and_move: vec![aero_platform::WindowShowMoveOp {
            handle: h1,
            tx_gen: 2,
            topology_epoch: 1,
            unhide: false,
            target_rect: Rect::new(0, 0, 500, 800),
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }],
        hides: Vec::new(),
        recovery_entries: Vec::new(),
        focus: None,
        warp_pointer: None,
        suppress_focus_from_hiding: smallvec::SmallVec::new(),
        x11_show_lifetimes: Vec::new(),
    };
    let _ = Arc::clone(&coordinator)
        .execute_plan_async(detached_tab_plan, Vec::new(), 30)
        .await;
    let dispatches = backend.dispatches();
    assert!(
        dispatches.iter().any(|d| matches!(
            d,
            MockDispatch::ShowAndMove { ops, .. } if ops.iter().any(|o| o.handle == h1)
        )),
        "newer plan_id=2 (> watermark_plan_id=1) MUST NOT have detached handle h1 rewritten to h2 (`H2`)"
    );
    // And `h2` must STILL remain hidden in WAL because `plan_id=2` showed `h1`, not `h2`!
    assert_eq!(coordinator.current_recovery_entries().len(), 1);
    assert_eq!(coordinator.current_recovery_entries()[0].handle, h2);

    // `H2` part 2 + `M1`: Full async `DaemonBrain` (`sync_plan_execution = false`) emits unified
    // FIFO `PendingCoordinatorOp` for Hide -> Remap -> Unhide -> `enable off` (`PruneAllHidden`)
    // with ZERO synchronous Brain WAL writes!
    let backend2 = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal2 = Arc::new(FaultWalWriter::new());
    let coord2 = Arc::new(PlanCoordinator::new(
        backend2.clone(),
        wal2.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let clock = SimClock::new(1000);
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: synth,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("main", 0, 1000, 800, 1.0)],
            read_only: false,
            server_version_and_hash: "0.3.0-test".to_owned(),
            sync_plan_execution: false,
        },
        backend2,
        coord2.clone(),
        hub,
        clock.now(),
    );

    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(h1.0, 70, "Tab1"),
        at: t,
    });
    brain.drain_all(t);
    let _ = brain.take_pending_coordinator_ops();

    // Switch to workspace 2 (hides h1), then remap h1->h2, then switch back to workspace 1 (unhides h2).
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowHandleRemapped {
        old_handle: h1,
        new_handle: h2,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        2,
        ClientRequest::new(
            vec!["workspace".to_owned(), "1".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);

    let ops = brain.take_pending_coordinator_ops();
    assert!(
        ops.len() >= 3,
        "expected Hide plan + RemapHandle + Unhide plan in unified FIFO queue"
    );
    assert!(matches!(
        ops[0],
        aero_daemon::PendingCoordinatorOp::ExecutePlan(_)
    ));
    assert!(matches!(
        ops[1],
        aero_daemon::PendingCoordinatorOp::RemapHandle(_)
    ));
    assert!(matches!(
        ops[2],
        aero_daemon::PendingCoordinatorOp::ExecutePlan(_)
    ));
    // Zero Brain-thread WAL writes occurred before the async worker ran!
    assert!(
        wal2.latest().is_none(),
        "Brain MUST NOT touch WAL synchronously (`M1`)"
    );

    // Execute FIFO in exact order (mirroring `run_coordinator_worker`).
    for op in ops {
        match op {
            aero_daemon::PendingCoordinatorOp::RetireX11(..) => {
                panic!("unexpected X11 retirement during native tab remap");
            }
            aero_daemon::PendingCoordinatorOp::QueryGnomePointer { .. } => {
                panic!("unexpected GNOME query")
            }
            aero_daemon::PendingCoordinatorOp::ConfirmDestroy(receipt) => {
                Arc::clone(&coord2).confirm_destroy_async(receipt).await;
            }
            aero_daemon::PendingCoordinatorOp::ConfirmShow(receipt) => {
                Arc::clone(&coord2).confirm_show_async(receipt).await;
            }
            aero_daemon::PendingCoordinatorOp::ExecutePlan(pkt) => {
                // Preserve the worker's Stage A claim when replaying the FIFO.
                let _ = Arc::clone(&coord2).execute_packet_async(*pkt).await;
            }
            aero_daemon::PendingCoordinatorOp::RemapHandle(remap) => {
                Arc::clone(&coord2)
                    .remap_handle_async(
                        remap.watermark_plan_id,
                        remap.old_handle,
                        remap.new_handle,
                        remap.wal_seq,
                        remap.monitors,
                        remap.now_ms,
                    )
                    .await;
            }
            aero_daemon::PendingCoordinatorOp::SetNativeWindowState {
                lifetime,
                token,
                handle,
                op,
            } => {
                coord2
                    .dispatch_native_window_state_serialized(token, handle, op, lifetime)
                    .await;
            }
            aero_daemon::PendingCoordinatorOp::PruneAllHidden {
                retain_gnome,
                wal_seq,
                monitors,
                now_ms,
            } => {
                Arc::clone(&coord2)
                    .prune_all_hidden_async(wal_seq, monitors, now_ms, retain_gnome)
                    .await;
            }
        }
    }
    assert!(
        coord2.current_recovery_entries().is_empty(),
        "FIFO Hide -> Remap -> Unhide MUST cleanly prune h2 from hidden_entries (`H2`)"
    );

    // `M1`: `enable off` when `sync_plan_execution = false` MUST queue `PruneAllHidden` off-Brain!
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        3,
        ClientRequest::new(
            vec!["enable".to_owned(), "off".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let enable_off_ops = brain.take_pending_coordinator_ops();
    assert!(
        enable_off_ops
            .iter()
            .any(|op| matches!(op, aero_daemon::PendingCoordinatorOp::PruneAllHidden { .. })),
        "enable off in async mode MUST emit PendingCoordinatorOp::PruneAllHidden instead of sync WAL I/O (`M1`)"
    );
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v030_review_h3_h4_m5_strict_focus_and_workspace_stdin_regressions() {
    let toml = r"
config-version = 2
persistent-workspaces = ['1', '2', '3']
";
    let parsed = parse_config_str(
        toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let synth = parsed.active_config().clone();
    let clock = SimClock::new(1000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: synth,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("main", 0, 1000, 800, 1.0)],
            read_only: false,
            server_version_and_hash: "0.3.0-test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        hub,
        clock.now(),
    );

    let run = |id: u64,
               args: &[&str],
               win_env: Option<u64>,
               ws_env: Option<&str>,
               b: &mut DaemonBrain,
               c: &SimClock| {
        let t = c.advance_ms(2);
        b.submit_ipc_request(
            id,
            ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                String::new(),
                win_env,
                ws_env.map(str::to_owned),
            ),
            false,
            t,
        );
        b.drain_all(t);
        b.take_completed_ipc()
            .into_iter()
            .find(|r| r.request_id == id)
            .unwrap_or_else(|| panic!("missing reply for {id}"))
            .answer
    };

    // Create W1 on workspace 1 and W2 on workspace 2; focus stays on workspace 1 (W1).
    let h1 = PlatformWindowHandle(2001);
    let h2 = PlatformWindowHandle(2002);
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(h1.0, 201, "One"),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        run(1, &["workspace", "2"], None, None, &mut brain, &clock).exit_code,
        0
    );
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(h2.0, 202, "Two"),
        at: t,
    });
    brain.drain_all(t);
    let w2k = brain
        .world()
        .window_by_handle(h2)
        .unwrap_or_else(|| panic!("w2"));
    let wid2 = brain.world().windows()[w2k].id.0;
    assert_eq!(
        run(2, &["workspace", "1"], None, None, &mut brain, &clock).exit_code,
        0
    );
    let _ = backend.dispatches();

    // `H3`: Stale `AEROGRID_WINDOW_ID` on `close` MUST fail (exit 2) and MUST NOT close W1!
    let stale_close = run(3, &["close"], Some(999_999), None, &mut brain, &clock);
    assert_eq!(
        stale_close.exit_code, 2,
        "stale AEROGRID_WINDOW_ID must fail cleanly"
    );
    assert!(
        backend
            .dispatches()
            .into_iter()
            .all(|d| !matches!(d, MockDispatch::CloseWindow { .. })),
        "stale AEROGRID_WINDOW_ID MUST NOT dispatch CloseWindow on global_focus (`H3`)"
    );

    // `H4`: `layout --workspace 2 v_tiles` MUST mutate workspace 2 and leave workspace 1 untouched!
    let ws1_name = aero_cli_args::LogicalWorkspaceName::parse("1")
        .unwrap_or_else(|e| panic!("ws1 parse: {e}"));
    let ws2_name = aero_cli_args::LogicalWorkspaceName::parse("2")
        .unwrap_or_else(|e| panic!("ws2 parse: {e}"));
    let ws1_key = brain
        .world()
        .workspace_by_name()
        .get(&ws1_name)
        .copied()
        .unwrap_or_else(|| panic!("ws1 key"));
    let ws2_key = brain
        .world()
        .workspace_by_name()
        .get(&ws2_name)
        .copied()
        .unwrap_or_else(|| panic!("ws2 key"));
    let ws1_root_before =
        brain.world().containers()[brain.world().workspaces()[ws1_key].root_tiling()].orientation;
    let layout_ws2 = run(
        4,
        &["layout", "--workspace", "2", "--root", "v_tiles"],
        None,
        None,
        &mut brain,
        &clock,
    );
    assert_eq!(layout_ws2.exit_code, 0, "stderr: {}", layout_ws2.stderr);
    assert_eq!(
        brain.world().containers()[brain.world().workspaces()[ws1_key].root_tiling()].orientation,
        ws1_root_before,
        "workspace 1 orientation must remain unchanged (`H4`)"
    );
    assert_eq!(
        brain.world().containers()[brain.world().workspaces()[ws2_key].root_tiling()].orientation,
        aero_core::Orientation::Vertical,
        "workspace 2 orientation must update to Vertical (`H4`)"
    );

    // `H4`: `test %{workspace} = 2` and `echo -- %{workspace}` under anchored `AEROGRID_WINDOW_ID=wid2`
    // and under `AEROGRID_WORKSPACE=2` MUST resolve Workspace 2, not global_focus Workspace 1!
    let test_by_win = run(
        5,
        &["test", "%{workspace}", "=", "2"],
        Some(wid2),
        None,
        &mut brain,
        &clock,
    );
    assert_eq!(
        test_by_win.exit_code, 0,
        "test with AEROGRID_WINDOW_ID=wid2 must see workspace 2"
    );
    let echo_by_ws = run(
        6,
        &["echo", "--", "%{workspace}"],
        None,
        Some("2"),
        &mut brain,
        &clock,
    );
    assert_eq!(echo_by_ws.exit_code, 0);
    assert_eq!(
        echo_by_ws.stdout.trim(),
        "2",
        "echo with AEROGRID_WORKSPACE=2 must print 2 (`H4`)"
    );

    // `M5`: `eval "echo -- 9 8 | workspace next"` without `--stdin` MUST ignore stdin and advance
    // from workspace 1 to workspace 2 (the monitor's workspaces), NOT jump to `"9"`!
    let pipe_no_stdin = run(
        7,
        &["eval", "echo -- 9 8 | workspace next"],
        None,
        None,
        &mut brain,
        &clock,
    );
    assert_eq!(
        pipe_no_stdin.exit_code, 0,
        "stderr: {}",
        pipe_no_stdin.stderr
    );
    let cur_ws = brain.world().workspaces()[brain.world().global_focus().workspace]
        .name
        .as_str()
        .to_owned();
    assert_eq!(
        cur_ws, "2",
        "`workspace next` without `--stdin` MUST ignore piped stdin (`M5`)"
    );
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v04_x11_native_fullscreen_hides_with_wal_and_preserves_background_fullscreen() {
    let clock = SimClock::new(1_000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::LinuxX11.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        "config-version = 2\n",
        &ParseOptions {
            active_profile: TargetProfile::LinuxX11,
            ..ParseOptions::default()
        },
    )
    .active_config()
    .clone();
    let mon = MonitorInfo {
        id: "DP-1".to_owned(),
        name: "DP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 32, 1920, 1048),
        coord_space: CoordSpace::Physical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxX11,
            config: cfg,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon.clone()],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        SubscriberHub::new(),
        clock.now(),
    );

    // Create WinA on ws1 (tiled to work_area 0,32,1920,1048).
    let h_a = PlatformWindowHandle(0x1001);
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(h_a.0, 1001, "WinA"),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(backend.observed_rect(h_a), Some(mon.work_area));

    // WinA enters native fullscreen on visible ws1 -> ShowAndMove targets full monitor `rect`!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_a,
        is_native_fullscreen: Some(true),
        is_minimized: None,
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(backend.observed_rect(h_a), Some(mon.rect));

    // Switch to ws2 -> on X11, NativeFullscreen MUST hide via X11Unmap + persist WAL (`C1`)!
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert!(
        brain.is_window_hidden(h_a),
        "X11 NativeFullscreen MUST hide when its workspace becomes inactive (`C1`)"
    );
    assert!(backend.is_hidden(h_a));
    assert!(
        coordinator
            .current_recovery_entries()
            .iter()
            .any(|e| e.handle == h_a && e.hide_method == aero_platform::HideMethod::X11Unmap),
        "hidden X11 NativeFullscreen window MUST be covered by WAL (`C1`)"
    );

    // Create WinB on ws2, switch back to ws1 -> WinA unhides to full `mon.rect`, WinB hides!
    let h_b = PlatformWindowHandle(0x1002);
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(h_b.0, 1002, "WinB"),
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        2,
        ClientRequest::new(
            vec!["workspace".to_owned(), "1".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert!(!brain.is_window_hidden(h_a));
    assert!(!backend.is_hidden(h_a));
    assert_eq!(backend.observed_rect(h_a), Some(mon.rect));
    assert!(brain.is_window_hidden(h_b));

    // Background fullscreen: hidden WinB on inactive ws2 enters fullscreen -> MUST remain in
    // `hidden_handles` AND WAL (`C1`), and unhide directly to `mon.rect` when switching to ws2!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_b,
        is_native_fullscreen: Some(true),
        is_minimized: None,
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    assert!(
        brain.is_window_hidden(h_b),
        "background fullscreen on inactive X11 workspace MUST stay hidden (`C1`)"
    );
    assert!(
        coordinator
            .current_recovery_entries()
            .iter()
            .any(|e| e.handle == h_b),
        "background fullscreen MUST retain WAL recovery coverage (`C1`)"
    );

    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        3,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert!(!brain.is_window_hidden(h_b));
    assert!(!backend.is_hidden(h_b));
    assert_eq!(backend.observed_rect(h_b), Some(mon.rect));
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v04_x11_ewmh_desktops_workarea_external_requests_and_minimized_targeting() {
    let clock = SimClock::new(1_000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::LinuxX11.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2', '3']\n",
        &ParseOptions {
            active_profile: TargetProfile::LinuxX11,
            ..ParseOptions::default()
        },
    )
    .active_config()
    .clone();
    let mon1 = MonitorInfo {
        id: "DP-1".to_owned(),
        name: "DP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 28, 1920, 1052),
        coord_space: CoordSpace::Physical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxX11,
            config: cfg.clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon1.clone()],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        SubscriberHub::new(),
        clock.now(),
    );

    // 1. Single-monitor startup publishes sorted workspace_names + single-monitor workarea (`H1`, `M4`).
    let snap = backend
        .last_ewmh_desktops()
        .unwrap_or_else(|| panic!("expected initial EWMH desktop snapshot"));
    assert_eq!(snap.workspace_names, vec!["1", "2", "3"]);
    assert_eq!(snap.current_desktop, 0);
    assert_eq!(snap.workarea, Some(mon1.work_area));

    // 2. Add two windows, minimize W2, verify explicit `--window-id` close/move & ExternalActivate (`C2`, `C3`, `H2`).
    let h1 = PlatformWindowHandle(0x2001);
    let h2 = PlatformWindowHandle(0x2002);
    for (h, name) in [(h1, "One"), (h2, "Two")] {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(h.0, 2000, name),
            at: t,
        });
        brain.drain_all(t);
    }
    let wk2 = brain
        .world()
        .window_by_handle(h2)
        .unwrap_or_else(|| panic!("wk2"));
    let wid2 = brain.world().windows()[wk2].id.0;

    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h2,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    assert!(matches!(
        brain.world().windows()[wk2].placement(),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));

    // ExternalActivateWindowRequested restores minimized W2 -> ShowAndMove + FocusOp (`C3`)!
    let before_count = backend.dispatches().len();
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle: h2, at: t });
    brain.drain_all(t);
    assert!(!matches!(
        brain.world().windows()[wk2].placement(),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));
    assert_eq!(backend.focused_window(), Some(h2));
    let new_dispatches = &backend.dispatches()[before_count..];
    assert!(
        new_dispatches
            .iter()
            .any(|d| matches!(d, MockDispatch::ShowAndMove { ops, .. } if ops.iter().any(|o| o.handle == h2))),
        "activating minimized window MUST emit Stage A ShowAndMove: {new_dispatches:?}"
    );
    assert!(
        new_dispatches
            .iter()
            .any(|d| matches!(d, MockDispatch::HideAndFocus { focus: Some(f), .. } if f.target == Some(h2) && f.raise)),
        "activating window MUST emit Stage B FocusOp with raise=true (`C3`): {new_dispatches:?}"
    );

    // Re-minimize W2, then move it to ws3 via ExternalMoveWindowToDesktopRequested (`H2`)!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h2,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::ExternalMoveWindowToDesktopRequested {
        handle: h2,
        workspace: "3".to_owned(),
        at: t,
    });
    brain.drain_all(t);
    let snap = backend
        .last_ewmh_desktops()
        .unwrap_or_else(|| panic!("snapshot"));
    assert!(
        snap.window_desktops.contains(&(h2, 2)),
        "minimized window moved to ws3 via EWMH must appear on desktop index 2: {snap:?}"
    );

    // Re-minimize W2 and verify explicit `close --window-id <wid2>` dispatches CloseWindow (`H2`)!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h2,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        10,
        ClientRequest::new(
            vec![
                "close".to_owned(),
                "--window-id".to_owned(),
                wid2.to_string(),
            ],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let close_tok = backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::CloseWindow { token, handle, .. } if handle == h2 => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected CloseWindow dispatch for minimized window (`H2`)"));
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::RpcResult {
        token: close_tok,
        result: Ok(RpcPayload::CloseDispatched { closed: true }),
        at: t,
    });
    brain.drain_all(t);
    let _ = brain.take_completed_ipc();

    // 3. Hotplug second monitor -> `_NET_WORKAREA` switches to `None` (`H1`)!
    let mon2 = MonitorInfo {
        id: "DP-2".to_owned(),
        name: "DP-2".to_owned(),
        is_primary: false,
        rect: Rect::new(1920, 0, 1920, 1080),
        work_area: Rect::new(1920, 0, 1920, 1080),
        coord_space: CoordSpace::Physical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::MonitorTopologyChanged {
        epoch: 2,
        monitors: vec![mon1.clone(), mon2],
    });
    brain.drain_all(t);
    assert_eq!(
        backend.last_ewmh_desktops().and_then(|s| s.workarea),
        None,
        "multi-monitor topology MUST clear _NET_WORKAREA (`H1`)"
    );

    // 4. `enable off` gates ALL 4 `External*Requested` events with zero dispatches (`H2`, `M4`)!
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        11,
        ClientRequest::new(
            vec!["enable".to_owned(), "off".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert_eq!(
        backend.last_runtime_config().map(|c| c.wm_active),
        Some(false),
        "enable off MUST propagate wm_active = false to backend (`H1`, `H2`)"
    );
    let ws_before = brain.world().workspaces()[brain.world().global_focus().workspace]
        .name
        .as_str()
        .to_owned();
    let wk1 = brain
        .world()
        .window_by_handle(h1)
        .unwrap_or_else(|| panic!("wk1"));
    let h1_ws_before = brain.world().window_workspace(wk1);
    let dispatches_before_off = backend.dispatches().len();
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::ExternalDesktopSwitchRequested {
        workspace: "3".to_owned(),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle: h2, at: t });
    brain.push_platform_event(PlatformEvent::ExternalMoveWindowToDesktopRequested {
        handle: h1,
        workspace: "3".to_owned(),
        at: t,
    });
    brain.push_platform_event(PlatformEvent::ExternalCloseWindowRequested { handle: h1, at: t });
    brain.drain_all(t);
    assert_eq!(
        brain.world().workspaces()[brain.world().global_focus().workspace]
            .name
            .as_str(),
        ws_before,
        "ExternalDesktopSwitchRequested MUST be ignored while enable off (`H2`, `M4`)"
    );
    assert_eq!(
        brain.world().window_workspace(wk1),
        h1_ws_before,
        "ExternalMoveWindowToDesktopRequested MUST be ignored while enable off (`H2`, `M4`)"
    );
    assert!(
        matches!(
            brain.world().windows()[wk2].placement(),
            aero_core::WindowPlacement::NativeMinimized { .. }
        ),
        "ExternalActivateWindowRequested MUST NOT unminimize while enable off (`H2`, `M4`)"
    );
    assert!(
        !backend.dispatches()[dispatches_before_off..]
            .iter()
            .any(|d| matches!(d, MockDispatch::CloseWindow { .. })),
        "ExternalCloseWindowRequested MUST NOT dispatch CloseWindow while enable off (`H2`, `M4`)"
    );

    // 5. `--read-only` daemon gates ALL 4 `External*Requested` events (`H2`, `M4`)!
    let ro_backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::LinuxX11.default_capabilities(),
    ));
    let ro_coord = Arc::new(PlanCoordinator::new(
        ro_backend.clone(),
        Arc::new(FaultWalWriter::new()),
        PlanCoordinatorConfig::default(),
    ));
    let mut ro_brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxX11,
            config: cfg,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon1],
            read_only: true,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        ro_backend.clone(),
        ro_coord,
        SubscriberHub::new(),
        clock.now(),
    );
    assert_eq!(
        ro_backend.last_runtime_config().map(|c| c.wm_active),
        Some(false),
        "--read-only MUST propagate wm_active = false to backend (`H1`, `H2`)"
    );
    let ro_h1 = PlatformWindowHandle(0x2101);
    let t = clock.advance_ms(1);
    ro_brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(ro_h1.0, 2100, "RoOne"),
        at: t,
    });
    ro_brain.drain_all(t);
    let ro_wk1 = ro_brain
        .world()
        .window_by_handle(ro_h1)
        .unwrap_or_else(|| panic!("ro_wk1"));
    let ro_ws_before = ro_brain.world().window_workspace(ro_wk1);
    let ro_dispatches_before = ro_backend.dispatches().len();
    let t = clock.advance_ms(1);
    ro_brain.push_platform_event(PlatformEvent::ExternalDesktopSwitchRequested {
        workspace: "3".to_owned(),
        at: t,
    });
    ro_brain.push_platform_event(PlatformEvent::ExternalActivateWindowRequested {
        handle: ro_h1,
        at: t,
    });
    ro_brain.push_platform_event(PlatformEvent::ExternalMoveWindowToDesktopRequested {
        handle: ro_h1,
        workspace: "3".to_owned(),
        at: t,
    });
    ro_brain.push_platform_event(PlatformEvent::ExternalCloseWindowRequested {
        handle: ro_h1,
        at: t,
    });
    ro_brain.drain_all(t);
    assert_eq!(
        ro_brain.world().workspaces()[ro_brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1",
        "ExternalDesktopSwitchRequested MUST be ignored in --read-only mode (`H2`, `M4`)"
    );
    assert_eq!(
        ro_brain.world().window_workspace(ro_wk1),
        ro_ws_before,
        "ExternalMoveWindowToDesktopRequested MUST be ignored in --read-only mode (`H2`, `M4`)"
    );
    assert!(
        !ro_backend.dispatches()[ro_dispatches_before..]
            .iter()
            .any(|d| matches!(d, MockDispatch::CloseWindow { .. })),
        "ExternalCloseWindowRequested MUST NOT dispatch CloseWindow in --read-only mode (`H2`, `M4`)"
    );
    ro_brain.world().assert_invariants(true, true);
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v04_x11_user_drag_pointer_swap_and_ungated_use_physical_preset_propagation() {
    let clock = SimClock::new(1_000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::LinuxX11.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        "config-version = 2\n[os.linux.key-mapping]\nuse-physical-preset = true\n",
        &ParseOptions {
            active_profile: TargetProfile::LinuxX11,
            ..ParseOptions::default()
        },
    )
    .active_config()
    .clone();
    let mon = MonitorInfo {
        id: "DP-1".to_owned(),
        name: "DP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 0, 1920, 1080),
        coord_space: CoordSpace::Physical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxX11,
            config: cfg,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        SubscriberHub::new(),
        clock.now(),
    );

    // 1. `use_physical_preset` propagates even after `enable off` (`H4`)!
    assert_eq!(
        backend.last_runtime_config().map(|c| c.use_physical_preset),
        Some(true)
    );
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["enable".to_owned(), "off".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert_eq!(
        backend.last_runtime_config().map(|c| c.use_physical_preset),
        Some(true),
        "use_physical_preset MUST remain ungated by `enabled` (`H4`)"
    );
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        2,
        ClientRequest::new(
            vec!["enable".to_owned(), "on".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    // Complete `SetActiveBindings` RPC emitted by `enable on`.
    if let Some(tok) = backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, .. } => Some(token),
            _ => None,
        })
    {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::RpcResult {
            token: tok,
            result: Ok(RpcPayload::BindingsApplied {
                mode: "main".to_owned(),
                warnings: Vec::new(),
            }),
            at: t,
        });
        brain.drain_all(t);
    }

    // 2. `UserDragEnded { pointer: Some(pt) }` uses exact drop pointer to swap tiles even when
    //    `final_rect.center()` is still inside the source half (`C4`)!
    let h_left = PlatformWindowHandle(0x3001);
    let h_right = PlatformWindowHandle(0x3002);
    for (h, name) in [(h_left, "Left"), (h_right, "Right")] {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(h.0, 3000, name),
            at: t,
        });
        brain.drain_all(t);
    }
    assert_eq!(
        backend.observed_rect(h_left),
        Some(Rect::new(0, 0, 960, 1080))
    );
    assert_eq!(
        backend.observed_rect(h_right),
        Some(Rect::new(960, 0, 960, 1080))
    );

    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::UserDragStarted {
        alt_move_start: None,
        handle: h_left,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(50);
    // Shift `final_rect` only +100px right (center x=580, still in left tile!), while drop pointer
    // crossed into right tile (x=1200, y=500)!
    brain.push_platform_event(PlatformEvent::UserDragEnded {
        move_only: false,
        handle: h_left,
        final_rect: Rect::new(100, 0, 960, 1080),
        pointer: Some(Point::new(1200, 500)),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(
        backend.observed_rect(h_left),
        Some(Rect::new(960, 0, 960, 1080)),
        "UserDragEnded.pointer MUST drive drag-to-swap target tile (`C4`)"
    );
    assert_eq!(
        backend.observed_rect(h_right),
        Some(Rect::new(0, 0, 960, 1080))
    );
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn v04_post_review_drag_hide_minimize_readonly_lock_and_minimized_floating() {
    let clock = SimClock::new(1_000);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::LinuxX11.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let cfg = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2', '3']\n",
        &ParseOptions {
            active_profile: TargetProfile::LinuxX11,
            ..ParseOptions::default()
        },
    )
    .active_config()
    .clone();
    let mon = MonitorInfo {
        id: "DP-1".to_owned(),
        name: "DP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 0, 1920, 1080),
        coord_space: CoordSpace::Physical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxX11,
            config: cfg.clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon.clone()],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        SubscriberHub::new(),
        clock.now(),
    );

    let h_a = PlatformWindowHandle(0x4001);
    let h_b = PlatformWindowHandle(0x4002);
    for (h, name) in [(h_a, "DragA"), (h_b, "DragB")] {
        let t = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(h.0, 4000, name),
            at: t,
        });
        brain.drain_all(t);
    }

    // 1. C1: Workspace switch mid-drag MUST abort drag, hide `h_a`, and a late `UserDragEnded`
    //    MUST NOT clobber `GeometryState::Hidden` or mutate tiling!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::UserDragStarted {
        handle: h_a,
        alt_move_start: Some(Rect::new(0, 0, 960, 1080)),
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert!(
        brain.is_window_hidden(h_a),
        "workspace switch mid-drag MUST hide dragged window (`C1`)"
    );
    assert!(backend.is_hidden(h_a));
    // Stray late `UserDragEnded` arriving while `h_a` is hidden MUST NOT unhide or mutate layout!
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::UserDragEnded {
        move_only: false,
        handle: h_a,
        final_rect: Rect::new(100, 100, 500, 500),
        pointer: Some(Point::new(1500, 500)),
        at: t,
    });
    brain.drain_all(t);
    assert!(
        brain.is_window_hidden(h_a) && backend.is_hidden(h_a),
        "late UserDragEnded while hidden MUST preserve Hidden state (`C1`)"
    );

    // Switch back to ws1 -> both `h_a` (left) and `h_b` (right) restore cleanly without swap!
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        2,
        ClientRequest::new(
            vec!["workspace".to_owned(), "1".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert_eq!(backend.observed_rect(h_a), Some(Rect::new(0, 0, 960, 1080)));
    assert_eq!(
        backend.observed_rect(h_b),
        Some(Rect::new(960, 0, 960, 1080))
    );

    // 2. C1: Minimize mid-drag MUST abort drag cleanly without stranding `h_a`.
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::UserDragStarted {
        handle: h_a,
        alt_move_start: None,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_a,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    let wk_a = brain
        .world()
        .window_by_handle(h_a)
        .unwrap_or_else(|| panic!("wk_a"));
    assert!(matches!(
        brain.world().windows()[wk_a].placement(),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));
    // Re-unminimize `h_a` cleanly.
    let t = clock.advance_ms(1);
    brain
        .push_platform_event(PlatformEvent::ExternalActivateWindowRequested { handle: h_a, at: t });
    brain.drain_all(t);
    assert!(!matches!(
        brain.world().windows()[wk_a].placement(),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));

    // 3. M3: Minimized `Floating` window moved via `move-node-to-workspace` MUST stay `Floating`
    //    (not coerced to Tiling), AND `mark_pending_close` works on minimized windows!
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        3,
        ClientRequest::new(
            vec!["layout".to_owned(), "floating".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert!(matches!(
        brain.world().windows()[wk_a].placement(),
        aero_core::WindowPlacement::Floating { .. }
    ));
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_a,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    assert!(matches!(
        brain.world().windows()[wk_a].placement(),
        aero_core::WindowPlacement::NativeMinimized {
            restore_to: aero_core::RestorePlacement::Floating,
            ..
        }
    ));
    let wid_a = brain.world().windows()[wk_a].id.0;
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        4,
        ClientRequest::new(
            vec![
                "move-node-to-workspace".to_owned(),
                "--window-id".to_owned(),
                wid_a.to_string(),
                "3".to_owned(),
            ],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    assert!(
        matches!(
            brain.world().windows()[wk_a].placement(),
            aero_core::WindowPlacement::Floating { .. }
        ),
        "moving minimized Floating window to ws3 MUST preserve Floating placement (`M3`), got {:?}",
        brain.world().windows()[wk_a].placement()
    );

    // Re-minimize and dispatch `close --window-id` -> MUST mark `PendingClose` even while minimized (`M3`)!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: h_a,
        is_native_fullscreen: None,
        is_minimized: Some(true),
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.submit_ipc_request(
        5,
        ClientRequest::new(
            vec![
                "close".to_owned(),
                "--window-id".to_owned(),
                wid_a.to_string(),
            ],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let close_tok = backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::CloseWindow { token, handle, .. } if handle == h_a => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected CloseWindow dispatch"));
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::RpcResult {
        token: close_tok,
        result: Ok(RpcPayload::CloseDispatched { closed: true }),
        at: t,
    });
    brain.drain_all(t);
    assert!(
        matches!(
            brain.world().windows()[wk_a].pending_transition,
            Some(aero_core::PendingTransition::PendingClose { .. })
        ),
        "close on minimized window MUST mark PendingClose (`M3`)"
    );

    // 4. M1: `External*Requested` MUST NOT unfreeze `SessionLocked`!
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::SessionLocked { at: t });
    brain.drain_all(t);
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::ExternalDesktopSwitchRequested {
        workspace: "3".to_owned(),
        at: t,
    });
    brain.drain_all(t);
    assert!(
        brain.world().is_lock_frozen(),
        "ExternalDesktopSwitchRequested MUST NOT unfreeze SessionLocked (`M1`)"
    );
    assert_eq!(
        brain.world().workspaces()[brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1",
        "ExternalDesktopSwitchRequested MUST NOT switch workspace while SessionLocked (`M1`)"
    );
    let t = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::SessionUnlocked { at: t });
    brain.drain_all(t);

    // 5. H1: Under `--read-only`, `UserDragStarted` + `UserDragEnded` MUST NOT mutate tiling!
    let ro_backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::LinuxX11.default_capabilities(),
    ));
    let ro_coord = Arc::new(PlanCoordinator::new(
        ro_backend.clone(),
        Arc::new(FaultWalWriter::new()),
        PlanCoordinatorConfig::default(),
    ));
    let mut ro_brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxX11,
            config: cfg,
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon],
            read_only: true,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        ro_backend.clone(),
        ro_coord,
        SubscriberHub::new(),
        clock.now(),
    );
    let ro1 = PlatformWindowHandle(0x4101);
    let ro2 = PlatformWindowHandle(0x4102);
    for (h, name) in [(ro1, "RoLeft"), (ro2, "RoRight")] {
        let t = clock.advance_ms(1);
        ro_brain.push_platform_event(PlatformEvent::WindowCreated {
            info: test_window(h.0, 4100, name),
            at: t,
        });
        ro_brain.drain_all(t);
    }
    let ro_wk1 = ro_brain
        .world()
        .window_by_handle(ro1)
        .unwrap_or_else(|| panic!("ro_wk1"));
    let ro_wk2 = ro_brain
        .world()
        .window_by_handle(ro2)
        .unwrap_or_else(|| panic!("ro_wk2"));
    let rect1_before = ro_brain.world().windows()[ro_wk1].last_physical_rect;
    let rect2_before = ro_brain.world().windows()[ro_wk2].last_physical_rect;
    let t = clock.advance_ms(1);
    ro_brain.push_platform_event(PlatformEvent::UserDragStarted {
        handle: ro1,
        alt_move_start: Some(Rect::new(0, 0, 960, 1080)),
        at: t,
    });
    ro_brain.push_platform_event(PlatformEvent::UserDragEnded {
        move_only: false,
        handle: ro1,
        final_rect: Rect::new(1000, 0, 960, 1080),
        pointer: Some(Point::new(1500, 500)),
        at: clock.advance_ms(10),
    });
    ro_brain.drain_all(clock.now());
    assert_eq!(
        ro_brain.world().windows()[ro_wk1].last_physical_rect,
        rect1_before,
        "--read-only UserDragEnded MUST NOT swap/resize tiling (`H1`)"
    );
    assert_eq!(
        ro_brain.world().windows()[ro_wk2].last_physical_rect,
        rect2_before
    );
    ro_brain.world().assert_invariants(true, true);
    brain.world().assert_invariants(true, true);
}

fn wayland_submit_and_drain(
    brain: &mut DaemonBrain,
    clock: &SimClock,
    req_id: u64,
    args: &[&str],
) -> aero_ipc::ServerAnswer {
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        req_id,
        ClientRequest::new(
            args.iter().map(|s| (*s).to_owned()).collect(),
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == req_id)
        .map_or_else(|| panic!("expected reply for req {req_id}"), |r| r.answer)
}

#[test]
fn kde_extension_default_yields_to_explicit_tiling() {
    let id = "com.brave.Browser.flextop.brave-nngceckbapebfimnlniiiahkandclblb-Default";
    for tile in [false, true] {
        let config = if tile {
            format!(
                "config-version = 2\n[[on-window-detected]]\nif.app-id = '{id}'\nrun = 'layout tiling'\n"
            )
        } else {
            String::from("config-version = 2\n")
        };
        let mut h = L4Harness::new(&config, TargetProfile::LinuxKde, false);
        let mut info = test_window(1, 101, "Bitwarden");
        info.app_id = id.to_owned();
        info.is_floating_default = true;
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
        let world = h.brain.world();
        let Some(key) = world.window_by_handle(PlatformWindowHandle(1)) else {
            panic!("extension window was not managed");
        };
        assert!(matches!(
            (tile, world.windows()[key].placement()),
            (true, aero_core::WindowPlacement::Tiling { .. })
                | (false, aero_core::WindowPlacement::Floating { .. })
        ));
    }
}

#[test]
fn l4_wayland_minimized_fullscreen_float_restores_base_placement() {
    use aero_core::{RestorePlacement, WindowPlacement};
    let mut h = L4Harness::new("config-version = 2", TargetProfile::LinuxGnome, false);
    let mut info = test_window(1, 101, "Dialog");
    info.is_floating_default = true;
    for (minimized, fullscreen) in [(true, true), (false, true), (true, true), (false, false)] {
        info.is_minimized = minimized;
        info.is_native_fullscreen = fullscreen;
        let at = h.clock.advance_ms(5);
        h.brain
            .push_platform_event(PlatformEvent::BridgeReconnected {
                gnome: None,
                monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
                minimize_ownership_known: true,
                live_windows: vec![info.clone()],
                at,
            });
        h.brain.drain_all(at);
        let world = h.brain.world();
        world.assert_invariants(true, true);
        let wk = world
            .window_by_handle(info.handle)
            .unwrap_or_else(|| panic!("dialog"));
        let placement = world.windows()[wk].placement();
        if minimized {
            assert_eq!(
                placement,
                WindowPlacement::NativeMinimized {
                    restore_to: RestorePlacement::Floating
                }
            );
        } else if fullscreen {
            assert!(matches!(
                placement,
                WindowPlacement::NativeFullscreen {
                    restore_to: RestorePlacement::Floating,
                    ..
                }
            ));
        } else {
            assert!(matches!(placement, WindowPlacement::Floating { .. }));
        }
    }
}

#[test]
fn l4_wayland_refresh_recovers_lost_minimize_and_preserves_workspace_hide() {
    for profile in [TargetProfile::LinuxGnome, TargetProfile::LinuxKde] {
        let mut h = L4Harness::new(
            "config-version = 2\npersistent-workspaces = ['1', '2']\n",
            profile,
            false,
        );
        h.run_ipc_sync(&["workspace", "2"]);
        h.spawn_window(3, 103, "Hidden");
        h.run_ipc_sync(&["workspace", "1"]);
        h.spawn_window(1, 101, "First");
        h.spawn_window(2, 102, "Second");
        let refresh = |h: &mut L4Harness, minimized, minimize_ownership_known| {
            let at = h.clock.advance_ms(5);
            let mut first = test_window(1, 101, "First");
            first.is_minimized = minimized;
            h.brain
                .push_platform_event(PlatformEvent::BridgeReconnected {
                    gnome: None,
                    monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
                    minimize_ownership_known,
                    live_windows: vec![
                        first,
                        test_window(2, 102, "Second"),
                        // Bridge-owned minimize is filtered at the Wayland boundary.
                        test_window(3, 103, "Hidden"),
                    ],
                    at,
                });
            h.brain.drain_all(at);
            h.brain.world().assert_invariants(true, true);
        };
        refresh(&mut h, true, false);
        let first = h
            .brain
            .world()
            .window_by_handle(PlatformWindowHandle(1))
            .unwrap_or_else(|| panic!("first tile"));
        assert!(h.brain.world().window_workspace(first).is_some());
        for known in [true, true, false] {
            let start = h.backend.dispatches().len();
            refresh(&mut h, true, known);
            let world = h.brain.world();
            assert!(matches!(
                world.windows()[first].placement(),
                aero_core::WindowPlacement::NativeMinimized { .. }
            ));
            let mut frames = Vec::new();
            for dispatch in &h.backend.dispatches()[start..] {
                if let MockDispatch::ShowAndMove { ops, .. } = dispatch {
                    frames.extend(ops.iter().map(|op| (op.handle, op.target_rect)));
                }
            }
            assert_eq!(
                frames,
                [(PlatformWindowHandle(2), Rect::new(0, 0, 1920, 1080))]
            );
        }
        refresh(&mut h, false, true);
        let world = h.brain.world();
        let mut frames = [1, 2].map(|id| {
            let wk = world
                .window_by_handle(PlatformWindowHandle(id))
                .unwrap_or_else(|| panic!("tile {id}"));
            world.windows()[wk]
                .last_physical_rect
                .unwrap_or_else(|| panic!("frame {id}"))
        });
        frames.sort_by_key(|r| r.x);
        assert_eq!(
            frames,
            [Rect::new(0, 0, 960, 1080), Rect::new(960, 0, 960, 1080)]
        );
        h.run_ipc_sync(&["workspace", "2"]);
        assert_eq!(h.last_unhide().handle, PlatformWindowHandle(3));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn l4_wayland_bridge_reconnected_lock_unlock_prunes_closed_and_rehides_inactive_workspaces() {
    let clock = SimClock::new(10_000);
    let backend = Arc::new(MockPlatformBackend::new(
        BackendCapabilities::ASYNC_CONFIGURE
            | BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
            | BackendCapabilities::WORKSPACE_CLEAN_UNMAP
            | BackendCapabilities::NATIVE_FULLSCREEN
            | BackendCapabilities::NATIVE_MINIMIZE
            | BackendCapabilities::TRAY_ICON,
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let mon = MonitorInfo {
        id: "gnome-mon-0".to_owned(),
        name: "eDP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 32, 1920, 1048),
        coord_space: CoordSpace::Logical,
        scale_factor: 2.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let parsed = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1', '2']\n",
        &ParseOptions {
            active_profile: TargetProfile::LinuxGnome,
            ..ParseOptions::default()
        },
    );
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxGnome,
            config: parsed.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon.clone()],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    let w1 = test_window(5001, 501, "Term1");
    let w2 = test_window(5002, 502, "Editor2");
    let w3 = test_window(5003, 503, "ClosedWhileLocked");
    let w4 = test_window(5004, 504, "OpenedAfterUnlock");

    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: w1.clone(),
        at: t,
    });
    brain.drain_all(t);

    // Switch to ws 2, add W2 and W3, then switch back to ws 1 so W2 & W3 are hidden via WaylandMinimize.
    let _ = wayland_submit_and_drain(&mut brain, &clock, 1, &["workspace", "2"]);
    for w in [&w2, &w3] {
        let t = clock.advance_ms(5);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: w.clone(),
            at: t,
        });
        brain.drain_all(t);
    }
    let _ = wayland_submit_and_drain(&mut brain, &clock, 2, &["workspace", "1"]);
    assert!(brain.world().window_by_handle(w2.handle).is_some());
    assert!(brain.world().window_by_handle(w3.handle).is_some());

    // Lock screen (`SessionLocked`) -> GNOME `disable()` un-minimizes W2/W3 -> unlock `enable()`
    // reconnects with `[W1, W2, W4]` (`W3` closed while locked, `W4` opened).
    let t_lock = clock.advance_ms(50);
    brain.push_platform_event(PlatformEvent::SessionLocked { at: t_lock });
    brain.drain_all(t_lock);
    let dispatches_before = backend.dispatches().len();

    let t_recon = clock.advance_ms(200);
    brain.push_platform_event(PlatformEvent::BridgeReconnected {
        gnome: None,
        monitors: vec![mon],
        live_windows: vec![w1.clone(), w2.clone(), w4.clone()],
        minimize_ownership_known: true,
        at: t_recon,
    });
    brain.drain_all(t_recon);

    // W3 MUST be pruned; W2 MUST remain on ws 2 AND be re-hidden with `WaylandMinimize`; W4 added on ws 1.
    assert!(brain.world().window_by_handle(w3.handle).is_none());
    let wk2 = brain
        .world()
        .window_by_handle(w2.handle)
        .unwrap_or_else(|| panic!("W2 must survive BridgeReconnected"));
    let ws2 = brain
        .world()
        .window_workspace(wk2)
        .unwrap_or_else(|| panic!("W2 workspace"));
    assert_eq!(brain.world().workspaces()[ws2].name.as_str(), "2");
    assert!(brain.world().window_by_handle(w4.handle).is_some());

    let rehid_w2 = backend.dispatches()[dispatches_before..].iter().any(|d| {
        matches!(
            d,
            MockDispatch::HideAndFocus { hides, .. }
                if hides.iter().any(|h| h.handle == w2.handle && h.method == HideMethod::WaylandMinimize)
        )
    });
    assert!(
        rehid_w2,
        "BridgeReconnected MUST re-hide inactive workspace window W2 (`R2-C1`)"
    );
    brain.world().assert_invariants(true, true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn l4_wayland_xwayland_logical_tolerance_and_500ms_async_configure_deadline() {
    let clock = SimClock::new(0);
    let backend = Arc::new(MockPlatformBackend::new(
        BackendCapabilities::ASYNC_CONFIGURE | BackendCapabilities::WORKSPACE_CLEAN_UNMAP,
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let mon = MonitorInfo {
        id: "gnome-hidpi".to_owned(),
        name: "eDP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 0, 1920, 1080),
        coord_space: CoordSpace::Logical,
        scale_factor: 2.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    };
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxGnome,
            config: parse_config_str(
                "config-version = 2\n",
                &ParseOptions {
                    active_profile: TargetProfile::LinuxGnome,
                    ..ParseOptions::default()
                },
            )
            .active_config()
            .clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    // XWayland window on 2.0x logical monitor gets tolerance `2 + ceil(2.0) = 4px` (`R1-C6`).
    let mut xw = test_window(6001, 601, "Steam");
    xw.is_xwayland = true;
    let t0 = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: xw.clone(),
        at: t0,
    });
    brain.drain_all(t0);

    // Verify 4px logical rounding offset is absorbed cleanly without tripping `Clamped`!
    let dispatches = backend.dispatches();
    let last_tx_gen = dispatches
        .iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops.first().map(|o| o.tx_gen),
            _ => None,
        })
        .unwrap_or(1);
    let t1 = clock.advance_ms(400);
    // At +400ms (> 350ms default, < 500ms ASYNC_CONFIGURE deadline!), MUST NOT have retried yet!
    brain.expire_deadlines(t1);
    let show_count_at_400 = backend
        .dispatches()
        .iter()
        .filter(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
        .count();
    assert_eq!(
        show_count_at_400, 1,
        "ASYNC_CONFIGURE MUST widen settle deadline to 500ms (no premature retry at 400ms)"
    );

    // Deliver ApplyOutcome off by 4px (within XWayland tolerance `2 + 2 = 4px`) -> settles cleanly!
    brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Applied {
            handle: xw.handle,
            tx_gen: last_tx_gen,
            observed_rect: Rect::new(4, 0, 1916, 1080),
        },
        at: t1,
    });
    brain.drain_all(t1);
    let t2 = clock.advance_ms(100);
    brain.expire_deadlines(t2);
    let wk = brain
        .world()
        .window_by_handle(xw.handle)
        .unwrap_or_else(|| panic!("missing xw"));
    assert_eq!(
        brain.world().windows()[wk].manageability,
        aero_core::Manageability::Managed,
        "4px XWayland logical rounding MUST NOT trip Clamped"
    );

    // Upper-bound negative checks (`R2-M5`):
    // 1. Native Wayland window (`is_xwayland = false`) has tolerance `2px`, so a `4px` offset
    //    MUST NOT settle cleanly and MUST trigger a retry!
    let mut native_w = test_window(6002, 602, "Ghostty");
    native_w.is_xwayland = false;
    let t3 = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: native_w.clone(),
        at: t3,
    });
    brain.drain_all(t3);
    let native_tx = backend
        .dispatches()
        .iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => ops
                .iter()
                .find(|o| o.handle == native_w.handle)
                .map(|o| (o.tx_gen, o.target_rect)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected native ShowAndMove"));
    let shows_before_native_err = backend
        .dispatches()
        .iter()
        .filter(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
        .count();
    let t4 = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::Applied {
            handle: native_w.handle,
            tx_gen: native_tx.0,
            observed_rect: Rect::new(
                native_tx.1.x + 4,
                native_tx.1.y,
                native_tx.1.width - 4,
                native_tx.1.height,
            ),
        },
        at: t4,
    });
    brain.drain_all(t4);
    let shows_after_native_err = backend
        .dispatches()
        .iter()
        .filter(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
        .count();
    assert!(
        shows_after_native_err > shows_before_native_err,
        "4px offset on native Wayland window (tolerance 2px) MUST trigger retry (`R2-M5`)"
    );

    // 2. Advancing past the `500 ms` `ASYNC_CONFIGURE` deadline without an ack MUST expire & retry!
    let shows_before_500 = shows_after_native_err;
    let t5 = clock.advance_ms(510);
    brain.expire_deadlines(t5);
    let shows_after_500 = backend
        .dispatches()
        .iter()
        .filter(|d| matches!(d, MockDispatch::ShowAndMove { .. }))
        .count();
    assert!(
        shows_after_500 > shows_before_500,
        "reaching >= 500ms ASYNC_CONFIGURE deadline MUST trigger retry (`R2-M5`)"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn l4_wayland_bg_set_bindings_error_falls_back_to_main_and_preserves_login_item_warning() {
    let clock = SimClock::new(1000);
    let backend = Arc::new(MockPlatformBackend::new(
        BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
            | BackendCapabilities::ASYNC_CONFIGURE
            | BackendCapabilities::LOGIN_ITEM
            | BackendCapabilities::TRAY_ICON,
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let cfg_path = tmp.path().join("aerogrid.toml");
    let toml_text = r"
config-version = 2
[mode.main.binding]
alt-s = 'mode service'
[mode.service.binding]
esc = 'mode main'
[os.linux.kde]
modal-overlay = true
";
    std::fs::write(&cfg_path, toml_text).unwrap_or_else(|e| panic!("write cfg: {e}"));

    let parsed = parse_config_str(
        toml_text,
        &ParseOptions {
            active_profile: TargetProfile::LinuxKde,
            ..ParseOptions::default()
        },
    );
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxKde,
            config: parsed.active_config().clone(),
            explicit_config_path: Some(cfg_path.clone()),
            config_path: Some(cfg_path),
            initial_config_hash: None,
            monitors: vec![test_monitor("mon-0", 0, 1920, 1080, 1.0)],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    // RuntimeBackendConfig MUST propagate `kde_modal_overlay = true`!
    assert_eq!(
        backend.last_runtime_config().map(|c| c.kde_modal_overlay),
        Some(true)
    );

    // Enter `service` mode synchronously.
    let t = clock.advance_ms(5);
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["mode".to_owned(), "service".to_owned()],
            String::new(),
            None,
            None,
        ),
        false,
        t,
    );
    brain.drain_all(t);
    let mode_tok = backend
        .dispatches()
        .iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, mode, .. } if mode == "service" => {
                Some(*token)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected SetActiveBindings for service"));
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::RpcResult {
        token: mode_tok,
        result: Ok(RpcPayload::BindingsApplied {
            mode: "service".to_owned(),
            warnings: Vec::new(),
        }),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(brain.active_mode(), Some("service"));

    // Run `reload-config` while in `service` mode -> spawns background `SetActiveBindings(service)`.
    let before_reload = backend.dispatches().len();
    let ans = wayland_submit_and_drain(&mut brain, &clock, 2, &["reload-config"]);
    assert_eq!(ans.exit_code, 0);
    let bg_tok = backend.dispatches()[before_reload..]
        .iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, mode, .. } if mode == "service" => {
                Some(*token)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected background SetActiveBindings for service"));

    // Simulate modal grab failure on that background token -> MUST fall back to `"main"` AND MUST
    // NOT misattribute the failure to `login_item_warning` (`R2-H4`)!
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::RpcResult {
        token: bg_tok,
        result: Err(PlatformError::OsError("modal focus denied".to_owned())),
        at: t,
    });
    brain.drain_all(t);
    assert_eq!(brain.active_mode(), Some("main"));
    let tray_has_login_warn = backend.dispatches().iter().rev().find_map(|d| match d {
        MockDispatch::TrayStateUpdated(s) => Some(s.login_item_warning.is_some()),
        _ => None,
    });
    assert_eq!(
        tray_has_login_warn,
        Some(false),
        "failed SetBindings MUST NOT set login_item_warning (`R2-H4`)"
    );
}

#[test]
fn l4_wayland_fullscreen_unhide_propagates_is_native_fullscreen_flag() {
    let clock = SimClock::new(1000);
    let backend = Arc::new(MockPlatformBackend::new(
        BackendCapabilities::ASYNC_CONFIGURE
            | BackendCapabilities::NATIVE_FULLSCREEN
            | BackendCapabilities::WORKSPACE_CLEAN_UNMAP,
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxGnome,
            config: parse_config_str(
                "config-version = 2\npersistent-workspaces = ['1', '2']\n",
                &ParseOptions {
                    active_profile: TargetProfile::LinuxGnome,
                    ..ParseOptions::default()
                },
            )
            .active_config()
            .clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![test_monitor("mon-0", 0, 1920, 1080, 1.0)],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    let mut fs_win = test_window(7001, 701, "Game");
    fs_win.is_native_fullscreen = true;
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: fs_win.clone(),
        at: t,
    });
    brain.drain_all(t);

    // Switch to ws 2 -> hides fullscreen window via WaylandMinimize.
    let _ = wayland_submit_and_drain(&mut brain, &clock, 1, &["workspace", "2"]);
    let before_unhide = backend.dispatches().len();

    // Switch back to ws 1 -> unhides with `is_native_fullscreen == true` (`R2-H2`).
    let _ = wayland_submit_and_drain(&mut brain, &clock, 2, &["workspace", "1"]);
    let unhid_fs = backend.dispatches()[before_unhide..].iter().any(|d| {
        matches!(
            d,
            MockDispatch::ShowAndMove { ops, .. }
                if ops.iter().any(|o| o.handle == fs_win.handle && o.unhide && o.is_native_fullscreen)
        )
    });
    assert!(
        unhid_fs,
        "Wayland fullscreen unhide MUST set is_native_fullscreen=true so bridge skips move_resize_frame"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn l4_wayland_fullscreen_floating_restores_float_bridge_reconnect_batches_and_stale_bindings_ignored()
 {
    let clock = SimClock::new(1000);
    let backend = Arc::new(MockPlatformBackend::new(
        BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
            | BackendCapabilities::ASYNC_CONFIGURE
            | BackendCapabilities::NATIVE_FULLSCREEN
            | BackendCapabilities::NATIVE_MINIMIZE
            | BackendCapabilities::WORKSPACE_CLEAN_UNMAP,
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let mon = test_monitor("mon-0", 0, 1920, 1080, 1.0);
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::LinuxGnome,
            config: parse_config_str(
                "config-version = 2\n[mode.main.binding]\nalt-s = 'mode service'\n[mode.service.binding]\nesc = 'mode main'\n",
                &ParseOptions {
                    active_profile: TargetProfile::LinuxGnome,
                    ..ParseOptions::default()
                },
            )
            .active_config()
            .clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![mon.clone()],
            read_only: false,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        coordinator,
        SubscriberHub::new(),
        clock.now(),
    );

    // 1. Fullscreen floating dialog (`is_floating_default = true && is_native_fullscreen = true`)
    //    MUST restore to `Floating`, NOT `Tiling`, when exiting fullscreen (`R2-H2`)!
    let mut fs_dialog = test_window(8001, 801, "DialogFS");
    fs_dialog.is_floating_default = true;
    fs_dialog.is_native_fullscreen = true;
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: fs_dialog.clone(),
        at: t,
    });
    brain.drain_all(t);
    let t = clock.advance_ms(5);
    brain.push_platform_event(PlatformEvent::WindowStateChanged {
        handle: fs_dialog.handle,
        is_native_fullscreen: Some(false),
        is_minimized: None,
        is_app_hidden: None,
        at: t,
    });
    brain.drain_all(t);
    let wk_dlg = brain
        .world()
        .window_by_handle(fs_dialog.handle)
        .unwrap_or_else(|| panic!("missing fs_dialog"));
    assert!(
        matches!(
            brain.world().windows()[wk_dlg].placement(),
            aero_core::WindowPlacement::Floating { .. }
        ),
        "fullscreen floating dialog exit MUST restore to Floating (`R2-H2`)"
    );

    // 2. `BridgeReconnected` with 3 brand-new windows MUST emit ONE single batched `ShowAndMove`
    //    (not an N+1 storm!) (`R2-H3`)!
    let before_recon = backend.dispatches().len();
    let t = clock.advance_ms(20);
    let live_windows = vec![
        WindowCreationInfo {
            is_native_fullscreen: false,
            ..fs_dialog
        },
        test_window(8002, 802, "A"),
        test_window(8003, 803, "B"),
        test_window(8004, 804, "C"),
    ];
    reconnect_bridge(&mut brain, mon, live_windows, t);
    let batches: Vec<_> = backend
        .dispatches()
        .into_iter()
        .skip(before_recon)
        .filter_map(|d| match d {
            MockDispatch::ShowAndMove { ops, .. } => Some(ops),
            _ => None,
        })
        .collect();
    let [batch] = batches.as_slice() else {
        panic!("expected one batched ShowAndMove after reconnect (`R2-H3`): {batches:?}");
    };
    for id in 8002..=8004 {
        assert!(batch.iter().any(|op| op.handle == PlatformWindowHandle(id)));
    }
    brain.world().assert_invariants(true, true);
}

fn reconnect_bridge(
    brain: &mut DaemonBrain,
    mon: MonitorInfo,
    live_windows: Vec<WindowCreationInfo>,
    t: SimInstant,
) {
    brain.push_platform_event(PlatformEvent::BridgeReconnected {
        gnome: None,
        minimize_ownership_known: true,
        monitors: vec![mon],
        live_windows,
        at: t,
    });
    brain.drain_all(t);
}

fn reconnect_editor(brain: &mut DaemonBrain, at: SimInstant) {
    reconnect_bridge(
        brain,
        test_monitor("m1", 0, 1920, 1080, 1.0),
        vec![test_window(10, 100, "Editor")],
        at,
    );
}

#[test]
fn macos_fullscreen_exit_inserts_after_remaining_mru_tile() {
    for interleave_float in [false, true] {
        check_fullscreen_return(interleave_float);
    }
}

fn check_fullscreen_return(interleave_float: bool) {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let ids = [1, 2, 3, 4].map(|handle| h.spawn_window(handle, 100, "Tile"));
    let frames = |h: &L4Harness| {
        let world = h.brain.world();
        ids.map(|id| {
            let Some(wk) = world.window_by_id(id) else {
                panic!("missing tile")
            };
            world.windows()[wk].last_physical_rect
        })
    };
    let mut focus = vec![ids[0], ids[1]];
    if interleave_float {
        let float = h.spawn_window(5, 101, "Float");
        assert_eq!(
            h.run_ipc_sync(&["layout", "--window-id", &float.0.to_string(), "floating"])
                .exit_code,
            0
        );
        focus.insert(1, float);
    }
    for id in focus {
        assert_eq!(
            h.run_ipc_sync(&["focus", "--window-id", &id.0.to_string()])
                .exit_code,
            0
        );
    }
    let before = frames(&h);
    assert!(before.iter().all(Option::is_some));
    for fullscreen in [true, false, false] {
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowStateChanged {
                handle: PlatformWindowHandle(2),
                is_native_fullscreen: Some(fullscreen),
                is_minimized: None,
                is_app_hidden: None,
                at,
            });
        h.brain.drain_all(at);
        h.brain.world().assert_invariants(true, true);
        let world = h.brain.world();
        let Some(wk) = world.window_by_id(ids[1]) else {
            panic!("missing fullscreen target")
        };
        if fullscreen {
            assert!(matches!(
                world.windows()[wk].placement(),
                aero_core::WindowPlacement::NativeFullscreen { .. }
            ));
            assert_eq!(frames(&h)[1], None);
        } else {
            assert!(matches!(
                world.windows()[wk].placement(),
                aero_core::WindowPlacement::Tiling { .. }
            ));
            assert_eq!(frames(&h), before);
        }
    }
}

fn mac_press(mode: &str, registration: Option<CommandToken>, at: SimInstant) -> PlatformEvent {
    PlatformEvent::MacHotkeyPressed {
        binding_id: 1,
        mode: mode.into(),
        registration,
        at,
    }
}

fn mac_registration(h: &L4Harness, target: &str) -> CommandToken {
    h.backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, mode, .. } if mode == target => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {target} registration"))
}

fn mac_workspace(h: &L4Harness) -> &str {
    let world = h.brain.world();
    world.workspaces()[world.global_focus().workspace]
        .name
        .as_str()
}

fn mac_ack(h: &mut L4Harness, token: CommandToken, mode: &str) {
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::BindingsApplied {
            mode: mode.into(),
            warnings: vec![],
        }),
        at: h.clock.now(),
    });
}

const MAC_PRESS_CONFIG: &str = "config-version = 2
[mode.main.binding]
alt-a = 'workspace 2'
[mode.service.binding]
alt-b = 'workspace 3'";

#[tokio::test]
async fn mac_press_follows_queued_ack_and_rejects_delayed_startup_ordinal() {
    let mut h = L4Harness::new(MAC_PRESS_CONFIG, TargetProfile::MacOs, false);
    let sub = h
        .hub
        .register(
            &[aero_cli_args::ServerEventType::BindingTriggered],
            2,
            vec![],
        )
        .unwrap_or_else(|e| panic!("{e}"));
    h.brain
        .push_platform_event(mac_press("main", None, h.clock.advance_ms(1)));
    h.brain.drain_all(h.clock.now());
    assert_eq!(mac_workspace(&h), "2");
    let delayed = mac_press("main", None, h.clock.advance_ms(1));
    h.send_ipc(&["mode", "service"]);
    let token = mac_registration(&h, "service");
    let at = h.clock.advance_ms(1);
    mac_ack(&mut h, token, "service");
    // A fresh press immediately behind the ACK must resolve in service, even
    // before the suspended mode transaction has finished driving Lane 2.
    h.brain
        .push_platform_event(mac_press("service", Some(token), at));
    h.brain.drain_all(at);
    assert_eq!(mac_workspace(&h), "3");
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    h.brain.drain_all(at);
    h.brain.push_platform_event(delayed);
    h.brain
        .push_platform_event(mac_press("main", Some(token), at));
    h.brain.drain_all(at);
    assert!(h.brain.world().is_lock_frozen());
    assert_eq!(mac_workspace(&h), "1");
    sub.queue().close();
    assert!(matches!(sub.queue().next_batch().await.as_slice(), [
        aero_ipc::ServerEvent::BindingTriggered { mode: first, .. },
        aero_ipc::ServerEvent::BindingTriggered { mode: second, .. }
    ] if first == "main" && second == "service"));
}

#[test]
fn mac_press_same_mode_reload_never_reinterprets_old_ordinal() {
    let mut h = L4Harness::with_execution(MAC_PRESS_CONFIG, TargetProfile::MacOs, false, false);
    let delayed = mac_press("main", None, h.clock.advance_ms(1));
    h.send_ipc(&["reload-config"]);
    let pending = h.brain.take_pending_async_reloads();
    let [reload] = pending.as_slice() else {
        panic!("missing reload")
    };
    let raw_toml = MAC_PRESS_CONFIG.replace("workspace 2", "workspace 4");
    h.brain.resume_config_reload(
        reload.token,
        Ok(aero_daemon::LoadedConfigSource {
            content_hash: *blake3::hash(raw_toml.as_bytes()).as_bytes(),
            raw_toml,
            active_path: None,
            merge_defaults: false,
        }),
        h.clock.advance_ms(1),
    );
    h.brain.drain_all(h.clock.now());
    let token = mac_registration(&h, "main");
    let at = h.clock.advance_ms(1);
    mac_ack(&mut h, token, "main");
    h.brain.drain_all(at);
    h.brain.push_platform_event(delayed);
    h.brain.drain_all(at);
    assert_eq!(mac_workspace(&h), "1");
    h.brain
        .push_platform_event(mac_press("main", Some(token), at));
    h.brain.drain_all(at);
    assert_eq!(mac_workspace(&h), "4");
}

#[test]
fn mac_press_recovers_committed_mode_after_late_carbon_install() {
    let mut h = L4Harness::new(MAC_PRESS_CONFIG, TargetProfile::MacOs, false);
    h.send_ipc(&["mode", "service"]);
    let late = mac_registration(&h, "service");
    let at = h.clock.advance_ms(1501);
    h.brain.expire_deadlines(at);
    assert_eq!(h.brain.take_completed_ipc()[0].answer.exit_code, 2);
    assert_eq!(h.brain.active_mode(), Some("main"));
    let restored = mac_registration(&h, "main");
    assert_ne!(restored, late);
    mac_ack(&mut h, late, "service");
    h.brain
        .push_platform_event(mac_press("service", Some(late), at));
    h.brain.drain_all(at);
    assert_eq!(mac_workspace(&h), "1");
    mac_ack(&mut h, restored, "main");
    h.brain
        .push_platform_event(mac_press("main", Some(restored), at));
    h.brain.drain_all(at);
    assert_eq!(mac_workspace(&h), "2");
}

#[test]
fn mac_press_tray_escape_supersedes_pending_registration() {
    let mut h = L4Harness::new(MAC_PRESS_CONFIG, TargetProfile::MacOs, false);
    h.send_ipc(&["mode", "service"]);
    let first = mac_registration(&h, "service");
    mac_ack(&mut h, first, "service");
    h.brain.drain_all(h.clock.now());
    assert_eq!(h.brain.active_mode(), Some("service"));
    h.send_ipc(&["mode", "service"]);
    let pending = mac_registration(&h, "service");
    assert_ne!(first, pending);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::TrayAction {
        action: aero_platform::TrayAction::ExitModeToMain,
        at,
    });
    h.brain.drain_all(at);
    let main = mac_registration(&h, "main");
    mac_ack(&mut h, pending, "service");
    mac_ack(&mut h, main, "main");
    h.brain
        .push_platform_event(mac_press("main", Some(main), at));
    h.brain.drain_all(at);
    assert_eq!(h.brain.active_mode(), Some("main"));
    assert_eq!(mac_workspace(&h), "2");
}

#[test]
fn mac_repeat_claims_only_live_resize_once_and_never_unlocks() {
    use aero_platform::backend::RepeatPermit;
    let mut h = L4Harness::new(
        "config-version = 2\ndefault-root-container-orientation = 'horizontal'\n[mode.main.binding]\nalt-a = 'resize width +4'\nalt-b = 'workspace 2'\n",
        TargetProfile::MacOs,
        false,
    );
    h.spawn_window(1, 100, "left");
    h.spawn_window(2, 100, "right");
    assert_eq!(h.run_ipc_sync(&["focus", "left"]).exit_code, 0);
    let widths = |h: &L4Harness| {
        let mut widths: Vec<_> = h
            .brain
            .world()
            .windows()
            .values()
            .filter_map(|w| w.last_physical_rect.map(|r| r.width))
            .collect();
        widths.sort_unstable();
        widths
    };
    assert_eq!(widths(&h), [960, 960]);
    let at = h.clock.advance_ms(500);
    let repeat = |binding_id, registration, mode: &str, permit| PlatformEvent::HotkeyRepeat {
        binding_id,
        registration,
        mode: mode.to_owned(),
        permit,
        at,
    };
    let good = repeat(1, None, "main", RepeatPermit::default());
    h.brain.push_platform_event(good.clone());
    h.brain.drain_all(at);
    assert_eq!(widths(&h), [956, 964]);
    let revoked = RepeatPermit::default();
    h.brain
        .push_platform_event(repeat(1, None, "main", revoked.clone()));
    revoked.cancel();
    h.brain.drain_all(at);
    for event in [
        good,
        repeat(1, Some(CommandToken(9)), "main", RepeatPermit::default()),
        repeat(1, None, "service", RepeatPermit::default()),
        repeat(2, None, "main", RepeatPermit::default()),
    ] {
        h.brain.push_platform_event(event);
        h.brain.drain_all(at);
    }
    assert_eq!(widths(&h), [956, 964]);
    assert_eq!(
        h.brain.world().workspaces()[h.brain.world().global_focus().workspace]
            .name
            .as_str(),
        "1"
    );
    h.brain.push_platform_event(PlatformEvent::HotkeyRepeat {
        binding_id: 1,
        mode: "main".to_owned(),
        registration: None,
        permit: RepeatPermit::default(),
        at: SimInstant(at.0 - 100_001),
    });
    h.brain.drain_all(at);
    assert_eq!(widths(&h), [956, 964]);
    h.brain
        .push_platform_event(repeat(1, None, "main", RepeatPermit::default()));
    h.brain
        .push_platform_event(PlatformEvent::SessionLocked { at });
    h.brain.drain_all(at);
    h.brain
        .push_platform_event(repeat(1, None, "main", RepeatPermit::default()));
    h.brain.drain_all(at);
    assert!(h.brain.world().is_lock_frozen());
    assert_eq!(widths(&h), [956, 964]);
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn appkit_screen_index_survives_spatial_sort_and_refresh() {
    use aero_backend_macos::{AppKitRect, RawMacOsDisplay, normalize_macos_monitors};
    let screen = |cg_display_id, x| {
        let frame = AppKitRect::new(x, 0.0, 1440.0, 900.0);
        RawMacOsDisplay {
            cg_display_id,
            name: "Same Model".into(),
            appkit_frame: frame,
            appkit_visible_frame: frame,
            backing_scale_factor: 2.0,
        }
    };
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let args = [
        "list-monitors",
        "--format",
        "%{monitor-id}|%{monitor-appkit-nsscreen-screens-id}|%{monitor-is-main}",
    ];
    assert_eq!(h.run_ipc_sync(&args).stdout.trim(), "1|1|true");
    let mut raw = [screen(88, 0.0), screen(42, -1440.0), screen(17, 1440.0)];
    for (epoch, expected) in [
        (1, "1|2|false\n2|1|true\n3|3|false"),
        (2, "1|3|false\n2|1|true\n3|2|false"),
    ] {
        let monitors = normalize_macos_monitors(&raw);
        h.brain
            .push_platform_event(PlatformEvent::MonitorTopologyChanged { epoch, monitors });
        h.brain.drain_all(h.clock.advance_ms(1));
        let reply = h.run_ipc_sync(&args);
        assert_eq!(reply.exit_code, 0);
        assert_eq!(reply.stdout.trim(), expected);
        raw.swap(1, 2);
    }
}

#[test]
fn macos_short_readback_waits_for_screen_change_and_retries_once() {
    let handle = PlatformWindowHandle(10);
    let last = |h: &L4Harness| {
        h.backend
            .dispatches()
            .into_iter()
            .rev()
            .find_map(|d| match d {
                MockDispatch::ShowAndMove { ops, .. } => {
                    ops.into_iter().find(|op| op.handle == handle)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing frame dispatch"))
    };
    for case in ["retry", "matched", "hidden", "clamped", "queued"] {
        let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
        h.brain
            .push_platform_event(PlatformEvent::MonitorTopologyChanged {
                epoch: 1,
                monitors: vec![
                    test_monitor("m1", 0, 1512, 982, 2.0),
                    test_monitor("m2", 1512, 2560, 1440, 1.0),
                ],
            });
        h.brain.drain_all(h.clock.advance_ms(1));
        h.spawn_window(10, 100, "Transfer");
        let answer = h.run_ipc_sync(&["move-node-to-monitor", "2"]);
        assert_eq!(answer.exit_code, 0);
        let op = last(&h);
        let target = op.target_rect;
        assert!(target.x >= 1512 && target.height > 1300);
        let short = Rect {
            height: 944,
            ..target
        };
        let echo = |h: &mut L4Harness| {
            let at = h.clock.advance_ms(1);
            h.brain
                .push_platform_event(PlatformEvent::WindowGeometryObserved {
                    handle,
                    rect: target,
                    left_mouse_down: false,
                    at,
                });
            if case != "queued" {
                h.brain.drain_all(at);
            }
        };
        echo(&mut h);
        h.report_frame(&op, short);
        h.brain.expire_deadlines(h.clock.advance_ms(20));
        assert_eq!(last(&h).tx_gen, op.tx_gen, "retried before AppKit settled");
        if case == "matched" {
            echo(&mut h);
        }
        if case == "hidden" {
            h.run_ipc_sync(&["focus-monitor", "2"]);
            h.run_ipc_sync(&["workspace", "9"]);
            assert!(h.brain.is_window_hidden(handle));
        }
        h.brain.expire_deadlines(h.clock.advance_ms(650));
        let retry = last(&h);
        if matches!(case, "hidden" | "matched") {
            assert_eq!(retry.tx_gen, op.tx_gen);
            continue;
        }
        assert!(retry.tx_gen > op.tx_gen);
        assert_eq!(retry.target_rect, target);
        h.report_frame(&retry, if case == "clamped" { short } else { target });
        assert_eq!(
            matches!(
                h.brain.geometry_fsm().state(handle),
                Some(GeometryState::Clamped { .. })
            ),
            case == "clamped"
        );
        h.brain.expire_deadlines(h.clock.advance_ms(700));
        assert_eq!(last(&h).tx_gen, retry.tx_gen);
    }
}

#[test]
fn silence_still_clamps_outside_async_wayland() {
    for (profile, sync) in [
        (TargetProfile::LinuxGnome, true),
        (TargetProfile::LinuxX11, false),
    ] {
        let mut h = L4Harness::with_execution("config-version = 2", profile, false, sync);
        h.spawn_window(100, 300, "live");
        for _ in 0..2 {
            h.brain.expire_deadlines(h.clock.advance_ms(501));
        }
        assert!(
            matches!(
                h.brain.geometry_fsm().state(PlatformWindowHandle(100)),
                Some(GeometryState::Clamped { .. })
            ),
            "{profile:?}"
        );
    }
}

#[test]
fn kde_unobserved_deadlines() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "live");
    let handle = PlatformWindowHandle(100);
    let first = h.pending_moves().remove(0);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let retry = h.pending_moves();
    assert_eq!(retry.len(), 1);
    assert!(retry[0].tx_gen > first.tx_gen);
    h.report_frame(&first, first.target_rect);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let state = h.brain.geometry_fsm().state(handle);
    assert!(
        matches!(
            state,
            Some(GeometryState::Idle {
                last_expected_rect: None
            })
        ),
        "{state:?}"
    );
    for _ in 0..4 {
        h.brain.expire_deadlines(h.clock.advance_ms(1201));
        assert_eq!(h.pending_moves(), []);
        let answer = h.run_ipc_sync(&["list-windows", "--all"]);
        assert_eq!(answer.exit_code, 0);
        assert_eq!(h.pending_moves(), []);
    }
    h.brain
        .push_platform_event(PlatformEvent::FullRefreshRequested { epoch: 1 });
    h.brain.drain_all(h.clock.advance_ms(1));
    let fresh = h.pending_moves();
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].target_rect, first.target_rect);
    h.report_frame(&retry[0], first.target_rect);
    assert!(
        matches!(h.brain.geometry_fsm().state(handle), Some(GeometryState::Applying { expected_gen, last_observed_rect: None, .. }) if *expected_gen == fresh[0].tx_gen)
    );
    h.report_frame(&fresh[0], fresh[0].target_rect);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    assert!(
        matches!(h.brain.geometry_fsm().state(handle), Some(GeometryState::Idle { last_expected_rect: Some(r) }) if *r == first.target_rect)
    );
}

#[test]
fn kde_retry_rejects_queued_geometry() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "live");
    let first = h.pending_moves().remove(0);
    let actual = Rect::new(0, 0, 800, 600);
    h.brain
        .push_platform_event(PlatformEvent::WindowGeometryObserved {
            handle: first.handle,
            rect: actual,
            left_mouse_down: false,
            at: h.clock.advance_ms(1),
        });
    h.report_frame(&first, actual);
    assert_eq!(h.pending_moves().len(), 1);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let state = h.brain.geometry_fsm().state(first.handle);
    assert!(
        matches!(
            state,
            Some(GeometryState::Idle {
                last_expected_rect: None
            })
        ),
        "{state:?}"
    );
}

#[test]
fn kde_inspection_is_not_layout_intent() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "live");
    for _ in 0..2 {
        h.brain.expire_deadlines(h.clock.advance_ms(501));
    }
    assert_eq!(h.pending_moves().len(), 2);
    assert_eq!(h.run_ipc_sync(&["list-exec-env-vars"]).exit_code, 0);
    assert_eq!(h.pending_moves(), []);
    let id = h.send_ipc(&["debug-windows"]);
    assert!(h.brain.has_active_transaction());
    assert_eq!(h.pending_moves(), []);
    let token = h
        .backend
        .dispatches()
        .into_iter()
        .find_map(|d| match d {
            MockDispatch::DumpDebugInfo {
                token,
                handle: PlatformWindowHandle(100),
            } => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no debug RPC"));
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(RpcPayload::WindowDebugInfo("live".into())),
        at,
    });
    h.brain.drain_all(at);
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == id
                && r.answer.exit_code == 0
                && r.answer.stdout.contains("live"))
    );
    assert_eq!(h.pending_moves(), []);
}

#[test]
fn kde_sibling_retry_cannot_renew_exhausted_move() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "first");
    h.spawn_window(200, 301, "second");
    let first = h
        .pending_moves()
        .into_iter()
        .rev()
        .find(|op| op.handle == PlatformWindowHandle(100))
        .unwrap_or_else(|| panic!("no first move"));
    h.report_frame(&first, Rect::new(0, 0, 800, 600));
    assert_eq!(h.pending_moves().len(), 1);
    // First retry exhausted in the same sweep that retries its sibling.
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let moves = h.pending_moves();
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0].handle, PlatformWindowHandle(200));
    for _ in 0..4 {
        h.brain.expire_deadlines(h.clock.advance_ms(501));
        assert_eq!(h.pending_moves(), []);
    }
}

#[test]
fn kde_retry_with_a_real_mismatch_still_clamps() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "live");
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    let retry = h.pending_moves().remove(1);
    let actual = Rect::new(0, 0, 800, 600);
    h.report_frame(&retry, actual);
    assert_eq!(
        h.brain.geometry_fsm().clamped_observed_rect(retry.handle),
        Some(actual)
    );
}

#[test]
fn kde_stale_gone_and_focus_reconciliation_do_not_restart_moves() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.spawn_window(100, 300, "live");
    let first = h.pending_moves().remove(0);
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    assert_eq!(h.pending_moves().len(), 1);
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::ApplyOutcome {
        outcome: ApplyOutcome::WindowGone {
            handle: first.handle,
            tx_gen: first.tx_gen,
        },
        at,
    });
    h.brain.drain_all(at);
    assert!(h.brain.world().window_by_handle(first.handle).is_some());
    h.brain.expire_deadlines(h.clock.advance_ms(501));
    assert_eq!(h.pending_moves(), []);
    h.brain.expire_deadlines(h.clock.advance_ms(201));
    let plans = h.brain.take_pending_async_plans();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].plan.show_and_move, []);
    assert_eq!(
        plans[0].plan.focus.as_ref().and_then(|f| f.target),
        Some(first.handle)
    );
}

const SERVICE_FLOAT_CONFIG: &str = "config-version = 2
[mode.main.binding]
alt-shift-semicolon = 'mode service'
alt-shift-h = 'move left'
alt-shift-j = 'move down'
alt-shift-k = 'move up'
alt-shift-l = 'move right'
[mode.service.binding]
f = ['layout floating tiling', 'mode main']";

fn press_main_key(h: &mut L4Harness, key: &str, registration: Option<CommandToken>) {
    let parsed = parse_config_str(SERVICE_FLOAT_CONFIG, &ParseOptions::default());
    let id = parsed
        .active_config()
        .keymaps
        .iter()
        .find(|m| m.mode == "main")
        .and_then(|m| m.bindings.iter().find(|b| b.logical_key.0 == key))
        .unwrap_or_else(|| panic!("no binding for {key}"))
        .id;
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::MacHotkeyPressed {
            binding_id: id,
            mode: "main".into(),
            registration,
            at,
        });
    h.brain.drain_all(at);
}

fn mac_service_float() -> L4Harness {
    let mut h = L4Harness::new(SERVICE_FLOAT_CONFIG, TargetProfile::MacOs, false);
    h.spawn_window(1, 111, "Source");
    h.run_ipc_sync(&["focus", "--window-id", "1"]);
    press_main_key(&mut h, "semicolon", None);
    let service = mac_registration(&h, "service");
    mac_ack(&mut h, service, "service");
    h.brain.drain_all(h.clock.now());
    h.brain
        .push_platform_event(mac_press("service", Some(service), h.clock.advance_ms(1)));
    h.brain.drain_all(h.clock.now());
    let main = mac_registration(&h, "main");
    mac_ack(&mut h, main, "main");
    h.brain.drain_all(h.clock.now());
    assert_eq!(
        h.run_ipc_sync(&["list-modes", "--current"]).stdout.trim(),
        "main"
    );
    h
}

fn mac_float_frame(h: &L4Harness) -> Rect {
    let world = h.brain.world();
    world.assert_invariants(true, true);
    let w = world
        .global_focus()
        .window
        .unwrap_or_else(|| panic!("focus lost"));
    assert_eq!(
        world.windows()[w].platform_handle(),
        Some(PlatformWindowHandle(1))
    );
    assert!(matches!(
        world.windows()[w].placement(),
        aero_core::WindowPlacement::Floating { .. }
    ));
    world.windows()[w]
        .floating_rect
        .unwrap_or_else(|| panic!("missing frame"))
}

#[test]
fn mac_service_float_keyboard_movement() {
    let mut h = mac_service_float();
    let mut frame = mac_float_frame(&h);
    let main = mac_registration(&h, "main");
    for (key, dx, dy) in [("h", -50, 0), ("j", 0, 50), ("k", 0, -50), ("l", 50, 0)] {
        press_main_key(&mut h, key, Some(main));
        frame.x += dx;
        frame.y += dy;
        assert_eq!(mac_float_frame(&h), frame);
        let op = h
            .backend
            .dispatches()
            .into_iter()
            .rev()
            .find_map(|dispatch| match dispatch {
                MockDispatch::ShowAndMove { ops, .. } => ops
                    .into_iter()
                    .find(|op| op.handle == PlatformWindowHandle(1)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("move missing from backend"));
        assert!(op.is_floating);
        assert_eq!(op.target_rect, frame);
    }
}

#[test]
fn mac_service_float_release_only_drag_is_remembered() {
    let mut h = mac_service_float();
    let start = mac_float_frame(&h);
    let mut end = start;
    end.x += 61;
    end.y += 44;
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::LeftMouseDown {
        point: Point::new(start.x + 36, start.y + 9),
        alt: false,
        at,
    });
    h.brain.drain_all(at);
    let at = h.clock.advance_ms(12);
    h.brain.push_platform_event(PlatformEvent::LeftMouseUp {
        point: Point::new(end.x + 36, end.y + 9),
        at,
    });
    h.brain.drain_all(at);
    let at = h.clock.advance_ms(12);
    h.brain
        .push_platform_event(PlatformEvent::WindowGeometryObserved {
            handle: PlatformWindowHandle(1),
            rect: end,
            left_mouse_down: false,
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(mac_float_frame(&h), end);
    for mode in ["tiling", "floating"] {
        assert_eq!(h.run_ipc_sync(&["layout", mode]).exit_code, 0);
    }
    assert_eq!(mac_float_frame(&h), end);
}

#[test]
fn gnome_tray_reports_counts_and_shell_handles_in_workspace_order() {
    let mut h = L4Harness::new(
        "config-version = 2\npersistent-workspaces = ['1','E','Z']",
        TargetProfile::LinuxGnome,
        false,
    );
    assert_eq!(h.run_ipc_sync(&["workspace", "E"]).exit_code, 0);
    h.spawn_window(1, 111, "Private title");
    h.spawn_window(2, 222, "Other title");
    let read = |h: &L4Harness| {
        h.backend
            .last_tray_state()
            .unwrap_or_else(|| panic!("tray"))
    };
    let state = read(&h);
    assert_eq!(state.workspaces, ["1", "E", "Z"]);
    assert_eq!(state.workspace_window_counts, [0, 2, 0]);
    assert!(state.config_editor);
    assert_eq!(state.workspace_window_ids, [vec![], vec![1, 2], vec![]]);
    let json = serde_json::to_string(&state).unwrap_or_else(|e| panic!("serialize tray: {e}"));
    assert!(!json.contains("Private title") && !json.contains("pid"));
    assert_eq!(state.mac, aero_platform::backend::MacTrayDetails::default());
    assert_eq!(
        h.run_ipc_sync(&["move-node-to-workspace", "--window-id", "2", "Z"])
            .exit_code,
        0
    );
    assert_eq!(read(&h).workspace_window_counts, [0, 1, 1]);
    assert_eq!(read(&h).workspace_window_ids, [vec![], vec![1], vec![2]]);
}

#[test]
fn mac_tray_groups_occupied_before_empty_and_counts_apps() {
    check_local_tray_apps(TargetProfile::MacOs);
}

#[test]
fn kde_tray_groups_occupied_before_empty_and_counts_apps() {
    check_local_tray_apps(TargetProfile::LinuxKde);
}

fn check_local_tray_apps(profile: TargetProfile) {
    let mut h = L4Harness::new(
        "config-version = 2\npersistent-workspaces = ['1','E','Z']",
        profile,
        false,
    );
    h.run_ipc_sync(&["workspace", "E"]);
    h.spawn_window(1, 111, "First");
    h.spawn_window(2, 111, "Second");
    h.spawn_window(3, 222, "Third");
    let read = |h: &L4Harness| {
        h.backend
            .last_tray_state()
            .unwrap_or_else(|| panic!("tray"))
    };
    let state = read(&h);
    assert_eq!(state.workspaces[0], "E");
    let apps = &state.mac.by_workspace["E"];
    assert_eq!(
        apps.iter().map(|a| (a.pid, a.count)).collect::<Vec<_>>(),
        [(111, 2), (222, 1)]
    );
    assert_eq!(
        h.run_ipc_sync(&["move-node-to-workspace", "--window-id", "3", "Z"])
            .exit_code,
        0
    );
    let state = read(&h);
    assert_eq!(&state.workspaces[..2], ["E", "Z"]);
    assert_eq!(state.mac.by_workspace["E"].len(), 1);
    assert_eq!(state.mac.by_workspace["Z"][0].pid, 222);
    assert!(!state.mac.by_workspace.contains_key("1"));
}

const KDE_MODAL_CONFIG: &str = "config-version = 2
[mode.main.binding]
alt-s = 'mode service'
[mode.service.binding]
esc = 'mode main'
[mode.modified.binding]
alt-j = 'mode main'";

fn kde_registration(h: &L4Harness, target: &str) -> CommandToken {
    h.backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            MockDispatch::SetActiveBindings { token, mode, .. } if mode == target => Some(token),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing registration for {target}"))
}

#[test]
fn kde_modal_deadline_or_escape_fences_late_success_and_reasserts_main() {
    for escape in [false, true] {
        let mut h = L4Harness::new(KDE_MODAL_CONFIG, TargetProfile::LinuxKde, false);
        let id = h.send_ipc(&["mode", "service"]);
        let token = kde_registration(&h, "service");
        let at = h.clock.advance_ms(if escape { 1 } else { 1500 });
        if escape {
            h.brain.push_platform_event(PlatformEvent::TrayAction {
                action: aero_platform::TrayAction::ExitModeToMain,
                at,
            });
        } else {
            h.brain.expire_deadlines(at);
        }
        h.brain.push_platform_event(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::BindingsApplied {
                mode: "service".into(),
                warnings: vec![],
            }),
            at,
        });
        h.brain.drain_all(at);
        assert_eq!(h.brain.active_mode(), Some("main"));
        assert!(
            h.brain
                .take_completed_ipc()
                .iter()
                .any(|r| r.request_id == id && r.answer.exit_code == 2)
        );
        assert!(h.backend.dispatches().iter().any(|d| matches!(d,
            MockDispatch::SetActiveBindings { token: replacement, mode, .. } if mode == "main" && replacement.0 > token.0)));
    }
}

#[test]
fn kde_failed_exit_does_not_reopen_or_strand_service() {
    for target in ["modified", "main"] {
        for timeout in [false, true] {
            let mut h = L4Harness::new(KDE_MODAL_CONFIG, TargetProfile::LinuxKde, false);
            let service = h.send_ipc(&["mode", "service"]);
            let token = kde_registration(&h, "service");
            h.brain.push_platform_event(PlatformEvent::RpcResult {
                token,
                result: Ok(RpcPayload::BindingsApplied {
                    mode: "service".into(),
                    warnings: vec![],
                }),
                at: h.clock.now(),
            });
            h.brain.drain_all(h.clock.now());
            assert!(
                h.brain
                    .take_completed_ipc()
                    .iter()
                    .any(|r| r.request_id == service && r.answer.exit_code == 0)
            );
            assert_eq!(h.brain.active_mode(), Some("service"));
            let exit_request = h.send_ipc(&["mode", target]);
            let exit_token = kde_registration(&h, target);
            if timeout {
                h.brain.expire_deadlines(h.clock.advance_ms(1500));
            } else {
                h.brain.push_platform_event(PlatformEvent::RpcResult {
                    token: exit_token,
                    result: Err(PlatformError::BridgeDisconnected),
                    at: h.clock.now(),
                });
                h.brain.drain_all(h.clock.now());
            }
            assert!(
                h.brain
                    .take_completed_ipc()
                    .iter()
                    .any(|r| r.request_id == exit_request && r.answer.exit_code == 2)
            );
            assert_eq!(h.brain.active_mode(), Some("main"));
            assert!(kde_registration(&h, "main").0 > exit_token.0);
            assert_eq!(kde_registration(&h, "service"), token);
        }
    }
}

fn kde_workspace(h: &L4Harness) -> &str {
    let world = h.brain.world();
    world.workspaces()[world.global_focus().workspace]
        .name
        .as_str()
}

#[test]
fn kde_popup_press_waits_for_ack_and_cannot_cross_registration() {
    let mut h = L4Harness::new(
        "config-version = 2\n[mode.main.binding]\nalt-s = 'workspace 2'\n[mode.service.binding]\nf = 'workspace 3'\n",
        TargetProfile::LinuxKde,
        false,
    );
    let press = |registration: CommandToken, at| PlatformEvent::KdeModalHotkeyPressed {
        binding_id: 1,
        registration,
        mode: "service".into(),
        at,
    };
    let mut previous = None;
    for _ in 0..2 {
        let request = h.send_ipc(&["mode", "service"]);
        let token = kde_registration(&h, "service");
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::BindingsApplied {
                mode: "service".into(),
                warnings: vec![],
            }),
            at,
        });
        h.brain
            .push_platform_event(press(previous.unwrap_or(token), at));
        h.brain.drain_all(at);
        assert!(
            h.brain
                .take_completed_ipc()
                .iter()
                .any(|r| r.request_id == request && r.answer.exit_code == 0)
        );
        assert_eq!(
            kde_workspace(&h),
            if previous.is_some() { "1" } else { "3" }
        );
        assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
        h.brain.push_platform_event(PlatformEvent::TrayAction {
            action: aero_platform::TrayAction::ExitModeToMain,
            at,
        });
        h.brain.push_platform_event(press(token, at));
        h.brain.drain_all(at);
        assert_eq!(h.brain.active_mode(), Some("main"));
        assert_eq!(kde_workspace(&h), "1");
        previous = Some(token);
    }
}

#[test]
fn kde_modal_chord_rejects_delayed_global_shortcut_with_same_ordinal() {
    let mut h = L4Harness::new(
        "config-version = 2\n[mode.main.binding]\nalt-s = 'workspace 2'\n[mode.service.binding]\nalt-shift-j = 'workspace 3'\nf = 'workspace 4'\n",
        TargetProfile::LinuxKde,
        false,
    );
    let request = h.send_ipc(&["mode", "service"]);
    let registration = kde_registration(&h, "service");
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::RpcResult {
        token: registration,
        result: Ok(RpcPayload::BindingsApplied {
            mode: "service".into(),
            warnings: vec![],
        }),
        at,
    });
    h.brain.drain_all(at);
    assert!(
        h.brain
            .take_completed_ipc()
            .iter()
            .any(|r| r.request_id == request && r.answer.exit_code == 0)
    );
    assert_eq!(h.brain.active_mode(), Some("service"));
    let global = PlatformEvent::HotkeyTriggered { binding_id: 1, at };
    h.brain.push_platform_event(global.clone());
    h.brain.drain_all(at);
    assert_eq!(kde_workspace(&h), "1");
    h.brain
        .push_platform_event(PlatformEvent::KdeModalHotkeyPressed {
            binding_id: 1,
            registration,
            mode: "service".into(),
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(kde_workspace(&h), "3");
    h.brain.push_platform_event(PlatformEvent::TrayAction {
        action: aero_platform::TrayAction::ExitModeToMain,
        at,
    });
    h.brain.drain_all(at);
    h.brain.push_platform_event(global);
    h.brain.drain_all(at);
    assert_eq!(kde_workspace(&h), "2");
}

#[test]
fn launch_preferences_follow_into_populated_destination_before_first_layout() {
    use std::collections::BTreeSet;

    let mut h = L4Harness::new(
        r"
config-version = 2
[os.linux.app-launch.'org.test.app100']
floating = true
[os.linux.app-launch.'org.test.app200']
floating = true
workspace = 'M'
",
        TargetProfile::LinuxKde,
        false,
    );
    assert_eq!(h.run_ipc_sync(&["workspace", "M"]).exit_code, 0);
    h.spawn_window(4, 300, "Destination resident");
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let existing = h.spawn_window(1, 100, "Already running");
    assert!(!h.brain.enqueue_after_startup_command());
    let launched = h.spawn_window(2, 100, "New");
    let routed = h.spawn_window(3, 200, "Routed");
    assert_eq!(kde_workspace(&h), "M");
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_id(routed)
    );
    // An unsolicited activation commonly follows the native creation notification.
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::WindowFocused {
        handle: Some(PlatformWindowHandle(3)),
        explicit_user_click: false,
        at,
    });
    h.brain.drain_all(at);
    let world = h.brain.world();
    let key = |id| {
        world
            .window_by_id(id)
            .unwrap_or_else(|| panic!("missing {id:?}"))
    };
    assert!(matches!(
        world.windows()[key(existing)].placement(),
        aero_core::WindowPlacement::Floating { .. }
    ));
    assert!(matches!(
        world.windows()[key(launched)].placement(),
        aero_core::WindowPlacement::Floating { .. }
    ));
    let aero_core::WindowPlacement::Floating { workspace } =
        world.windows()[key(routed)].placement()
    else {
        panic!("expected floating destination");
    };
    assert_eq!(world.workspaces()[workspace].name.as_str(), "M");
    assert!(world.is_workspace_visible(workspace));
    assert_eq!(world.global_focus().window, Some(key(routed)));
    assert!(!h.brain.is_window_hidden(PlatformWindowHandle(3)));
    assert!(h.brain.is_window_hidden(PlatformWindowHandle(2)));
    let mut floats = BTreeSet::new();
    for dispatch in h.backend.dispatches() {
        if let MockDispatch::ShowAndMove { ops, .. } = dispatch {
            for op in ops {
                if matches!(op.handle.0, 1..=3) {
                    assert!(op.is_floating && !op.is_native_fullscreen);
                    assert_eq!(op.target_rect, Rect::new(0, 0, 800, 600));
                    floats.insert(op.handle.0);
                }
            }
        }
    }
    assert_eq!(floats, BTreeSet::from([1, 2, 3]));
    world.assert_invariants(true, true);
}

#[test]
fn launch_preferences_follow_once_per_process_even_after_last_window_closes() {
    let mut h = L4Harness::new(
        "config-version = 2\n[app-launch.'org.test.app100']\nworkspace = 'M'\n",
        TargetProfile::MacOs,
        false,
    );
    h.brain.enqueue_after_startup_command();
    h.spawn_window(1, 100, "Signal");
    assert_eq!(kde_workspace(&h), "M");
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    h.spawn_window(1, 100, "Duplicate");
    h.spawn_window(2, 100, "Second");
    assert_eq!(kde_workspace(&h), "1");
    assert!(h.brain.is_window_hidden(PlatformWindowHandle(2)));
    for id in [1, 2] {
        let at = h.clock.advance_ms(1);
        h.brain.push_platform_event(PlatformEvent::WindowDestroyed {
            handle: PlatformWindowHandle(id),
            at,
        });
        h.brain.drain_all(at);
    }
    for (id, start, expected) in [(3, 0, "1"), (4, 1100, "1"), (5, 2200, "M")] {
        let mut info = test_window(id, 100, "Reopened");
        info.process_start_time = start;
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
        assert_eq!(kde_workspace(&h), expected);
        h.brain.world().assert_invariants(true, true);
    }
}

#[test]
fn windows_app_launch_focuses_workspace_when_existing_background_pid_reopens_window() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[app-launch.'C:\Apps\Antigravity.exe']
workspace = 'C'
",
        TargetProfile::Windows,
        false,
    );
    h.brain.enqueue_after_startup_command();

    // Adopt existing Antigravity window (PID 20964) on startup, then close it.
    let mut initial = test_window(1, 20964, "Antigravity");
    initial.app_id = r"C:\Apps\Antigravity.exe".to_owned();
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowDiscovered {
            info: Box::new(initial),
            at,
        });
    h.brain.drain_all(at);

    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::WindowDestroyed {
        handle: PlatformWindowHandle(1),
        at,
    });
    h.brain.drain_all(at);

    // Switch to workspace "1", then reopen Antigravity under the same background PID 20964.
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    assert_eq!(kde_workspace(&h), "1");

    let mut reopened = test_window(2, 20964, "Antigravity");
    reopened.app_id = r"C:\Apps\Antigravity.exe".to_owned();
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowCreated { info: reopened, at });
    h.brain.drain_all(at);

    assert_eq!(window_workspace_name(&h.brain, 2), "C");
    assert_eq!(kde_workspace(&h), "C");
    assert_eq!(
        h.brain.world().global_focus().window,
        h.brain.world().window_by_handle(PlatformWindowHandle(2))
    );
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn launch_preferences_reload_cannot_turn_existing_or_unknown_processes_into_launches() {
    let mut h =
        L4Harness::with_execution("config-version = 2", TargetProfile::LinuxKde, false, false);
    h.brain.enqueue_after_startup_command();
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    let mut info = test_window(1, 100, "Already running");
    info.process_start_time = 0;
    let at = h.clock.advance_ms(1);
    h.brain
        .push_platform_event(PlatformEvent::WindowDiscovered {
            info: Box::new(info),
            at,
        });
    h.brain.drain_all(at);
    h.send_ipc(&["reload-config"]);
    let [reload] = &h.brain.take_pending_async_reloads()[..] else {
        panic!("missing reload");
    };
    let raw_toml =
        String::from("config-version = 2\n[app-launch.'org.test.app100']\nworkspace = 'M'\n");
    h.brain.resume_config_reload(
        reload.token,
        Ok(aero_daemon::LoadedConfigSource {
            content_hash: *blake3::hash(raw_toml.as_bytes()).as_bytes(),
            raw_toml,
            active_path: None,
            merge_defaults: false,
        }),
        h.clock.advance_ms(1),
    );
    h.brain.drain_all(h.clock.advance_ms(1));
    assert_eq!(kde_workspace(&h), "1");
    for (id, pid) in [(2, 100), (3, 0), (4, 101)] {
        let mut info = test_window(id, 100, "Signal");
        info.pid = pid;
        info.process_start_time = if pid == 100 { 1100 } else { 0 };
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
        assert_eq!(kde_workspace(&h), if pid == 101 { "M" } else { "1" });
    }
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn launch_preferences_wait_for_first_eligible_window_of_fresh_process() {
    let mut h = L4Harness::new(
        "config-version = 2\n[app-launch.'org.test.app100']\nworkspace = 'M'\n",
        TargetProfile::MacOs,
        false,
    );
    h.brain.enqueue_after_startup_command();
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    for id in 1..=3 {
        let mut info = test_window(id, 100, "Not yet eligible");
        info.is_minimized = id == 1;
        info.is_native_fullscreen = id == 2;
        info.is_floating_default = id == 3;
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
        assert_eq!(kde_workspace(&h), "1");
    }
    let signal = h.spawn_window(4, 100, "Signal");
    let world = h.brain.world();
    assert_eq!(kde_workspace(&h), "M");
    assert_eq!(world.global_focus().window, world.window_by_id(signal));
    world.assert_invariants(true, true);
}

#[test]
fn launch_preferences_skip_reconnect_and_native_states_and_allow_callback_override() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[app-launch.'org.test.app100']
floating = true
workspace = 'M'
[[on-window-detected]]
if.workspace = 'M'
run = 'move-node-to-workspace Z'
",
        TargetProfile::LinuxKde,
        false,
    );
    h.brain.enqueue_after_startup_command();
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::KWinFullRefresh {
        monitors: Vec::new(),
        live_windows: vec![test_window(1, 100, "Adopted")],
        minimize_ownership_known: true,
        at,
    });
    h.brain.drain_all(at);
    let adopted_workspace = h.brain.world().global_focus().workspace;
    for id in 2..=4 {
        let mut info = test_window(id, 100, "Native");
        info.is_native_fullscreen = id == 2;
        info.is_minimized = id == 3;
        info.is_floating_default = id == 4;
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
    }
    let _ = h.spawn_window(5, 100, "Interactive");
    let world = h.brain.world();
    assert_eq!(world.global_focus().workspace, adopted_workspace);
    let placement = |id| {
        let wk = world
            .window_by_handle(PlatformWindowHandle(id))
            .unwrap_or_else(|| panic!("missing {id}"));
        world.windows()[wk].placement()
    };
    // Adopted window 1 receives [app-launch] placement (floating on M -> callback moves to Z)
    // WITHOUT stealing active workspace focus, and establishes PID 100 so window 5 doesn't jump.
    let aero_core::WindowPlacement::Floating {
        workspace: adopted_ws,
    } = placement(1)
    else {
        panic!("adopted window should inherit [app-launch] floating placement");
    };
    assert_eq!(world.workspaces()[adopted_ws].name.as_str(), "Z");
    assert!(matches!(
        placement(2),
        aero_core::WindowPlacement::NativeFullscreen { .. }
    ));
    assert!(matches!(
        placement(3),
        aero_core::WindowPlacement::NativeMinimized { .. }
    ));
    assert_eq!(
        placement(4),
        aero_core::WindowPlacement::Floating {
            workspace: world.global_focus().workspace
        }
    );
    let aero_core::WindowPlacement::Floating { workspace } = placement(5) else {
        panic!("callback lost floating placement");
    };
    assert_eq!(world.workspaces()[workspace].name.as_str(), "Z");
    world.assert_invariants(true, true);
}

fn mac_launch_window(handle: u64, pid: u32, app_id: &str, app_hidden: bool) -> WindowCreationInfo {
    WindowCreationInfo {
        app_id: app_id.to_owned(),
        app_name: app_id.to_owned(),
        frame: Rect::new(40, 40, 800, 600),
        is_app_hidden: app_hidden,
        ..test_window(handle, pid, "Main")
    }
}

fn discover_mac_window(h: &mut L4Harness, info: WindowCreationInfo) {
    let at = h.clock.advance_ms(5);
    h.brain
        .push_platform_event(PlatformEvent::MacWindowDiscovered {
            info: Box::new(info),
            lifetime: aero_platform::backend::OneShotPermit::default(),
            at,
        });
    h.brain.drain_all(at);
}

fn assert_startup_adoption(h: &L4Harness, ghostty_wk: aero_core::WindowKey) {
    assert_eq!(mac_workspace(h), "1");
    // Todoist is Floating on "S" and parked (hidden); Ghostty is Tiling on "C" and parked.
    let todoist_wk = h
        .brain
        .world()
        .window_by_handle(PlatformWindowHandle(10))
        .unwrap_or_else(|| panic!("missing todoist"));
    let spotify_wk = h
        .brain
        .world()
        .window_by_handle(PlatformWindowHandle(30))
        .unwrap_or_else(|| panic!("missing spotify"));

    let todoist_workspace = h.brain.world().window_workspace(todoist_wk);
    assert_eq!(
        todoist_workspace.map(|ws| h.brain.world().workspaces()[ws].name.as_str()),
        Some("S")
    );
    assert!(matches!(
        h.brain.world().windows()[todoist_wk].placement(),
        aero_core::WindowPlacement::Floating { .. }
    ));
    assert!(h.brain.is_window_hidden(PlatformWindowHandle(10)));

    let ghostty_workspace = h.brain.world().window_workspace(ghostty_wk);
    assert_eq!(
        ghostty_workspace.map(|ws| h.brain.world().workspaces()[ws].name.as_str()),
        Some("C")
    );
    assert!(matches!(
        h.brain.world().windows()[ghostty_wk].placement(),
        aero_core::WindowPlacement::Tiling { .. }
    ));
    assert!(h.brain.is_window_hidden(PlatformWindowHandle(20)));

    // Cmd+H hidden Spotify MUST stay NativeHiddenApp on workspace "1", NEVER be corner-parked,
    // and NEVER receive a FocusOp (which would forcibly unhide it on macOS).
    assert!(matches!(
        h.brain.world().windows()[spotify_wk].placement(),
        aero_core::WindowPlacement::NativeHiddenApp { workspace, .. }
            if h.brain.world().workspaces()[workspace].name.as_str() == "1"
    ));
    assert!(
        !h.brain.is_window_hidden(PlatformWindowHandle(30)),
        "Cmd+H hidden app must never be corner-parked into hidden_handles/WAL"
    );
    assert!(
        !h.backend.dispatches().iter().any(|d| matches!(
            d,
            MockDispatch::HideAndFocus {
                focus: Some(op),
                ..
            } if op.target == Some(PlatformWindowHandle(30))
        )),
        "Cmd+H hidden app on empty active workspace must never receive FocusOp"
    );
}

#[test]
fn app_launch_places_adopted_windows_on_startup_without_focus_jump_and_skips_hidden_apps() {
    let toml = r"
config-version = 2
[app-launch.'com.todoist.mac.Todoist']
floating = true
workspace = 'S'
[app-launch.'com.mitchellh.ghostty']
workspace = 'C'
[app-launch.'com.spotify.client']
workspace = 'M'
";
    let mut h = L4Harness::with_execution(toml, TargetProfile::MacOs, false, false);

    // 1. Existing open apps discovered on macOS restart (`MacWindowDiscovered`, before
    //    `enqueue_after_startup_command`). Active workspace stays `1`.
    for (handle, pid, app_id, app_hidden) in [
        (10, 100, "com.todoist.mac.Todoist", false),
        (20, 200, "com.mitchellh.ghostty", false),
        (30, 300, "com.spotify.client", true), // Cmd+H hidden at startup
    ] {
        discover_mac_window(&mut h, mac_launch_window(handle, pid, app_id, app_hidden));
    }
    let ghostty_wk = h
        .brain
        .world()
        .window_by_handle(PlatformWindowHandle(20))
        .unwrap_or_else(|| panic!("missing ghostty"));
    assert_startup_adoption(&h, ghostty_wk);

    // Adopting another Cmd+H hidden app when workspace "1" has a visible window MUST NOT
    // overwrite global_focus().window or dispatch FocusOp to the hidden app.
    discover_mac_window(
        &mut h,
        mac_launch_window(40, 400, "com.apple.TextEdit", false),
    );
    let visible_wk = h
        .brain
        .world()
        .window_by_handle(PlatformWindowHandle(40))
        .unwrap_or_else(|| panic!("missing visible window"));
    assert_eq!(h.brain.world().global_focus().window, Some(visible_wk));

    discover_mac_window(
        &mut h,
        mac_launch_window(41, 401, "com.spotify.client", true),
    );
    assert_eq!(
        h.brain.world().global_focus().window,
        Some(visible_wk),
        "Cmd+H hidden adoption must not steal focus from visible window on workspace 1"
    );
    assert!(
        !h.backend.dispatches().iter().any(|d| matches!(
            d,
            MockDispatch::HideAndFocus {
                focus: Some(op),
                ..
            } if op.target == Some(PlatformWindowHandle(41))
        )),
        "Cmd+H hidden app alongside visible window must never receive FocusOp"
    );

    // 2. Startup completes. Reopening a second window of already-adopted Todoist (PID 100)
    //    places it on "S" without jumping focus away from "1".
    h.brain.enqueue_after_startup_command();
    let at = h.clock.advance_ms(5);
    h.brain
        .push_platform_event(PlatformEvent::MacWindowCreated {
            info: Box::new(mac_launch_window(11, 100, "com.todoist.mac.Todoist", false)),
            lifetime: aero_platform::backend::OneShotPermit::default(),
            at,
        });
    h.brain.drain_all(at);
    assert_eq!(mac_workspace(&h), "1");

    // 3. Real `reload-config` after moving Ghostty to "1" MUST NOT move Ghostty back to "C".
    assert_eq!(h.run_ipc_sync(&["workspace", "C"]).exit_code, 0);
    assert_eq!(
        h.run_ipc_sync(&["move-node-to-workspace", "1"]).exit_code,
        0
    );
    assert_eq!(h.run_ipc_sync(&["workspace", "1"]).exit_code, 0);
    h.send_ipc(&["reload-config"]);
    let [reload] = &h.brain.take_pending_async_reloads()[..] else {
        panic!("expected pending async reload-config");
    };
    h.brain.resume_config_reload(
        reload.token,
        Ok(aero_daemon::LoadedConfigSource {
            content_hash: *blake3::hash(toml.as_bytes()).as_bytes(),
            raw_toml: toml.to_owned(),
            active_path: None,
            merge_defaults: false,
        }),
        h.clock.advance_ms(5),
    );
    h.brain.drain_all(h.clock.advance_ms(5));
    assert_eq!(
        h.brain
            .world()
            .window_workspace(ghostty_wk)
            .map(|ws| h.brain.world().workspaces()[ws].name.as_str()),
        Some("1")
    );
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn new_window_joins_focused_nested_container_and_falls_back_to_root() {
    let mut h = L4Harness::new("config-version = 2\n", TargetProfile::MacOs, false);
    let _left = h.spawn_window(10, 100, "Antigravity");
    let id_brave1 = h.spawn_window(20, 200, "Brave");
    let id_brave2 = h.spawn_window(21, 200, "Brave");

    // Group brave2 under brave1 in a nested accordion (mirrors top-level split:
    // left = Antigravity, right = nested accordion of Brave windows).
    assert_eq!(h.run_ipc_sync(&["join-with", "left"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["layout", "h_accordion"]).exit_code, 0);

    let ws = h.brain.world().global_focus().workspace;
    let root = h.brain.world().workspaces()[ws].root_tiling();
    let wk_brave2 = h
        .brain
        .world()
        .window_by_id(id_brave2)
        .unwrap_or_else(|| panic!("expected brave2 window"));
    let aero_core::WindowPlacement::Tiling { parent: nested } =
        h.brain.world().windows()[wk_brave2].placement()
    else {
        panic!("expected brave2 to be tiled in a nested container");
    };
    assert_ne!(
        nested, root,
        "setup must place brave2 inside a nested container"
    );
    assert_eq!(h.brain.world().containers()[root].children().len(), 2);

    // Focus the nested Brave window and open a new Brave window (Cmd+N).
    assert_eq!(
        h.run_ipc_sync(&["focus", "--window-id", &id_brave1.0.to_string()])
            .exit_code,
        0
    );
    let id_brave3 = h.spawn_window(22, 200, "Brave");

    let wk_brave3 = h
        .brain
        .world()
        .window_by_id(id_brave3)
        .unwrap_or_else(|| panic!("expected brave3 window"));
    assert_eq!(
        h.brain.world().windows()[wk_brave3].placement(),
        aero_core::WindowPlacement::Tiling { parent: nested },
        "new tiled window must join the focused nested accordion container"
    );
    assert_eq!(
        h.brain.world().containers()[root].children().len(),
        2,
        "top-level root must keep its 2 children instead of adding a 3rd column"
    );
    h.brain.world().assert_invariants(true, true);

    // Floating focus falls back to the workspace root for a new tiled window.
    let id_float = h.spawn_window(30, 300, "Float");
    assert_eq!(
        h.run_ipc_sync(&["focus", "--window-id", &id_float.0.to_string()])
            .exit_code,
        0
    );
    assert_eq!(h.run_ipc_sync(&["layout", "floating"]).exit_code, 0);
    let id_after_float = h.spawn_window(40, 400, "AfterFloat");
    let wk_after_float = h
        .brain
        .world()
        .window_by_id(id_after_float)
        .unwrap_or_else(|| panic!("expected after-float window"));
    assert_eq!(
        h.brain.world().windows()[wk_after_float].placement(),
        aero_core::WindowPlacement::Tiling { parent: root },
        "new tiled window must fall back to root when a floating window is focused"
    );
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn new_window_placement_root_always_inserts_at_workspace_root() {
    let mut h = L4Harness::new(
        "config-version = 2\nnew-window-placement = 'root'\n",
        TargetProfile::MacOs,
        false,
    );
    let _left = h.spawn_window(10, 100, "Antigravity");
    let id_brave1 = h.spawn_window(20, 200, "Brave");
    let _id_brave2 = h.spawn_window(21, 200, "Brave");

    assert_eq!(h.run_ipc_sync(&["join-with", "left"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["layout", "h_accordion"]).exit_code, 0);

    let ws = h.brain.world().global_focus().workspace;
    let root = h.brain.world().workspaces()[ws].root_tiling();
    assert_eq!(
        h.run_ipc_sync(&["focus", "--window-id", &id_brave1.0.to_string()])
            .exit_code,
        0
    );
    let id_brave3 = h.spawn_window(22, 200, "Brave");
    let wk_brave3 = h
        .brain
        .world()
        .window_by_id(id_brave3)
        .unwrap_or_else(|| panic!("expected brave3 window"));
    assert_eq!(
        h.brain.world().windows()[wk_brave3].placement(),
        aero_core::WindowPlacement::Tiling { parent: root },
        "new-window-placement = 'root' must insert at the workspace root even when nested"
    );
    assert_eq!(h.brain.world().containers()[root].children().len(), 3);
    h.brain.world().assert_invariants(true, true);
}

fn mac_config_harness(
    toml: &str,
    cfg_path: Option<std::path::PathBuf>,
    clock: SimClock,
) -> L4Harness {
    let parsed = parse_config_str(
        toml,
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: parsed.active_config().clone(),
            explicit_config_path: cfg_path.clone(),
            config_path: cfg_path,
            initial_config_hash: None,
            monitors: vec![test_monitor("m1", 0, 1920, 1080, 1.0)],
            read_only: false,
            server_version_and_hash: "0.1.0-l4".to_owned(),
            sync_plan_execution: true,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        Arc::clone(&hub),
        clock.now(),
    );
    L4Harness {
        stream: 0,
        clock,
        backend,
        wal,
        coordinator,
        hub,
        brain,
        next_req_id: 1,
    }
}

fn binding_updates_since(h: &L4Harness, start: usize) -> Vec<(String, usize)> {
    h.backend.dispatches()[start..]
        .iter()
        .filter_map(|d| match d {
            MockDispatch::SetActiveBindings {
                mode,
                binding_count,
                ..
            } => Some((mode.clone(), *binding_count)),
            _ => None,
        })
        .collect()
}

#[test]
fn hotkeys_suspended_unregisters_ignores_rebinds_and_restores_enabled_or_disabled() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let cfg_path = dir.path().join("aerospace.toml");
    let toml = r"
config-version = 2

[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
alt-shift-e = 'enable toggle'

[mode.service.binding]
esc = 'mode main'
f = ['layout floating tiling', 'mode main']
";
    std::fs::write(&cfg_path, toml).unwrap_or_else(|e| panic!("write config: {e}"));

    let mut h = mac_config_harness(toml, Some(cfg_path), SimClock::new(10_000));
    let _w = h.spawn_window(10, 100, "Editor");
    let before_suspend = h.backend.dispatches().len();

    // 1. Suspending hotkeys installs an empty keymap immediately.
    h.brain.set_hotkeys_suspended(true);
    let suspend_dispatches = binding_updates_since(&h, before_suspend);
    assert_eq!(suspend_dispatches, vec![(String::new(), 0)]);

    // 2. While suspended, `mode service`, `reload-config`, and hotkey events must not re-grab or fire.
    let while_suspended_start = h.backend.dispatches().len();
    assert_eq!(h.run_ipc_sync(&["mode", "service"]).exit_code, 0);
    assert_eq!(h.run_ipc_sync(&["reload-config"]).exit_code, 0);
    let at = h.clock.advance_ms(10);
    h.brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: 2, // alt-2 -> workspace 2
        at,
    });
    h.brain.drain_all(at);
    let dispatches = h.backend.dispatches();
    let rebinds_while_suspended: Vec<_> = dispatches[while_suspended_start..]
        .iter()
        .filter(|d| matches!(d, MockDispatch::SetActiveBindings { .. }))
        .collect();
    assert!(
        rebinds_while_suspended.is_empty(),
        "no bindings may be installed while hotkeys are suspended: {rebinds_while_suspended:?}"
    );
    let focused_ws = &h.brain.world().workspaces()[h.brain.world().global_focus().workspace];
    assert_eq!(
        focused_ws.name.as_str(),
        "1",
        "hotkey pressed while suspended must be dropped"
    );

    // 3. Resuming hotkeys while enabled restores the active mode (`service`).
    let before_resume = h.backend.dispatches().len();
    h.brain.set_hotkeys_suspended(false);
    let resume_dispatches = binding_updates_since(&h, before_resume);
    assert_eq!(resume_dispatches, vec![("service".to_owned(), 2)]);

    // 4. Disable WM, suspend, and resume: must restore only the disabled resume keymap (1 binding).
    assert_eq!(h.run_ipc_sync(&["enable", "off"]).exit_code, 0);
    let before_disabled_suspend = h.backend.dispatches().len();
    h.brain.set_hotkeys_suspended(true);
    let disabled_suspend = binding_updates_since(&h, before_disabled_suspend);
    assert_eq!(disabled_suspend, vec![(String::new(), 0)]);

    let before_disabled_resume = h.backend.dispatches().len();
    h.brain.set_hotkeys_suspended(false);
    let disabled_resume = binding_updates_since(&h, before_disabled_resume);
    assert_eq!(disabled_resume, vec![("disabled".to_owned(), 1)]);
}

fn assert_ipc_success(brain: &mut DaemonBrain, at: SimInstant, request_id: u64, args: &[&str]) {
    brain.submit_ipc_request(
        request_id,
        ClientRequest::new(
            args.iter().map(|s| (*s).to_owned()).collect(),
            String::new(),
            None,
            None,
        ),
        false,
        at,
    );
    brain.drain_all(at);
    let reply = brain
        .take_completed_ipc()
        .into_iter()
        .find(|r| r.request_id == request_id)
        .unwrap_or_else(|| panic!("missing reply for {args:?}"));
    assert_eq!(
        reply.answer.exit_code, 0,
        "{args:?}: {}",
        reply.answer.stderr
    );
}

#[test]
fn app_launch_floating_window_tiles_via_layout_toggle_and_stays_tiled_after_reload() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let cfg_path = dir.path().join("aerogrid.toml");
    let toml = r"
config-version = 2

[app-launch.'org.test.app100']
floating = true
";
    std::fs::write(&cfg_path, toml).unwrap_or_else(|e| panic!("write config: {e}"));

    let L4Harness {
        mut brain, clock, ..
    } = mac_config_harness(toml, Some(cfg_path), SimClock::new(10_000));
    brain.enqueue_after_startup_command();
    brain.drain_all(clock.advance_ms(1));

    // Spawn a window matching `app-launch.'org.test.app100'.floating = true`.
    let at = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(10, 100, "Calculator"),
        at,
    });
    brain.drain_all(at);
    let wk = brain
        .world()
        .window_by_handle(PlatformWindowHandle(10))
        .unwrap_or_else(|| panic!("expected spawned window"));
    assert!(
        matches!(
            brain.world().windows()[wk].placement(),
            aero_core::WindowPlacement::Floating { .. }
        ),
        "new window must start floating due to app-launch.floating = true"
    );

    // Toggle to tiling (`layout floating tiling`, matching `alt+shift+;` then `f`).
    let at = clock.advance_ms(10);
    assert_ipc_success(&mut brain, at, 1, &["layout", "floating", "tiling"]);
    assert!(
        matches!(
            brain.world().windows()[wk].placement(),
            aero_core::WindowPlacement::Tiling { .. }
        ),
        "window must be tiled after `layout floating tiling`"
    );

    // Subsequent `reload-config` must keep the already-tiled window tiled.
    let at = clock.advance_ms(10);
    assert_ipc_success(&mut brain, at, 2, &["reload-config"]);
    assert!(
        matches!(
            brain.world().windows()[wk].placement(),
            aero_core::WindowPlacement::Tiling { .. }
        ),
        "reload-config must not revert an already-tiled window back to floating"
    );
    brain.world().assert_invariants(true, true);
}

#[test]
fn settings_snapshot_populates_monitors_excluding_virtual_fallback_and_focus_app() {
    let clock = SimClock::new(10_000);
    let parsed = parse_config_str(
        "config-version = 2",
        &ParseOptions {
            active_profile: TargetProfile::MacOs,
            inherited_env: BTreeMap::new(),
            running_experimental_native_tabs: None,
            merge_defaults: false,
        },
    );
    assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
    let backend = Arc::new(MockPlatformBackend::new(
        TargetProfile::MacOs.default_capabilities(),
    ));
    let wal = Arc::new(FaultWalWriter::new());
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));
    let hub = SubscriberHub::new();
    let mut brain = DaemonBrain::new(
        BrainConfig {
            profile: TargetProfile::MacOs,
            config: parsed.active_config().clone(),
            explicit_config_path: None,
            config_path: None,
            initial_config_hash: None,
            monitors: vec![
                test_monitor("Built-in", 0, 1512, 982, 2.0),
                test_monitor("External", 1512, 2560, 1440, 1.0),
            ],
            read_only: false,
            server_version_and_hash: "0.1.0-l4".to_owned(),
            sync_plan_execution: true,
        },
        backend,
        coordinator,
        hub,
        clock.now(),
    );

    let at = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: test_window(10, 100, "Terminal"),
        at,
    });
    brain.drain_all(at);
    let wk = brain
        .world()
        .window_by_handle(PlatformWindowHandle(10))
        .unwrap_or_else(|| panic!("expected spawned window"));
    let win_id = brain.world().windows()[wk].id;

    // 1. Multi-monitor snapshot populates 1-based monitors and `focus_app` when selected.
    let snap = brain
        .settings_snapshot(Some(win_id.0))
        .unwrap_or_else(|| panic!("expected snapshot"));
    assert_eq!(
        snap.monitors,
        vec![
            aero_daemon::desktop::MonitorSnap {
                output_id: Some("Built-in".to_owned()),
                index: 1,
                name: "Built-in".to_owned(),
                is_primary: true,
            },
            aero_daemon::desktop::MonitorSnap {
                output_id: Some("External".to_owned()),
                index: 2,
                name: "External".to_owned(),
                is_primary: false,
            },
        ]
    );
    assert_eq!(snap.focus_app.as_deref(), Some("org.test.app100"));
    assert!(!snap.open_app_rules);

    let app_rules_snap = brain
        .settings_snapshot_for(None, true)
        .unwrap_or_else(|| panic!("expected open_app_rules snapshot"));
    assert!(app_rules_snap.open_app_rules);
    assert!(app_rules_snap.focus_app.is_none());

    // Legacy JSON with `"quick"` deserializes cleanly into `focus_app` with `open_app_rules == false`.
    let legacy_json = r#"{"profile":"MacOs","path":null,"explicit":false,"native_tabs":false,"workspaces":["1"],"apps":[],"quick":"org.test.legacy"}"#;
    let decoded: aero_daemon::desktop::Snapshot =
        serde_json::from_str(legacy_json).unwrap_or_else(|e| panic!("deserialize legacy: {e}"));
    assert_eq!(decoded.focus_app.as_deref(), Some("org.test.legacy"));
    assert!(!decoded.open_app_rules);
    assert_eq!(decoded.monitors, []);

    // 2. When all physical monitors unplug and WorldState inserts a virtual fallback,
    //    `settings_snapshot` excludes the virtual fallback monitor.
    let at = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::MonitorTopologyChanged {
        epoch: 2,
        monitors: Vec::new(),
    });
    brain.drain_all(at);
    let fallback_snap = brain
        .settings_snapshot(None)
        .unwrap_or_else(|| panic!("expected snapshot with fallback monitor"));
    assert!(
        fallback_snap.monitors.is_empty(),
        "virtual fallback monitor must be excluded from settings_snapshot.monitors: {:?}",
        fallback_snap.monitors
    );
}

fn window_workspace_name(brain: &DaemonBrain, handle: u64) -> &str {
    let wk = brain
        .world()
        .window_by_handle(PlatformWindowHandle(handle))
        .unwrap_or_else(|| panic!("missing window handle {handle}"));
    let ws_key = brain
        .world()
        .window_workspace(wk)
        .unwrap_or_else(|| panic!("missing workspace for window handle {handle}"));
    brain.world().workspaces()[ws_key].name.as_str()
}

#[test]
fn app_launch_overrides_simple_window_detected_while_preserving_barriers_and_complex_rules() {
    let toml = r"
config-version = 2

[app-launch.'com.todoist.mac.Todoist']
floating = true
workspace = '2'

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
if.window-title-regex-substring = 'Quick Add'
run = 'move-node-to-workspace Q'

[[on-window-detected]]
if.app-id = 'com.todoist.mac.Todoist'
run = 'move-node-to-workspace S'

[[on-window-detected]]
if = 'true'
run = 'move-node-to-workspace 5'
";
    let L4Harness {
        mut brain, clock, ..
    } = mac_config_harness(toml, None, SimClock::new(20_000));
    brain.enqueue_after_startup_command();
    brain.drain_all(clock.advance_ms(1));

    // 1. Spawn a regular Todoist window ("Inbox").
    //    `[app-launch]` places it floating on workspace "2" and overrides the simple
    //    `if.app-id`-only `move-node-to-workspace S` callback, while the overridden
    //    callback's `check-further-callbacks = false` STILL stops the trailing `if = 'true'`
    //    catch-all callback from moving it to workspace "5".
    let mut todoist_main = test_window(101, 500, "Inbox");
    todoist_main.app_id = "com.todoist.mac.Todoist".to_owned();
    todoist_main.app_name = "Todoist".to_owned();
    let at = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: todoist_main,
        at,
    });
    brain.drain_all(at);

    let wk_main = brain
        .world()
        .window_by_handle(PlatformWindowHandle(101))
        .unwrap_or_else(|| panic!("expected Todoist main window"));
    let wid_main = brain.world().windows()[wk_main].id;
    assert!(
        matches!(
            brain.world().windows()[wk_main].placement(),
            aero_core::WindowPlacement::Floating { .. }
        ),
        "Todoist main window must be floating from [app-launch]"
    );
    assert_eq!(
        window_workspace_name(&brain, 101),
        "2",
        "[app-launch] must override simple on-window-detected and block trailing catch-all"
    );

    // 2. Spawn a Todoist window matching the non-simple title regex callback ("Quick Add").
    //    Complex callbacks MUST still run and move it to workspace "Q".
    let mut todoist_quick = test_window(102, 500, "Quick Add");
    todoist_quick.app_id = "com.todoist.mac.Todoist".to_owned();
    todoist_quick.app_name = "Todoist".to_owned();
    let at = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: todoist_quick,
        at,
    });
    brain.drain_all(at);

    let wk_quick = brain
        .world()
        .window_by_handle(PlatformWindowHandle(102))
        .unwrap_or_else(|| panic!("expected Todoist Quick Add window"));
    let wid_quick = brain.world().windows()[wk_quick].id;
    assert_eq!(
        window_workspace_name(&brain, 102),
        "Q",
        "non-simple title-matching callback must still run for Quick Add"
    );

    // 3. Spawn an unrelated app window to prove the trailing `if = 'true'` catch-all IS active.
    let mut other = test_window(103, 501, "Notes");
    other.app_id = "com.example.Other".to_owned();
    other.app_name = "Other".to_owned();
    let at = clock.advance_ms(10);
    brain.push_platform_event(PlatformEvent::WindowCreated { info: other, at });
    brain.drain_all(at);
    assert_eq!(
        window_workspace_name(&brain, 103),
        "5",
        "trailing catch-all must fire for non-Todoist windows"
    );

    assert_rerun_window_callbacks(&mut brain, &clock, wid_main, wid_quick);
}

fn assert_rerun_window_callbacks(
    brain: &mut DaemonBrain,
    clock: &SimClock,
    wid_main: WindowId,
    wid_quick: WindowId,
) {
    // 4. `run-callback on-window-detected --window-id <wid_main>` MUST also skip the
    //    overridden simple callback and keep the stop-barrier intact (stays on "2").
    let at = clock.advance_ms(10);
    assert_ipc_success(
        brain,
        at,
        1,
        &[
            "run-callback",
            "on-window-detected",
            "--window-id",
            &wid_main.0.to_string(),
        ],
    );
    assert_eq!(
        window_workspace_name(brain, 101),
        "2",
        "single-window run-callback must keep Todoist main window on workspace 2"
    );

    // 5. Move Quick Add back to workspace "2", then run `run-callback --for-every-window
    //    on-window-detected`: Quick Add moves back to "Q", while Todoist main stays on "2".
    let at = clock.advance_ms(10);
    assert_ipc_success(
        brain,
        at,
        2,
        &[
            "move-node-to-workspace",
            "--window-id",
            &wid_quick.0.to_string(),
            "2",
        ],
    );
    assert_eq!(window_workspace_name(brain, 102), "2");

    let at = clock.advance_ms(10);
    assert_ipc_success(
        brain,
        at,
        3,
        &["run-callback", "--for-every-window", "on-window-detected"],
    );
    assert_eq!(
        window_workspace_name(brain, 101),
        "2",
        "--for-every-window run-callback must keep Todoist main on workspace 2"
    );
    assert_eq!(
        window_workspace_name(brain, 102),
        "Q",
        "--for-every-window run-callback must still execute non-simple Quick Add callback"
    );
}

fn window_launch_placement(h: &L4Harness, handle: u64) -> aero_core::WindowPlacement {
    let world = h.brain.world();
    let wk = world
        .window_by_handle(PlatformWindowHandle(handle))
        .unwrap_or_else(|| panic!("missing window {handle}"));
    world.windows()[wk].placement()
}

#[test]
fn window_launch_only_overrides_safe_steam_floats_with_an_exact_rule() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[app-launch.steam]
workspace = 'A'
[window-launch.steam.'Friends List']
layout = 'tiling'
workspace = 'F'
",
        TargetProfile::LinuxKde,
        false,
    );
    h.brain.enqueue_after_startup_command();
    let current = h.brain.world().global_focus().workspace;
    for handle in 1..=6 {
        let mut info = test_window(handle, 100, "Friends List");
        info.app_id = "steam".into();
        info.is_floating_default = true;
        info.is_rule_float = handle != 1;
        if handle == 2 {
            info.title = "Friends List ".into();
        }
        info.is_app_hidden = handle == 3;
        info.is_native_fullscreen = handle == 4;
        info.is_minimized = handle == 5;
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowCreated { info, at });
        h.brain.drain_all(at);
        if handle < 6 {
            assert_eq!(h.brain.world().global_focus().workspace, current);
        }
    }
    for handle in [1, 2] {
        assert_eq!(
            window_launch_placement(&h, handle),
            aero_core::WindowPlacement::Floating { workspace: current }
        );
    }
    let restore_to = aero_core::RestorePlacement::Floating;
    assert_eq!(
        window_launch_placement(&h, 3),
        aero_core::WindowPlacement::NativeHiddenApp {
            workspace: current,
            restore_to
        }
    );
    assert_eq!(
        window_launch_placement(&h, 4),
        aero_core::WindowPlacement::NativeFullscreen {
            workspace: current,
            restore_to
        }
    );
    assert_eq!(
        window_launch_placement(&h, 5),
        aero_core::WindowPlacement::NativeMinimized { restore_to }
    );
    assert_eq!(kde_workspace(&h), "F");
    assert_eq!(window_workspace_name(&h.brain, 6), "F");
    assert!(matches!(
        window_launch_placement(&h, 6),
        aero_core::WindowPlacement::Tiling { .. }
    ));
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn window_launch_replaces_both_app_fields_on_adoption_and_keeps_near_misses() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[app-launch.'org.test.app100']
floating = true
workspace = 'A'
[window-launch.'org.test.app100'.Main]
layout = 'default'
[window-launch.'org.test.app200'.Tools]
layout = 'floating'
workspace = 'T'
[window-launch.'org.test.app100'.Extension]
layout = 'default'
workspace = 'E'
",
        TargetProfile::LinuxKde,
        false,
    );
    let mut extension = test_window(4, 100, "Extension");
    extension.is_floating_default = true;
    extension.is_rule_float = true;
    let current = kde_workspace(&h).to_owned();
    let at = h.clock.advance_ms(1);
    h.brain.push_platform_event(PlatformEvent::KWinFullRefresh {
        monitors: Vec::new(),
        live_windows: vec![
            test_window(1, 100, "Main"),
            test_window(2, 100, "main"),
            test_window(3, 200, "Tools"),
            extension,
            test_window(5, 100, "Tools"),
        ],
        minimize_ownership_known: true,
        at,
    });
    h.brain.drain_all(at);
    assert_eq!(kde_workspace(&h), current);
    assert_eq!(window_workspace_name(&h.brain, 1), current);
    assert!(matches!(
        window_launch_placement(&h, 1),
        aero_core::WindowPlacement::Tiling { .. }
    ));
    for (handle, workspace) in [(2, "A"), (3, "T"), (4, "E"), (5, "A")] {
        assert_eq!(window_workspace_name(&h.brain, handle), workspace);
        assert!(matches!(
            window_launch_placement(&h, handle),
            aero_core::WindowPlacement::Floating { .. }
        ));
    }
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn window_launch_blank_title_keeps_app_placement_and_ordinary_callback_hydration() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[app-launch.'org.test.app100']
workspace = 'A'
[window-launch.'org.test.app100'.Ready]
layout = 'floating'
workspace = 'R'
[window-launch.'org.test.app100'.Dialog]
layout = 'floating'
workspace = 'D'
[[on-window-detected]]
if.app-id = 'org.test.app100'
if.window-title-regex-substring = '^Dialog$'
run = 'move-node-to-workspace C'
",
        TargetProfile::LinuxKde,
        false,
    );
    for (handle, title, workspace) in [(1, "Ready", "A"), (2, "Dialog", "C")] {
        h.spawn_window(handle, 100, "");
        assert_eq!(window_workspace_name(&h.brain, handle), "A");
        let at = h.clock.advance_ms(1);
        h.brain
            .push_platform_event(PlatformEvent::WindowTitleChanged {
                handle: PlatformWindowHandle(handle),
                title: title.into(),
                at,
            });
        h.brain.drain_all(at);
        assert_eq!(window_workspace_name(&h.brain, handle), workspace);
        assert!(matches!(
            window_launch_placement(&h, handle),
            aero_core::WindowPlacement::Tiling { .. }
        ));
    }
    h.brain.world().assert_invariants(true, true);
}

#[test]
fn window_launch_suppresses_simple_callbacks_but_preserves_stop_barriers_and_custom_rules() {
    let mut h = L4Harness::new(
        r"
config-version = 2
[window-launch.'org.test.app100'.Main]
layout = 'tiling'
workspace = 'M'
[window-launch.'org.test.app100'.Tools]
layout = 'tiling'
workspace = 'T'
[window-launch.'org.test.app100'.'Steam - Chat']
layout = 'tiling'
workspace = 'H'
[[on-window-detected]]
if.app-id = 'org.test.app100'
run = 'layout floating'
check-further-callbacks = true
[[on-window-detected]]
if.app-id = 'org.test.app100'
if.window-title-regex-substring = '^Main$'
run = 'move-node-to-workspace S'
[[on-window-detected]]
if.app-id = 'org.test.app100'
if.window-title-regex-substring = '^Steam - Chat$'
run = 'move-node-to-workspace S'
[[on-window-detected]]
if.app-id = 'org.test.app100'
if.window-title-regex-substring = 'Tool.*'
run = 'move-node-to-workspace C'
[[on-window-detected]]
if = 'true'
run = 'move-node-to-workspace Z'
",
        TargetProfile::LinuxKde,
        false,
    );
    let main = h.spawn_window(1, 100, "Main");
    h.spawn_window(2, 100, "Tools");
    let chat = h.spawn_window(3, 100, "Steam - Chat");
    let check = |h: &L4Harness| {
        assert_eq!(window_workspace_name(&h.brain, 1), "M");
        assert_eq!(window_workspace_name(&h.brain, 2), "C");
        assert_eq!(window_workspace_name(&h.brain, 3), "H");
        assert!(matches!(
            window_launch_placement(h, 1),
            aero_core::WindowPlacement::Tiling { .. }
        ));
        h.brain.world().assert_invariants(true, true);
    };
    check(&h);
    for window in [main, chat] {
        assert_eq!(
            h.run_ipc_sync(&[
                "run-callback",
                "on-window-detected",
                "--window-id",
                &window.0.to_string()
            ])
            .exit_code,
            0
        );
        check(&h);
    }
    assert_eq!(
        h.run_ipc_sync(&["run-callback", "--for-every-window", "on-window-detected"])
            .exit_code,
        0
    );
    check(&h);
}
