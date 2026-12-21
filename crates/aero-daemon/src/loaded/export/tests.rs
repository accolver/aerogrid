use std::sync::Arc;
use std::time::Instant;

use aero_cli_args::{ParsedCmd, Shell, parse_cmd_args};
use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_ipc::{ClientRequest, server::IpcServiceHandler, subscribe::SubscriberHub};
use aero_platform::{
    ApplyOutcome, Clock, CoordSpace, MonitorInfo, PlatformEvent, PlatformWindowHandle, Rect,
    SimClock, WindowCreationInfo, mock::MockPlatformBackend,
};

use super::{ATTEMPTS, DISPATCHES, Owner, Store, TRANSACTIONS};
use crate::brain::{QueuedTransaction, TransactionOrigin};
use crate::{BrainConfig, DaemonBrain, DaemonHandle, FaultWalWriter, PlanCoordinator};

#[cfg(target_os = "linux")]
mod kwin;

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
        hotkey_epoch: None,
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
            corner_attempt: None,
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

struct HookedGnomeBackend {
    inner: Arc<MockPlatformBackend>,
    before_bindings: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    before_hide: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    after_show_admit: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    after_hide_admit: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookedGnomeBackend {
    fn new(inner: Arc<MockPlatformBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            before_bindings: std::sync::Mutex::new(None),
            before_hide: std::sync::Mutex::new(None),
            after_show_admit: std::sync::Mutex::new(None),
            after_hide_admit: std::sync::Mutex::new(None),
        })
    }

    fn before_next_hide(&self, hook: impl FnOnce() + Send + 'static) {
        if let Ok(mut slot) = self.before_hide.lock() {
            *slot = Some(Box::new(hook));
        }
    }

    fn after_next_show_admit(&self, hook: impl FnOnce() + Send + 'static) {
        if let Ok(mut slot) = self.after_show_admit.lock() {
            *slot = Some(Box::new(hook));
        }
    }

    fn after_next_hide_admit(&self, hook: impl FnOnce() + Send + 'static) {
        if let Ok(mut slot) = self.after_hide_admit.lock() {
            *slot = Some(Box::new(hook));
        }
    }
}

