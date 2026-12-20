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
    linux_fixture(
        TargetProfile::LinuxGnome,
        "",
        Arc::new(FaultWalWriter::new()),
    )
}

fn linux_fixture(
    profile: TargetProfile,
    settings: &str,
    writer: Arc<dyn crate::WalWriter>,
) -> (
    Owner,
    BrainConfig,
    Arc<MockPlatformBackend>,
    Arc<PlanCoordinator>,
) {
    let parsed = parse_config_str(
        &format!("config-version = 2\npersistent-workspaces = ['1','2']\n{settings}"),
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
    if profile == TargetProfile::LinuxGnome {
        backend.set_gnome_epoch(1);
    }
    let (store, receiver) = Store::new();
    let mut coord = PlanCoordinator::new(
        backend.clone(),
        writer,
        crate::PlanCoordinatorConfig::default(),
    );
    coord.loaded = Some(store.clone());
    (
        Owner {
            store,
            receiver,
            backend: match profile {
                TargetProfile::LinuxX11 => "x11",
                TargetProfile::LinuxKde => "kde",
                _ => "gnome",
            },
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
async fn only_x11_uses_the_backend_clock_origin() {
    for profile in [
        TargetProfile::LinuxX11,
        TargetProfile::LinuxGnome,
        TargetProfile::LinuxKde,
    ] {
        let (owner, cfg, backend, coord) =
            linux_fixture(profile, "", Arc::new(FaultWalWriter::new()));
        let origin = Instant::now();
        let handle = DaemonHandle::spawn_with_clock_origin_and_options(
            cfg,
            backend,
            coord,
            SubscriberHub::new(),
            origin,
            true,
        );
        assert_eq!(
            owner.store.x11_origin.get().copied(),
            (profile == TargetProfile::LinuxX11).then_some(origin)
        );
        handle.stop_actor_without_restore().await;
        assert_eq!(owner.snapshot(true)["handoff"], true);
    }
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

#[test]
fn real_hotkey_focus_hook_suspends_without_measuring_its_rpc() {
    let (owner, cfg, backend, coord) = linux_fixture(
        TargetProfile::LinuxX11,
        "on-focus-changed = ['mode service']\n[mode.main.binding]\nalt-2 = 'workspace 2'\n[mode.service.binding]\nesc = 'mode main'",
        Arc::new(FaultWalWriter::new()),
    );
    let clock = SimClock::new(0);
    let mut brain = DaemonBrain::new(
        cfg,
        backend.clone(),
        coord,
        SubscriberHub::new(),
        clock.now(),
    );
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: window(10),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    assert!(!brain.has_active_transaction());
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: 1,
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    assert!(brain.has_active_transaction());
    let token = backend
        .dispatches()
        .into_iter()
        .rev()
        .find_map(|d| match d {
            aero_platform::mock::MockDispatch::SetActiveBindings { token, mode, .. }
                if mode == "service" =>
            {
                Some(token)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("focus hook did not dispatch"));
    brain.push_platform_event(PlatformEvent::RpcResult {
        token,
        result: Ok(aero_platform::RpcPayload::BindingsApplied {
            mode: "service".into(),
            warnings: vec![],
        }),
        at: clock.advance_ms(100),
    });
    brain.drain_all(clock.now());
    assert_eq!(brain.active_mode(), Some("service"));
    assert!(!brain.has_active_transaction());
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["suspended"], 1);
    assert_eq!(data["resumed"], 1);
    assert_eq!(data["transactions"][0]["origin"], "hotkey");
    assert_eq!(data["transactions"][0]["kind"], "hide");
    assert_eq!(data["transactions"][0]["outcome"], "suspended");
    assert!(data["transactions"][0]["ns"].is_null());
    assert!(data["transactions"][1].is_null());
}

#[tokio::test]
async fn rejected_show_has_no_worker_and_rejected_hide_keeps_physical_success() {
    for (mixed, supersede) in [(true, true), (true, false), (false, false)] {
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
        let packet = brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("missing switch"));
        let id = packet.plan.plan_id;
        let seq = packet.plan.wal_seq;
        if supersede {
            let newer = coord.clone();
            backend.before_next_gnome_show(move || newer.mark_latest_plan_id(id + 1));
        } else {
            backend.set_gnome_queue_full(true);
        }
        let outcomes = coord.execute_packet_async(packet).await;
        if supersede {
            assert_eq!(outcomes, []);
        } else {
            assert!(
                matches!(outcomes.as_slice(), [ApplyOutcome::GnomeHideRejected {
                cancelled_at_show, ..
            }] if *cancelled_at_show == mixed)
            );
        }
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
            if supersede {
                "superseded"
            } else if mixed {
                "stage_a_rejected"
            } else {
                "submitted"
            }
        );
        assert!(data["attempts"][1].is_null());
        let attempt = &data["attempts"][0];
        assert!(attempt.get("show_us").is_none());
        assert!(attempt.get("hide_us").is_none());
        assert!(attempt.get("invalid").is_none());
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

#[tokio::test]
async fn x11_hotkey_returns_follow_the_actual_packet_and_supersession() {
    for supersede in [false, true] {
        let (owner, cfg, backend, coord) = linux_fixture(
            TargetProfile::LinuxX11,
            "[mode.main.binding]\nalt-2 = 'workspace 2'",
            Arc::new(FaultWalWriter::new()),
        );
        let origin = Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(|| panic!("test origin"));
        assert!(owner.store.x11_origin.set(origin).is_ok());
        let clock = SimClock::new(0);
        let mut brain = DaemonBrain::new(
            cfg,
            backend,
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        for (id, target) in [(10, "2"), (20, "1")] {
            brain.push_platform_event(PlatformEvent::WindowCreated {
                info: window(id),
                at: clock.advance_ms(1),
            });
            brain.drain_all(clock.now());
            for packet in brain.take_pending_async_plans() {
                assert_eq!(coord.clone().execute_packet_async(packet).await, []);
            }
            brain.submit_ipc_request(id.into(), request(target), false, clock.advance_ms(1));
            brain.drain_all(clock.now());
            for packet in brain.take_pending_async_plans() {
                assert_eq!(coord.clone().execute_packet_async(packet).await, []);
            }
        }
        let at = clock.advance_ms(1);
        brain.push_platform_event(PlatformEvent::HotkeyTriggered { binding_id: 1, at });
        brain.drain_all(clock.advance_ms(30));
        let mut packets = brain.take_pending_async_plans();
        assert_eq!(packets.len(), 1);
        let packet = packets.remove(0);
        let plan = packet.plan.plan_id;
        assert_eq!(
            packet.plan.show_and_move[0].handle,
            PlatformWindowHandle(20)
        );
        assert_eq!(packet.plan.hides[0].handle, PlatformWindowHandle(10));
        let execute = coord.clone().execute_packet_async(packet);
        tokio::pin!(execute);
        if supersede {
            // Poll through Stage A up to the mixed plan's arrival barrier.
            tokio::select! {
                biased;
                _ = &mut execute => panic!("missing arrival barrier"),
                () = std::future::ready(()) => coord.mark_latest_plan_id(plan + 1),
            }
        }
        let _ = execute.await;
        brain.handoff_loaded();
        let data = owner.snapshot(true);
        assert!(data["attempts"][0]["show_us"].is_null());
        assert!(data["attempts"][0]["hide_us"].is_number());
        let tx = &data["transactions"][2];
        assert_eq!(tx["ingress_us"], at.0);
        assert_eq!(tx["plan"], plan);
        let attempt = data["attempts"]
            .as_array()
            .and_then(|a| a.last())
            .unwrap_or_else(|| panic!("attempt"));
        assert_eq!(attempt["plan"], plan);
        assert_eq!(attempt["seq"], tx["seq"]);
        assert_eq!(attempt["invalid"], false);
        let show = attempt["show_us"]
            .as_u64()
            .unwrap_or_else(|| panic!("show"));
        assert!(show >= 1_000_000);
        if supersede {
            assert_eq!(attempt["admission"], "superseded");
            assert!(attempt["hide_us"].is_null());
        } else {
            assert_eq!(attempt["admission"], "dispatched");
            assert!(attempt["hide_us"].as_u64().is_some_and(|hide| hide >= show));
        }
    }
}

#[test]
fn delayed_hotkey_keeps_ingress_before_advanced_brain_clock() {
    let (owner, cfg, backend, coord) = linux_fixture(
        TargetProfile::LinuxX11,
        "[mode.main.binding]\nalt-2 = 'workspace 2'",
        Arc::new(FaultWalWriter::new()),
    );
    let clock = SimClock::new(0);
    let ingress = clock.advance_ms(2);
    let mut brain = DaemonBrain::new(
        cfg,
        backend,
        coord,
        SubscriberHub::new(),
        clock.advance_ms(30),
    );
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: 1,
        at: ingress,
    });
    brain.drain_all(clock.advance_ms(15));
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    let tx = &data["transactions"][0];
    assert_eq!(tx["origin"], "hotkey");
    assert_eq!(tx["target"], 2);
    assert_eq!(tx["ingress_us"], 2_000);
    assert_eq!(tx["kind"], "none");
}

#[test]
fn continuation_and_overflow_do_not_replace_first_entry() {
    let (owner, _, _, _) = fixture();
    let mut actor = owner.store.actor().unwrap_or_else(|| panic!("actor"));
    let ParsedCmd::Cmd(cmd) = parse_cmd_args(&["workspace".into(), "2".into()]) else {
        panic!("command")
    };
    let tx = QueuedTransaction {
        hotkey_at: Some(aero_platform::SimInstant(17)),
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

struct GatedWriter {
    disk: crate::DiskWalWriter,
    entered: tokio::sync::Notify,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl crate::WalWriter for GatedWriter {
    fn write_wal(&self, doc: &crate::WalDocument) -> std::io::Result<()> {
        self.entered.notify_one();
        self.release
            .lock()
            .map_err(|_| std::io::Error::other("gate"))?
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(std::io::Error::other)?;
        self.disk.write_wal(doc)
    }

    fn prune_wal(&self, doc: &crate::WalDocument) -> std::io::Result<()> {
        self.disk.prune_wal(doc)
    }
}

#[test]
fn coordinator_drain_does_not_fence_timed_out_writer() -> Result<(), Box<dyn std::error::Error>> {
    // A single blocking worker makes a subsequent test-only barrier a
    // deterministic witness that the detached closure has returned.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        for late in [false, true] {
            let dir = tempfile::tempdir()?;
            let (release, rx) = std::sync::mpsc::sync_channel(1);
            let gate = Arc::new(GatedWriter {
                disk: crate::DiskWalWriter::new(dir.path().join("state/recovery.json")),
                entered: tokio::sync::Notify::new(),
                release: std::sync::Mutex::new(rx),
            });
            let (owner, cfg, backend, coord) =
                linux_fixture(TargetProfile::LinuxX11, "", gate.clone());
            let clock = SimClock::new(0);
            let mut brain = DaemonBrain::new(
                cfg,
                backend.clone(),
                coord.clone(),
                SubscriberHub::new(),
                clock.now(),
            );
            brain.push_platform_event(PlatformEvent::WindowCreated {
                info: window(10),
                at: clock.advance_ms(1),
            });
            brain.drain_all(clock.now());
            brain.submit_ipc_request(1, request("2"), false, clock.advance_ms(1));
            brain.drain_all(clock.now());
            let packet = brain.take_pending_async_plans().pop().ok_or("no packet")?;
            assert_eq!(packet.plan.hides.len(), 1);
            let job = tokio::spawn(coord.clone().execute_packet_async(packet));
            gate.entered.notified().await;
            tokio::time::advance(
                crate::PlanCoordinatorConfig::default().wal_timeout
                    + std::time::Duration::from_millis(1),
            )
            .await;
            assert!(matches!(
                job.await?.as_slice(),
                [ApplyOutcome::WalFailed {
                    kind: aero_platform::backend::WalFailure::Deadline,
                    ..
                }]
            ));
            brain.handoff_loaded();
            coord.wait_in_flight_idle().await;
            assert!(!backend.is_hidden(PlatformWindowHandle(10)));
            if !late {
                release.send(())?;
                tokio::task::spawn_blocking(|| ()).await?;
            }
            let data = owner.snapshot(true);
            if late {
                release.send(())?;
                tokio::task::spawn_blocking(|| ()).await?;
            }
            assert!(crate::read_and_verify_wal(gate.disk.path())?.is_some());
            let attempt = &data["attempts"][0];
            assert_eq!(attempt["verdict"], "deadline");
            assert_eq!(attempt["admission"], "blocked");
            assert_eq!(attempt["worker"], if late { "unfinished" } else { "ok" });
            assert_eq!(attempt["ns"].is_null(), late);
        }
        Ok(())
    })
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
