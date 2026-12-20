use std::sync::Arc;
use std::time::Instant;

use aero_cli_args::{ParsedCmd, Shell, parse_cmd_args};
use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_ipc::{ClientRequest, server::IpcServiceHandler, subscribe::SubscriberHub};
use aero_platform::{
    ApplyOutcome, Clock, CoordSpace, MonitorInfo, PlatformEvent, PlatformWindowHandle, Rect,
    SimClock, WindowCreationInfo, mock::MockPlatformBackend,
};

use super::{ATTEMPTS, Owner, Store, TRANSACTIONS};
use crate::brain::{QueuedTransaction, TransactionOrigin};
use crate::{BrainConfig, DaemonBrain, DaemonHandle, FaultWalWriter, PlanCoordinator};

fn fixture() -> (
    Owner,
    BrainConfig,
    Arc<MockPlatformBackend>,
    Arc<PlanCoordinator>,
) {
    let profile = TargetProfile::LinuxGnome;
    let parsed = parse_config_str(
        "config-version = 2\npersistent-workspaces = ['1','2']",
        &ParseOptions {
            active_profile: profile,
            inherited_env: std::collections::BTreeMap::new(),
            running_experimental_native_tabs: None,
        },
    );
    assert_eq!(parsed.errors, []);
    let cfg = BrainConfig {
        profile,
        config: parsed.active_config().clone(),
        explicit_config_path: None,
        config_path: None,
        initial_config_hash: None,
        read_only: false,
        sync_plan_execution: false,
        server_version_and_hash: String::new(),
        monitors: vec![MonitorInfo {
            id: "m".into(),
            name: "m".into(),
            is_primary: true,
            rect: Rect::new(0, 0, 800, 600),
            work_area: Rect::new(0, 0, 800, 600),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        }],
    };
    let backend = Arc::new(MockPlatformBackend::new(profile.default_capabilities()));
    backend.set_gnome_epoch(1);
    let (store, receiver) = Store::new();
    let mut coord = PlanCoordinator::new(
        backend.clone(),
        Arc::new(FaultWalWriter::new()),
        crate::PlanCoordinatorConfig::default(),
    );
    coord.loaded = Some(store.clone());
    (
        Owner {
            store,
            receiver,
            backend: "gnome",
        },
        cfg,
        backend,
        Arc::new(coord),
    )
}

fn request(target: &str) -> ClientRequest {
    ClientRequest::new(
        vec!["workspace".into(), target.into()],
        String::new(),
        None,
        None,
    )
}

#[tokio::test]
async fn closed_inbox_implies_handoff_on_both_exit_paths() {
    for autonomous in [false, true] {
        let (owner, cfg, backend, coord) = fixture();
        let handle = DaemonHandle::spawn_with_clock_origin_and_options(
            cfg,
            backend,
            coord,
            SubscriberHub::new(),
            Instant::now(),
            true,
        );
        assert_eq!(handle.handle_rpc(request("1"), 2, false).await.exit_code, 0);
        if autonomous {
            handle
                .send_platform_event(PlatformEvent::ShutdownRequested)
                .await;
        }
        handle.stop_actor_without_restore().await;
        let data = owner.snapshot(true);
        assert_eq!(data["handoff"], true);
        assert_eq!(data["transactions"][0]["target"], 1);
        assert_eq!(data["transactions"][0]["kind"], "none");
    }
}

fn window(id: u32) -> WindowCreationInfo {
    WindowCreationInfo {
        handle: PlatformWindowHandle(id.into()),
        pid: id,
        process_start_time: 1000 + u64::from(id),
        app_id: "org.example".into(),
        app_name: "private".into(),
        title: "private".into(),
        frame: Rect::new(0, 0, 800, 600),
        is_floating_default: false,
        is_native_fullscreen: false,
        is_minimized: false,
        is_xwayland: false,
    }
}

#[tokio::test]
async fn rejected_show_has_no_worker_and_rejected_hide_keeps_physical_success() {
    for mixed in [true, false] {
        let (owner, cfg, backend, coord) = fixture();
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(
            cfg,
            backend.clone(),
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        brain.push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
                epoch: 1,
                owned: std::collections::BTreeSet::new(),
                ambiguous: std::collections::BTreeSet::new(),
            })),
            minimize_ownership_known: true,
            monitors,
            live_windows: vec![window(10)],
            at: clock.now(),
        });
        brain.drain_all(clock.now());
        let _ = brain.take_pending_async_plans();
        brain.submit_ipc_request(1, request("2"), false, clock.advance_ms(1));
        brain.drain_all(clock.now());
        if mixed {
            for packet in brain.take_pending_async_plans() {
                assert_eq!(coord.clone().execute_packet_async(packet).await, []);
            }
            brain.push_platform_event(PlatformEvent::WindowCreated {
                info: window(20),
                at: clock.advance_ms(1),
            });
            brain.drain_all(clock.now());
            // Deliberately drop the replacement packet created by the new
            // window. Its carried hide is a separate, unfinished intent.
            let dropped = brain.take_pending_async_plans();
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].plan.hides.len(), 1);
            brain.submit_ipc_request(2, request("1"), false, clock.advance_ms(1));
            brain.drain_all(clock.now());
        }
        backend.set_gnome_queue_full(true);
        let packet = brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("missing switch"));
        let id = packet.plan.plan_id;
        let seq = packet.plan.wal_seq;
        let outcomes = coord.execute_packet_async(packet).await;
        assert!(
            matches!(outcomes.as_slice(),[ApplyOutcome::GnomeHideRejected{cancelled_at_show,..}] if *cancelled_at_show == mixed)
        );
        brain.handoff_loaded();
        let data = owner.snapshot(true);
        let index = usize::from(mixed);
        assert_eq!(data["transactions"][index]["plan"], id);
        assert_eq!(data["transactions"][index]["seq"], seq);
        assert_eq!(data["transactions"][index]["kind"], "hide");
        if mixed {
            assert_eq!(data["intents"][1]["disposition"], "unfinished");
            assert_ne!(data["intents"][1]["plan"], id);
        }
        let intent = &data["intents"][index * 2];
        assert_eq!(intent["plan"], id);
        assert_eq!(intent["seq"], seq);
        assert_eq!(
            intent["disposition"],
            if mixed {
                "stage_a_rejected"
            } else {
                "submitted"
            }
        );
        assert!(data["attempts"][1].is_null());
        let attempt = &data["attempts"][0];
        assert_eq!(attempt["worker"], "ok");
        assert!(attempt["ns"].is_number());
        assert_eq!(attempt["verdict"], "ack");
        assert_eq!(
            attempt["admission"],
            if mixed { "accepted" } else { "rejected" }
        );
        assert!(!data.to_string().contains("private"));
    }
}