impl aero_platform::PlatformBackend for HookedGnomeBackend {
    fn capabilities(&self) -> aero_platform::BackendCapabilities {
        self.inner.capabilities()
    }

    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<aero_platform::WindowShowMoveOp>) {
        self.inner.dispatch_show_and_move(plan_id, ops);
        if let Some(hook) = self
            .after_show_admit
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            hook();
        }
    }

    fn dispatch_gnome_show(
        &self,
        epoch: u64,
        plan_id: u64,
        ops: Vec<aero_platform::WindowShowMoveOp>,
        restore_only: bool,
        admit: &dyn Fn() -> bool,
    ) -> bool {
        let accepted = self
            .inner
            .dispatch_gnome_show(epoch, plan_id, ops, restore_only, admit);
        if accepted {
            if let Some(hook) = self
                .after_show_admit
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
            {
                hook();
            }
        }
        accepted
    }

    fn dispatch_gnome_hide(
        &self,
        epoch: u64,
        plan_id: u64,
        hides: Vec<aero_platform::WindowHideOp>,
        focus: Option<aero_platform::FocusOp>,
        admit: &dyn Fn() -> bool,
    ) -> bool {
        if let Some(hook) = self
            .before_hide
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            hook();
        }
        let accepted = self
            .inner
            .dispatch_gnome_hide(epoch, plan_id, hides, focus, admit);
        if accepted {
            if let Some(hook) = self
                .after_hide_admit
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
            {
                hook();
            }
        }
        accepted
    }

    fn dispatch_gnome_warp(
        &self,
        epoch: u64,
        plan_id: u64,
        point: aero_platform::Point,
        admit: &dyn Fn() -> bool,
    ) -> bool {
        self.inner.dispatch_gnome_warp(epoch, plan_id, point, admit)
    }

    fn dispatch_hide_and_focus(
        &self,
        plan_id: u64,
        hides: Vec<aero_platform::WindowHideOp>,
        focus: Option<aero_platform::FocusOp>,
    ) {
        self.inner.dispatch_hide_and_focus(plan_id, hides, focus);
        if let Some(hook) = self
            .after_hide_admit
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            hook();
        }
    }

    fn dispatch_warp_pointer(&self, plan_id: u64, point: aero_platform::Point) {
        self.inner.dispatch_warp_pointer(plan_id, point);
    }

    fn set_active_bindings_async(
        &self,
        token: aero_platform::CommandToken,
        mode: &str,
        keymap: Arc<aero_platform::CompiledKeymap>,
    ) {
        if let Some(hook) = self
            .before_bindings
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            hook();
        }
        self.inner.set_active_bindings_async(token, mode, keymap);
    }

    fn request_full_refresh(&self, epoch: u64) {
        self.inner.request_full_refresh(epoch);
    }

    fn close_window_async(
        &self,
        token: aero_platform::CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    ) {
        self.inner.close_window_async(token, handle, quit_if_last);
    }

    fn fetch_window_titles_async(
        &self,
        token: aero_platform::CommandToken,
        handles: Vec<PlatformWindowHandle>,
    ) {
        self.inner.fetch_window_titles_async(token, handles);
    }

    fn dump_window_debug_info_async(
        &self,
        token: aero_platform::CommandToken,
        handle: PlatformWindowHandle,
    ) {
        self.inner.dump_window_debug_info_async(token, handle);
    }

    fn query_pointer_position_async(&self, token: aero_platform::CommandToken) {
        self.inner.query_pointer_position_async(token);
    }

    fn adjust_volume_async(&self, token: aero_platform::CommandToken, op: aero_platform::VolumeOp) {
        self.inner.adjust_volume_async(token, op);
    }

    fn set_login_item_async(&self, token: aero_platform::CommandToken, enabled: bool) {
        self.inner.set_login_item_async(token, enabled);
    }

    fn set_native_window_state_async(
        &self,
        token: aero_platform::CommandToken,
        handle: PlatformWindowHandle,
        op: aero_platform::NativeWindowStateOp,
    ) {
        self.inner.set_native_window_state_async(token, handle, op);
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[aero_platform::RecoveryEntry],
        timeout: std::time::Duration,
    ) -> aero_platform::RestoreSummary {
        self.inner.restore_all_windows_blocking(entries, timeout)
    }
}

const GNOME_CHORD_BINDINGS: &str =
    "[mode.main.binding]\nalt-1 = 'workspace 1'\nalt-2 = 'workspace 2'";
const BINDING_ALT_1: u32 = 1;
const BINDING_ALT_2: u32 = 2;

fn gnome_chord_fixture(
    writer: Arc<dyn crate::WalWriter>,
) -> (
    Owner,
    BrainConfig,
    Arc<MockPlatformBackend>,
    Arc<HookedGnomeBackend>,
    Arc<PlanCoordinator>,
) {
    let (_, cfg, inner, _) = linux_fixture(
        TargetProfile::LinuxGnome,
        GNOME_CHORD_BINDINGS,
        writer.clone(),
    );
    let hooked = HookedGnomeBackend::new(inner.clone());
    let (store, receiver) = Store::with_gnome_chords(true);
    let mut coord = PlanCoordinator::new(
        hooked.clone(),
        writer,
        crate::PlanCoordinatorConfig::default(),
    );
    coord.loaded = Some(store.clone());
    let owner = Owner {
        store,
        receiver,
        backend: "gnome",
    };
    (owner, cfg, inner, hooked, Arc::new(coord))
}

fn gnome_hello(
    epoch: u64,
    monitors: Vec<MonitorInfo>,
    live_windows: Vec<WindowCreationInfo>,
    at: aero_platform::SimInstant,
) -> PlatformEvent {
    PlatformEvent::BridgeReconnected {
        gnome: Some(Box::new(aero_platform::backend::GnomeSnapshot {
            epoch,
            owned: std::collections::BTreeSet::new(),
            ambiguous: std::collections::BTreeSet::new(),
        })),
        minimize_ownership_known: true,
        monitors,
        live_windows,
        at,
    }
}

#[tokio::test]
async fn gnome_chords_opt_in_and_disabled_v1_paths() {
    use std::ffi::OsStr;
    assert!(super::gnome_chords_opt_in(
        TargetProfile::LinuxGnome,
        Some(OsStr::new("1"))
    ));
    for (profile, flag) in [
        (TargetProfile::LinuxGnome, None),
        (TargetProfile::LinuxGnome, Some("0")),
        (TargetProfile::LinuxGnome, Some("true")),
        (TargetProfile::LinuxX11, Some("1")),
        (TargetProfile::LinuxKde, Some("1")),
        (TargetProfile::MacOs, Some("1")),
    ] {
        assert!(!super::gnome_chords_opt_in(profile, flag.map(OsStr::new)));
    }

    // Disabled GNOME v1: no dispatch storage, no GNOME clock origin, exact v1 schema.
    let (v1_owner, v1_cfg, v1_backend, v1_coord) = linux_fixture(
        TargetProfile::LinuxGnome,
        GNOME_CHORD_BINDINGS,
        Arc::new(FaultWalWriter::new()),
    );
    assert!(v1_owner.store.dispatches.is_empty());
    assert_eq!(v1_owner.store.dispatches.capacity(), 0);
    let origin = Instant::now();
    let v1_handle = DaemonHandle::spawn_with_clock_origin_and_options(
        v1_cfg,
        v1_backend,
        v1_coord,
        SubscriberHub::new(),
        origin,
        true,
    );
    assert!(v1_owner.store.wayland_origin.get().is_none());
    assert!(v1_owner.store.x11_origin.get().is_none());
    v1_handle.stop_actor_without_restore().await;
    let v1 = v1_owner.snapshot(true);
    assert_eq!(v1["version"], 1);
    assert!(v1.get("dispatches").is_none());
    assert!(v1.get("hellos").is_none());
    assert!(v1.get("cancellations").is_none());
    assert!(v1.get("unexpected_packets").is_none());
    assert!(v1.get("invalid").is_none());
    assert!(v1["capacities"].get("dispatches").is_none());
    assert!(v1["overflow"].get("dispatches").is_none());

    // Enabled GNOME v2: preallocated slots, GNOME clock origin set, mandatory empty dispatches.
    let (v2_owner, v2_cfg, _, v2_hooked, v2_coord) =
        gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert_eq!(v2_owner.store.dispatches.len(), DISPATCHES);
    let v2_handle = DaemonHandle::spawn_with_clock_origin_and_options(
        v2_cfg,
        v2_hooked,
        v2_coord,
        SubscriberHub::new(),
        origin,
        true,
    );
    assert_eq!(v2_owner.store.wayland_origin.get().copied(), Some(origin));
    assert!(v2_owner.store.x11_origin.get().is_none());
    v2_handle.stop_actor_without_restore().await;
    let v2 = v2_owner.snapshot(true);
    assert_eq!(v2["version"], 2);
    assert_eq!(v2["capacities"]["dispatches"], DISPATCHES);
    assert_eq!(v2["overflow"]["dispatches"], 0);
    assert_eq!(v2["hellos"], 0);
    assert_eq!(v2["cancellations"], 0);
    assert_eq!(v2["unexpected_packets"], 0);
    assert_eq!(v2["invalid"], false);
    assert_eq!(v2["dispatches"], serde_json::json!([]));
}

fn assert_dispatch_keys(row: &serde_json::Value) {
    let expected: std::collections::BTreeSet<&str> = [
        "ordinal",
        "plan",
        "seq",
        "epoch",
        "shows",
        "unhides",
        "hides",
        "admit_called",
        "admit_ok",
        "accepted",
        "current",
        "status",
        "return_us",
    ]
    .into_iter()
    .collect();
    let keys: std::collections::BTreeSet<&str> = row
        .as_object()
        .unwrap_or_else(|| panic!("dispatch obj"))
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, expected);
}