#[test]
fn continuation_and_overflow_do_not_replace_first_entry() {
    let (owner, _, _, _) = fixture();
    let mut actor = owner.store.actor().unwrap_or_else(|| panic!("actor"));
    let ParsedCmd::Cmd(cmd) = parse_cmd_args(&["workspace".into(), "2".into()]) else {
        panic!("command")
    };
    let tx = QueuedTransaction {
        origin: TransactionOrigin::Hotkey {
            binding_id: 1,
            mode: "main".into(),
            binding_label: "alt-2".into(),
        },
        shell: Shell::Cmd(cmd),
        anchor_window: None,
        anchor_workspace: None,
    };
    actor.activate(&tx);
    actor.enter();
    actor.finish(None);
    actor.enter();
    actor.finish(Some(0));
    let mut clocks = Vec::with_capacity(TRANSACTIONS);
    let mut publications = Vec::with_capacity(TRANSACTIONS);
    for _ in 1..TRANSACTIONS {
        let clock = Instant::now();
        clocks.push(clock.elapsed().as_nanos());
        actor.activate(&tx);
        actor.enter();
        let start = Instant::now();
        actor.finish(Some(0));
        publications.push(start.elapsed().as_nanos());
    }
    actor.activate(&tx);
    actor.enter();
    actor.finish(Some(0));
    // Diagnostic controls only: the record probe includes its end clock.
    // Never subtract percentiles or gate host-dependent timings in unit tests.
    for (label, mut samples) in [("clock pair", clocks), ("Brain finish", publications)] {
        samples.sort_unstable();
        eprintln!(
            "{label} control n={} p99={} ns",
            samples.len(),
            samples[(99 * samples.len()).div_ceil(100) - 1]
        );
    }
    actor.handoff();
    let data = owner.snapshot(true);
    assert_eq!(data["suspended"], 1);
    assert_eq!(data["resumed"], 1);
    assert_eq!(data["overflow"]["transactions"], 1);
    assert_eq!(data["transactions"][0]["origin"], "hotkey");
    assert_eq!(data["transactions"][0]["outcome"], "suspended");
    assert!(data["transactions"][0]["ns"].is_null());
    assert_eq!(
        data["transactions"][TRANSACTIONS - 1]["ordinal"],
        TRANSACTIONS
    );
}

#[test]
fn detached_completion_is_independent_of_deadline_and_snapshot() {
    let (owner, _, _, _) = fixture();
    let mut plan = aero_platform::DesiredLayoutPlan {
        x11_show_lifetimes: vec![],
        plan_id: 0,
        wal_seq: 1,
        topology_epoch: 1,
        show_and_move: vec![],
        hides: vec![aero_platform::WindowHideOp {
            handle: PlatformWindowHandle(10),
            tx_gen: 1,
            topology_epoch: 1,
            method: aero_platform::HideMethod::WaylandMinimize,
            park_position: None,
            resize_park: None,
            restore_rect: Rect::new(0, 0, 800, 600),
        }],
        recovery_entries: vec![],
        focus: None,
        warp_pointer: None,
        suppress_focus_from_hiding: smallvec::SmallVec::new(),
    };
    let mut workers = Vec::new();
    for id in 1..=ATTEMPTS + 1 {
        plan.plan_id = id as u64;
        owner.store.record(&plan);
        if let Some(attempt) = owner.store.reserve(&plan) {
            attempt.verdict("deadline");
            attempt.admit(true, false, false, None);
            workers.push(attempt);
        }
    }
    workers[0].complete("ok", Some(270_000));
    let data = owner.snapshot(false);
    workers[1].complete("ok", Some(10_000));
    assert_eq!(workers[1].completion(), ("unfinished", None));
    assert_eq!(data["handoff"], false);
    assert_eq!(data["restored"], false);
    assert_eq!(data["overflow"]["attempts"], 1);
    assert_eq!(data["overflow"]["intents"], 1);
    assert_eq!(data["attempts"][0]["ns"], 270_000);
    assert_eq!(data["attempts"][0]["plan"], 1);
    assert_eq!(data["attempts"][0]["worker"], "ok");
    assert_eq!(data["attempts"][0]["verdict"], "deadline");
    assert_eq!(data["attempts"][0]["admission"], "blocked");
    assert_eq!(data["attempts"][1]["worker"], "unfinished");
    assert!(data["attempts"][1]["ns"].is_null());
}

#[cfg(target_os = "linux")]
#[test]
fn export_is_private_and_never_replaces_existing_files() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("probe");
    super::write(&path, &serde_json::json!({"version":1}))?;
    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    assert!(super::write(&path, &serde_json::Value::Null).is_err());
    assert_eq!(std::fs::read_to_string(path)?, r#"{"version":1}"#);
    Ok(())
}