fn assert_happy_v2_export(
    data: &serde_json::Value,
    hide_ingress: u64,
    show_ingress: u64,
    hide_id: (u64, u64),
    show_id: (u64, u64),
) {
    assert_eq!(data["version"], 2);
    assert_eq!(data["backend"], "gnome");
    assert_eq!(data["hellos"], 1);
    assert_eq!(data["cancellations"], 0);
    assert_eq!(data["unexpected_packets"], 0);
    assert_eq!(data["invalid"], false);
    assert_eq!(data["capacities"]["dispatches"], DISPATCHES);
    assert_eq!(data["overflow"]["dispatches"], 0);
    assert!(data["transactions"][0].get("ingress_us").is_none());
    assert_eq!(data["transactions"][3]["ingress_us"], hide_ingress);
    assert_eq!(data["transactions"][4]["ingress_us"], show_ingress);
    for attempt in data["attempts"]
        .as_array()
        .unwrap_or_else(|| panic!("attempts"))
    {
        assert!(attempt.get("show_us").is_none() && attempt.get("hide_us").is_none());
        assert!(attempt.get("invalid").is_none());
    }
    let dispatches = data["dispatches"]
        .as_array()
        .unwrap_or_else(|| panic!("dispatches"));
    assert_eq!(dispatches.len(), 2);
    for row in dispatches {
        assert_dispatch_keys(row);
        assert_eq!(row["epoch"], 1);
        assert_eq!(row["admit_called"], true);
        assert_eq!(row["admit_ok"], true);
        assert_eq!(row["accepted"], true);
        assert_eq!(row["current"], true);
        assert_eq!(row["status"], "ok");
    }
    let (d_hide, d_show) = (&dispatches[0], &dispatches[1]);
    assert_eq!(d_hide["ordinal"], 4);
    assert_eq!(d_hide["plan"], hide_id.0);
    assert_eq!(d_hide["seq"], hide_id.1);
    assert_eq!(
        (&d_hide["shows"], &d_hide["unhides"], &d_hide["hides"]),
        (
            &serde_json::json!(0),
            &serde_json::json!(0),
            &serde_json::json!(1)
        )
    );
    assert_eq!(d_show["ordinal"], 5);
    assert_eq!(d_show["plan"], show_id.0);
    assert_eq!(d_show["seq"], show_id.1);
    assert_eq!(
        (&d_show["shows"], &d_show["unhides"], &d_show["hides"]),
        (
            &serde_json::json!(1),
            &serde_json::json!(1),
            &serde_json::json!(0)
        )
    );
    let hide_us = d_hide["return_us"]
        .as_u64()
        .unwrap_or_else(|| panic!("hide return_us"));
    let show_us = d_show["return_us"]
        .as_u64()
        .unwrap_or_else(|| panic!("show return_us"));
    assert!(hide_us >= 1_000_000 && hide_us >= hide_ingress);
    assert!(show_us >= hide_us && show_us >= show_ingress);
}

#[tokio::test]
async fn gnome_chords_v2_happy_path_exact_fields_and_both_directions() {
    let (owner, cfg, _, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    let origin = Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(|| panic!("test origin"));
    assert!(owner.store.wayland_origin.set(origin).is_ok());
    let preallocated = [
        Arc::as_ptr(&owner.store.dispatches[0]),
        Arc::as_ptr(&owner.store.dispatches[1]),
    ];
    let clock = SimClock::new(0);
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );

    brain.submit_ipc_request(1, request("1"), false, clock.advance_ms(1));
    brain.drain_all(clock.now());
    assert!(brain.take_pending_async_plans().is_empty());
    brain.push_platform_event(gnome_hello(
        1,
        monitors,
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.drain_all(clock.now());
    for packet in brain.take_pending_async_plans() {
        assert!(packet.loaded_dispatch.is_none());
        assert_eq!(coord.clone().execute_packet_async(packet).await, []);
    }
    for (req_id, target) in [(2, "2"), (3, "1")] {
        brain.submit_ipc_request(req_id, request(target), false, clock.advance_ms(1));
        brain.drain_all(clock.now());
        for packet in brain.take_pending_async_plans() {
            assert!(packet.loaded_dispatch.is_none());
            assert_eq!(coord.clone().execute_packet_async(packet).await, []);
        }
    }

    let hide_ingress = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_2,
        at: hide_ingress,
    });
    brain.drain_all(clock.now());
    let hide_packet = brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("hide packet"));
    assert_eq!(
        hide_packet.loaded_dispatch.as_ref().map(Arc::as_ptr),
        Some(preallocated[0])
    );
    let hide_id = (hide_packet.plan.plan_id, hide_packet.plan.wal_seq);
    assert_eq!(coord.clone().execute_packet_async(hide_packet).await, []);

    let show_ingress = clock.advance_ms(1);
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_1,
        at: show_ingress,
    });
    brain.drain_all(clock.now());
    let show_packet = brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("show packet"));
    assert_eq!(
        show_packet.loaded_dispatch.as_ref().map(Arc::as_ptr),
        Some(preallocated[1])
    );
    let show_id = (show_packet.plan.plan_id, show_packet.plan.wal_seq);
    assert_eq!(show_id.1, hide_id.1);
    assert_eq!(coord.clone().execute_packet_async(show_packet).await, []);

    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_happy_v2_export(&data, hide_ingress.0, show_ingress.0, hide_id, show_id);
}

#[tokio::test]
async fn gnome_chords_continuity_batched_hello_and_hotkey_ordering() {
    // Batched [Hello(1), Hotkey(alt-2)] before drain_all: preserves ordering, flags invalid.
    let (owner, cfg, _, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
    let clock = SimClock::new(0);
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    brain.push_platform_event(gnome_hello(
        1,
        monitors,
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_2,
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    let packets = brain.take_pending_async_plans();
    assert_eq!(packets.len(), 2);
    for packet in packets {
        let _ = coord.clone().execute_packet_async(packet).await;
    }
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["hellos"], 1);
    assert_eq!(data["cancellations"], 0);
    assert_eq!(data["invalid"], true);
    assert_eq!(data["dispatches"][0]["epoch"], 1);

    // Batched [Hotkey(alt-2), Hello(2)] after reduced Hello(1): detects enqueue/packet mismatch.
    let (owner, cfg, inner, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
    let clock = SimClock::new(0);
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    brain.push_platform_event(gnome_hello(
        1,
        monitors.clone(),
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.drain_all(clock.now());
    let _ = brain.take_pending_async_plans();
    inner.set_gnome_epoch(2);
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_2,
        at: clock.advance_ms(1),
    });
    brain.push_platform_event(gnome_hello(
        2,
        monitors,
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.drain_all(clock.now());
    for packet in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(packet).await;
    }
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["hellos"], 2);
    assert_eq!(data["invalid"], true);
    assert_eq!(data["dispatches"][0]["epoch"], 2);
}

#[tokio::test]
async fn gnome_chords_continuity_same_epoch_refresh_and_between_chord_replacement() {
    // Same-epoch second Hello invalidates via hellos == 2.
    let (owner, cfg, _, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
    let clock = SimClock::new(0);
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    for _ in 0..2 {
        brain.push_platform_event(gnome_hello(
            1,
            monitors.clone(),
            vec![window(10)],
            clock.advance_ms(1),
        ));
        brain.drain_all(clock.now());
        let _ = brain.take_pending_async_plans();
    }
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["hellos"], 2);
    assert_eq!(data["cancellations"], 0);

    // Between-chord BridgeDragCancelled + Hello(2) replacement.
    let (owner, cfg, inner, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
    let clock = SimClock::new(0);
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    brain.push_platform_event(gnome_hello(
        1,
        monitors.clone(),
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.drain_all(clock.now());
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_2,
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }
    brain.push_platform_event(PlatformEvent::BridgeDragCancelled {
        at: clock.advance_ms(1),
    });
    inner.set_gnome_epoch(2);
    brain.push_platform_event(gnome_hello(
        2,
        monitors,
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.drain_all(clock.now());
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_1,
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["hellos"], 2);
    assert_eq!(data["cancellations"], 1);
    assert_eq!(data["invalid"], true);
    assert_eq!(data["dispatches"][0]["epoch"], 1);
    assert_eq!(data["dispatches"][1]["epoch"], 2);
}

#[tokio::test]
async fn gnome_chords_counts_unexpected_packets_from_ordinal_2_including_show_only() {
    let (owner, cfg, _, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
    let clock = SimClock::new(0);
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );

    // Ordinal 1 setup IPC 1, then adoption packet before ordinal 2: not unexpected.
    brain.submit_ipc_request(1, request("1"), false, clock.advance_ms(1));
    brain.drain_all(clock.now());
    brain.push_platform_event(gnome_hello(
        1,
        monitors,
        vec![window(10)],
        clock.advance_ms(1),
    ));
    brain.drain_all(clock.now());
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }

    // Ordinal 2 first IPC switch (hide window 10).
    brain.submit_ipc_request(2, request("2"), false, clock.advance_ms(1));
    brain.drain_all(clock.now());
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }

    // Return before changing the tile set: while on 2, an unconfirmed hide
    // of window 10 could be retried as part of the next layout.
    brain.submit_ipc_request(3, request("1"), false, clock.advance_ms(1));
    brain.drain_all(clock.now());
    let mut back = brain.take_pending_async_plans();
    assert_eq!(back.len(), 1);
    assert_eq!(coord.clone().execute_packet_async(back.remove(0)).await, []);

    // Stray show-only packet outside a scheduled workspace transaction (no WAL attempt).
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: window(20),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    let stray = brain.take_pending_async_plans();
    assert_eq!(stray.len(), 1);
    assert_eq!(stray[0].plan.hides.len(), 0);
    assert_eq!(stray[0].plan.show_and_move.len(), 2);
    assert!(stray[0].loaded_dispatch.is_none());
    let _ = coord.clone().execute_packet_async(stray[0].clone()).await;

    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["unexpected_packets"], 1);
    assert_eq!(data["dispatches"], serde_json::json!([]));
    assert_eq!(data["attempts"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn gnome_chords_refusal_admit_failure_and_return_supersession() {
    for (scenario, expected_status, want_called, want_ok, want_accepted, want_current) in [
        ("reject_hide", "rejected", false, false, false, true),
        ("admit_fail_hide", "admit_failed", true, false, false, false),
        ("lose_auth_hide", "superseded", true, true, true, false),
        ("reject_show", "rejected", false, false, false, true),
        ("admit_fail_show", "admit_failed", true, false, false, false),
        ("lose_auth_show", "superseded", true, true, true, false),
    ] {
        let (owner, cfg, inner, hooked, coord) =
            gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
        assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(
            cfg,
            hooked.clone(),
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        brain.push_platform_event(gnome_hello(
            1,
            monitors,
            vec![window(10)],
            clock.advance_ms(1),
        ));
        brain.drain_all(clock.now());
        for p in brain.take_pending_async_plans() {
            let _ = coord.clone().execute_packet_async(p).await;
        }
        let is_show = scenario.ends_with("_show");
        if is_show {
            brain.submit_ipc_request(1, request("2"), false, clock.advance_ms(1));
            brain.drain_all(clock.now());
            for p in brain.take_pending_async_plans() {
                let _ = coord.clone().execute_packet_async(p).await;
            }
        }
        brain.push_platform_event(PlatformEvent::HotkeyTriggered {
            binding_id: if is_show {
                BINDING_ALT_1
            } else {
                BINDING_ALT_2
            },
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        let packet = brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("packet for {scenario}"));
        let plan_id = packet.plan.plan_id;
        let newer = coord.clone();
        match scenario {
            "reject_hide" | "reject_show" => inner.set_gnome_queue_full(true),
            "admit_fail_hide" => {
                hooked.before_next_hide(move || newer.mark_latest_plan_id(plan_id + 1));
            }
            "lose_auth_hide" => {
                hooked.after_next_hide_admit(move || newer.mark_latest_plan_id(plan_id + 1));
            }
            "admit_fail_show" => {
                inner.before_next_gnome_show(move || newer.mark_latest_plan_id(plan_id + 1));
            }
            "lose_auth_show" => {
                hooked.after_next_show_admit(move || newer.mark_latest_plan_id(plan_id + 1));
            }
            _ => unreachable!(),
        }
        let _ = coord.clone().execute_packet_async(packet).await;
        brain.handoff_loaded();
        let data = owner.snapshot(true);
        let row = &data["dispatches"][0];
        assert_eq!(row["status"], expected_status, "scenario {scenario}");
        assert_eq!(row["admit_called"], want_called, "scenario {scenario}");
        assert_eq!(row["admit_ok"], want_ok, "scenario {scenario}");
        assert_eq!(row["accepted"], want_accepted, "scenario {scenario}");
        assert_eq!(row["current"], want_current, "scenario {scenario}");
        assert!(row["return_us"].is_null(), "scenario {scenario}");
    }
}

#[tokio::test]
async fn gnome_chords_no_hello_early_exit() {
    let (owner, cfg, _, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
    assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
    let clock = SimClock::new(0);
    let mut brain = DaemonBrain::new(
        cfg,
        hooked,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    brain.push_platform_event(PlatformEvent::WindowCreated {
        info: window(10),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    let _ = brain.take_pending_async_plans();
    brain.push_platform_event(PlatformEvent::HotkeyTriggered {
        binding_id: BINDING_ALT_2,
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    let packet = brain
        .take_pending_async_plans()
        .pop()
        .unwrap_or_else(|| panic!("no-hello packet"));
    assert_eq!(coord.clone().execute_packet_async(packet).await, []);
    brain.handoff_loaded();
    let data = owner.snapshot(true);
    assert_eq!(data["invalid"], true);
    assert_eq!(data["dispatches"][0]["epoch"], 0);
    assert_eq!(data["dispatches"][0]["status"], "no_hello");
    assert!(data["dispatches"][0]["return_us"].is_null());
}

async fn drain_plans(brain: &mut DaemonBrain, coord: &Arc<PlanCoordinator>) {
    for p in brain.take_pending_async_plans() {
        let _ = coord.clone().execute_packet_async(p).await;
    }
}

#[tokio::test]
async fn gnome_chords_restore_only_filtered_partial_and_mixed_exits() {
    for (mode, want_counts) in [
        ("restore_only", (1, 1, 0)),
        ("filtered", (0, 0, 0)),
        ("partial", (2, 1, 0)),
        ("mixed", (1, 1, 1)),
    ] {
        let (owner, cfg, _, hooked, coord) = gnome_chord_fixture(Arc::new(FaultWalWriter::new()));
        assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(
            cfg,
            hooked,
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        let initial = if mode == "partial" {
            vec![window(10), window(20)]
        } else {
            vec![window(10)]
        };
        brain.push_platform_event(gnome_hello(1, monitors, initial, clock.advance_ms(1)));
        brain.drain_all(clock.now());
        drain_plans(&mut brain, &coord).await;
        brain.submit_ipc_request(1, request("2"), false, clock.advance_ms(1));
        brain.drain_all(clock.now());
        drain_plans(&mut brain, &coord).await;
        if mode == "mixed" {
            brain.push_platform_event(PlatformEvent::WindowCreated {
                info: window(30),
                at: clock.advance_ms(1),
            });
            brain.drain_all(clock.now());
            drain_plans(&mut brain, &coord).await;
        }
        brain.push_platform_event(PlatformEvent::HotkeyTriggered {
            binding_id: BINDING_ALT_1,
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        let mut packet = brain
            .take_pending_async_plans()
            .pop()
            .unwrap_or_else(|| panic!("packet for {mode}"));
        match mode {
            "restore_only" => packet.restore_only = true,
            "filtered" => {
                coord.forget_handle(PlatformWindowHandle(10));
                packet.gnome_shows.insert(
                    PlatformWindowHandle(10),
                    crate::brain::GnomeShowGuard {
                        pid: 10,
                        start: 1010,
                        move_required: false,
                    },
                );
            }
            "partial" => {
                coord.forget_handle(PlatformWindowHandle(20));
                packet.gnome_shows.insert(
                    PlatformWindowHandle(20),
                    crate::brain::GnomeShowGuard {
                        pid: 20,
                        start: 1020,
                        move_required: true,
                    },
                );
            }
            _ => {}
        }
        let _ = coord.clone().execute_packet_async(packet).await;
        brain.handoff_loaded();
        let data = owner.snapshot(true);
        let row = &data["dispatches"][0];
        assert_eq!(row["status"], mode, "mode {mode}");
        assert!(row["return_us"].is_null(), "mode {mode}");
        assert_eq!(row["shows"], want_counts.0, "mode {mode}");
        assert_eq!(row["unhides"], want_counts.1, "mode {mode}");
        assert_eq!(row["hides"], want_counts.2, "mode {mode}");
    }
}

#[test]
fn gnome_chords_wal_deadline_with_focus_fallback_blocks_hide_dispatch()
-> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let dir = tempfile::tempdir()?;
        let (release, rx) = std::sync::mpsc::sync_channel(1);
        let gate = Arc::new(GatedWriter {
            disk: crate::DiskWalWriter::new(dir.path().join("state/recovery.json")),
            entered: tokio::sync::Notify::new(),
            release: std::sync::Mutex::new(rx),
        });
        let (owner, cfg, inner, hooked, coord) = gnome_chord_fixture(gate.clone());
        assert!(owner.store.wayland_origin.set(Instant::now()).is_ok());
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(
            cfg,
            hooked,
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        brain.push_platform_event(gnome_hello(
            1,
            monitors,
            vec![window(10)],
            clock.advance_ms(1),
        ));
        brain.drain_all(clock.now());
        for p in brain.take_pending_async_plans() {
            let _ = coord.clone().execute_packet_async(p).await;
        }
        brain.push_platform_event(PlatformEvent::HotkeyTriggered {
            binding_id: BINDING_ALT_2,
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        let mut packet = brain
            .take_pending_async_plans()
            .pop()
            .ok_or("missing hide packet")?;
        packet.plan.focus = Some(aero_platform::FocusOp {
            target: Some(PlatformWindowHandle(99)),
            focus_gen: 7,
            raise: true,
        });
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
        // Focus-only Stage B ran, hides were aborted, and the hide dispatch slot was blocked_wal.
        assert!(matches!(
            inner.dispatches().last(),
            Some(aero_platform::mock::MockDispatch::HideAndFocus { hides, focus: Some(_), .. })
                if hides.is_empty()
        ));
        brain.handoff_loaded();
        coord.wait_in_flight_idle().await;
        release.send(())?;
        tokio::task::spawn_blocking(|| ()).await?;
        let data = owner.snapshot(true);
        assert_eq!(data["invalid"], false);
        assert_eq!(data["attempts"][0]["verdict"], "deadline");
        assert_eq!(data["attempts"][0]["admission"], "blocked");
        let row = &data["dispatches"][0];
        assert_eq!(row["status"], "blocked_wal");
        assert_eq!(row["hides"], 1);
        assert_eq!(row["admit_called"], false);
        assert_eq!(row["accepted"], false);
        assert!(row["return_us"].is_null());
        Ok(())
    })
}

#[test]
fn gnome_chords_overflow_and_unfinished_snapshot_invalidate_v2() {
    let (store, receiver) = Store::with_gnome_chords(true);
    let origin = Instant::now();
    assert!(store.wayland_origin.set(origin).is_ok());
    let owner = Owner {
        store: Arc::clone(&store),
        receiver,
        backend: "gnome",
    };
    for idx in 0..=DISPATCHES {
        let ordinal = 206 + idx;
        let slot = store.reserve_dispatch(ordinal, idx as u64 + 1, 1, 1);
        match (idx + 1).cmp(&DISPATCHES) {
            std::cmp::Ordering::Less => {
                let d = slot.unwrap_or_else(|| panic!("slot {idx}"));
                d.finish_return(
                    crate::loaded::DispatchCounts {
                        shows: 0,
                        unhides: 0,
                        hides: 50,
                    },
                    crate::loaded::AdmitState {
                        called: true,
                        ok: true,
                    },
                    true,
                    true,
                    origin + std::time::Duration::from_micros(idx as u64 + 1),
                );
            }
            std::cmp::Ordering::Equal => {
                // Leave the final reserved slot unfinished before snapshot.
                assert!(slot.is_some());
            }
            std::cmp::Ordering::Greater => assert!(slot.is_none()),
        }
    }
    let data = owner.snapshot(true);
    assert_eq!(data["version"], 2);
    assert_eq!(data["capacities"]["dispatches"], DISPATCHES);
    assert_eq!(data["overflow"]["dispatches"], 1);
    assert_eq!(data["invalid"], true);
    let dispatches = data["dispatches"]
        .as_array()
        .unwrap_or_else(|| panic!("dispatches"));
    assert_eq!(dispatches.len(), DISPATCHES);
    assert_eq!(dispatches[0]["status"], "ok");
    assert_eq!(dispatches[DISPATCHES - 1]["status"], "unfinished");
    assert!(dispatches[DISPATCHES - 1]["return_us"].is_null());
}
