#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Private `KWin` transport -> asynchronous Brain -> coordinator -> `PollCommands` (#124).

use std::sync::Arc;
use std::time::{Duration, Instant};

use aero_backend_linux_wayland::detect::KDE_KWIN_BUS_NAME;
use aero_backend_linux_wayland::kde::{
    KWIN_BRIDGE_BUS_NAME, KWIN_BRIDGE_OBJECT_PATH, KdeBackend, KdeBackendConfig,
};
use aero_backend_linux_wayland::protocol::{
    KWinCommand, KWinPollResponse, KWinShowMoveWire, WaylandMonitorWire,
};
use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_core::Manageability;
use aero_daemon::{
    BrainConfig, DaemonBrain, DiskWalWriter, FaultWalWriter, GeometryState, PendingCoordinatorOp,
    PlanCoordinator, PlanCoordinatorConfig, WalWriter, read_and_verify_wal,
};
use aero_ipc::subscribe::SubscriberHub;
use aero_platform::{
    ApplyOutcome, Clock, CompiledKeymap, PlatformBackend, PlatformEvent, PlatformWindowHandle,
    Rect, SimClock, WindowShowMoveOp,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zbus::Proxy;

#[path = "../../aero-backend-linux-wayland/tests/support/mod.rs"]
mod support;
use support::PrivateDbus;

const LIMIT: Duration = Duration::from_secs(8);

struct Session<W = FaultWalWriter> {
    wal: Arc<W>,
    backend: Arc<KdeBackend>,
    brain: Box<DaemonBrain>,
    clock: SimClock,
    coordinator: Arc<PlanCoordinator>,
    proxy: Proxy<'static>,
    events: mpsc::Receiver<PlatformEvent>,
    last: KWinPollResponse,
    handles: Vec<PlatformWindowHandle>,
}

async fn poll(proxy: &Proxy<'_>, request: Value) -> KWinPollResponse {
    let response: String = proxy
        .call("PollCommands", &(request.to_string(),))
        .await
        .unwrap();
    serde_json::from_str(&response).unwrap()
}

fn window(id: &str, pid: u32) -> Value {
    json!({
        "internal_id":id, "pid":pid, "resource_class":"konsole", "normal_window":true,
        "frame":Rect::new(0,0,800,600)
    })
}

impl Session {
    async fn new(bus: &PrivateDbus, witness: bool) -> Self {
        Self::with_wal(bus, witness, FaultWalWriter::new()).await
    }
}

impl<W: WalWriter + 'static> Session<W> {
    async fn with_wal(bus: &PrivateDbus, witness: bool, wal: W) -> Self {
        let client = bus.connect().await;
        client.request_name(KDE_KWIN_BUS_NAME).await.unwrap();
        let (tx, mut events) = mpsc::channel(64);
        let mut cfg = KdeBackendConfig::new(CompiledKeymap::default());
        cfg.include_system_lock_bus = false;
        if !witness {
            // Test Brain's deadlines independently of the real 250 ms reaper.
            cfg.clock_origin = Some(Instant::now() + LIMIT);
        }
        let backend = KdeBackend::start(
            cfg,
            bus.connect().await,
            Arc::new(move |ev| tx.try_send(ev).unwrap()),
        )
        .await
        .unwrap();
        let proxy = Proxy::new_owned(
            client,
            KWIN_BRIDGE_BUS_NAME,
            KWIN_BRIDGE_OBJECT_PATH,
            KWIN_BRIDGE_BUS_NAME,
        )
        .await
        .unwrap();
        let wal = Arc::new(wal);
        let coordinator = Arc::new(PlanCoordinator::new(
            backend.clone(),
            wal.clone(),
            PlanCoordinatorConfig::default(),
        ));
        let clock = SimClock::new(10_000_000);
        let screen = Rect::new(0, 0, 1920, 1080);
        let monitor = WaylandMonitorWire {
            id: "virtual".into(),
            name: "virtual".into(),
            is_primary: true,
            rect: screen,
            work_area: screen,
            scale_factor: 1.0,
        };
        let profile = TargetProfile::LinuxKde;
        let config = parse_config_str(
            "config-version = 2\ndefault-root-container-orientation = 'horizontal'\n",
            &ParseOptions {
                active_profile: profile,
                ..ParseOptions::default()
            },
        );
        assert_eq!(config.errors, []);
        let mut brain = Box::new(DaemonBrain::new(
            BrainConfig {
                profile,
                config: config.active_config().clone(),
                explicit_config_path: None,
                config_path: None,
                initial_config_hash: None,
                monitors: vec![monitor.to_monitor_info()],
                read_only: false,
                server_version_and_hash: "test".into(),
                sync_plan_execution: false,
            },
            backend.clone(),
            coordinator.clone(),
            SubscriberHub::new(),
            clock.now(),
        ));
        let mut windows = vec![window("silent", 100)];
        if witness {
            windows.push(window("witness", 200));
        }
        let last = poll(
            &proxy,
            json!({"bridge_id":"script","batch_floor":0,
            "monitors":[monitor],"windows":windows}),
        )
        .await;
        let handles = loop {
            let ev = events.recv().await.unwrap();
            if let PlatformEvent::BridgeReconnected { live_windows, .. } = &ev {
                assert_eq!(live_windows.len(), windows.len());
                let handles = live_windows.iter().map(|w| w.handle).collect();
                brain.push_platform_event(ev);
                break handles;
            }
            brain.push_platform_event(ev);
        };
        brain.drain_all(clock.now());
        Self {
            wal,
            backend,
            brain,
            clock,
            coordinator,
            proxy,
            events,
            last,
            handles,
        }
    }

    async fn enqueue(&mut self) {
        for op in self.brain.take_pending_coordinator_ops() {
            match op {
                PendingCoordinatorOp::ConfirmShow(r) => {
                    self.coordinator.clone().confirm_show_async(r).await;
                }
                PendingCoordinatorOp::ConfirmDestroy(r) => {
                    self.coordinator.clone().confirm_destroy_async(r).await;
                }
                PendingCoordinatorOp::PruneAllHidden {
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
                PendingCoordinatorOp::ExecutePlan(packet) => assert_eq!(
                    self.coordinator.clone().execute_packet_async(*packet).await,
                    []
                ),
                _ => panic!("unexpected coordinator operation"),
            }
        }
    }

    async fn push(&self, seq: u64, events: Value) {
        let batch = json!({"bridge_id":"script","daemon_epoch":self.last.daemon_epoch,
            "batch_seq":seq,"events":events});
        assert!(
            self.proxy
                .call::<_, _, bool>("PushEventBatch", &(batch.to_string(),))
                .await
                .unwrap()
        );
    }

    fn command(&mut self, args: &[&str]) {
        let now = self.clock.advance_ms(1);
        let request = aero_ipc::ClientRequest::new(
            args.iter().map(|s| (*s).to_owned()).collect(),
            String::new(),
            None,
            None,
        );
        self.brain.submit_ipc_request(1, request, false, now);
        self.brain.drain_all(now);
        let reply = self.brain.take_completed_ipc().pop().unwrap();
        assert_eq!(reply.answer.exit_code, 0, "{args:?}");
    }

    async fn feedback(&mut self, seq: u64, events: Value) {
        self.push(seq, events).await;
        while let Ok(ev) = self.events.try_recv() {
            self.brain.push_platform_event(ev);
        }
        self.brain.drain_all(self.clock.advance_ms(1));
        self.enqueue().await;
    }
}

impl Session {
    async fn fail_hide(&mut self) {
        self.wal.fail_next_writes(1, "storage");
        let PendingCoordinatorOp::ExecutePlan(packet) =
            self.brain.take_pending_coordinator_ops().pop().unwrap()
        else {
            panic!("missing hide");
        };
        let outcomes = self
            .coordinator
            .clone()
            .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
            .await;
        assert!(matches!(
            outcomes.as_slice(),
            [ApplyOutcome::WalFailed { .. }]
        ));
        for outcome in outcomes {
            self.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                outcome,
                at: self.clock.now(),
            });
        }
        self.brain.drain_all(self.clock.now());
    }

    fn check_hidden(&self, hidden: bool) {
        let entries = self.wal.latest().unwrap().payload.entries;
        assert_eq!(entries, self.coordinator.current_recovery_entries());
        assert_eq!(entries.len(), usize::from(hidden));
        if hidden {
            assert_eq!(entries[0].handle, self.handles[0]);
        }
    }
}

impl<W: WalWriter + 'static> Session<W> {
    fn hide_generation(&self) -> u64 {
        self.last
            .commands
            .iter()
            .find_map(|cmd| match cmd {
                KWinCommand::HideAndFocus { hides, .. } => hides.first().map(|h| h.tx_gen),
                _ => None,
            })
            .unwrap()
    }

    async fn next_poll(&mut self) {
        self.last = poll(
            &self.proxy,
            json!({"bridge_id":"script",
            "daemon_epoch":self.last.daemon_epoch,"last_ack_seq":self.last.seq}),
        )
        .await;
        assert!(!self.last.superseded);
    }

    fn outcomes(&mut self) -> Vec<ApplyOutcome> {
        let mut outcomes = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            if let PlatformEvent::ApplyOutcome { outcome, .. } = ev {
                outcomes.push(outcome);
            }
        }
        outcomes
    }

    async fn dispatch(&mut self) -> Vec<KWinShowMoveWire> {
        self.enqueue().await;
        let request = json!({"bridge_id":"script","daemon_epoch":self.last.daemon_epoch,
            "last_ack_seq":self.last.seq});
        let reply = poll(&self.proxy, request.clone()).await;
        assert!(!reply.superseded && !reply.resync_required && reply.seq > self.last.seq);
        assert_eq!(
            poll(&self.proxy, request).await,
            reply,
            "unacked replay changed"
        );
        self.last = reply;
        self.last
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                KWinCommand::ShowAndMove { ops } => Some(ops.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }
}

#[derive(Debug, PartialEq)]
enum Receipt {
    Exact,
    WrongGeneration,
    Partial,
    MissingAfterReplacement,
    EmptyReplacement,
    UnfencedReplacement,
}

impl Session<DiskWalWriter> {
    async fn restore_peer(&mut self, receipt: &Receipt) -> &'static str {
        let windows = match receipt {
            Receipt::EmptyReplacement => vec![],
            Receipt::MissingAfterReplacement | Receipt::UnfencedReplacement => {
                vec![window("silent", 100)]
            }
            _ => return "script",
        };
        let mut request = json!({"bridge_id":"replacement","monitors":[],"windows":windows});
        if *receipt != Receipt::UnfencedReplacement {
            request["batch_floor"] = json!(0);
        }
        self.last = poll(&self.proxy, request).await;
        "replacement"
    }
}

#[tokio::test]
async fn kwin_shutdown_rejects_empty_or_mismatched_release_evidence() {
    for receipt in [
        Receipt::Exact,
        Receipt::WrongGeneration,
        Receipt::Partial,
        Receipt::MissingAfterReplacement,
        Receipt::EmptyReplacement,
        Receipt::UnfencedReplacement,
    ] {
        tokio::time::timeout(LIMIT, async {
            let bus = PrivateDbus::start().await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state/recovery.json");
            let partial = receipt == Receipt::Partial;
            let mut s = Session::with_wal(&bus, partial, DiskWalWriter::new(path.clone())).await;
            s.dispatch().await;
            s.command(&["workspace", "2"]);
            s.dispatch().await;
            let hide = s
                .last
                .commands
                .iter()
                .find_map(|cmd| match cmd {
                    KWinCommand::HideAndFocus { hides, .. } => {
                        hides.iter().find(|h| h.internal_id == "silent")
                    }
                    _ => None,
                })
                .unwrap()
                .tx_gen;
            let releases = match receipt {
                Receipt::WrongGeneration => json!({"silent":hide+1}),
                Receipt::MissingAfterReplacement | Receipt::EmptyReplacement => json!({}),
                _ => json!({"silent":hide}),
            };
            let id = s.restore_peer(&receipt).await;

            // #183: finalize the same writer that authorized the hide.
            s.wal.begin_close();
            s.coordinator.wait_in_flight_idle().await;
            let snapshot = s.coordinator.current_recovery_entries();
            let before = std::fs::read(&path).unwrap();
            let doc = read_and_verify_wal(&path).unwrap().unwrap();
            assert_eq!(snapshot.len(), if partial { 2 } else { 1 });
            for handle in &s.handles {
                assert!(snapshot.iter().any(|entry| entry.handle == *handle));
            }
            assert_eq!(doc.payload.entries, snapshot);
            assert_eq!(doc.payload.daemon_pid, std::process::id());
            assert_ne!(doc.payload.wal_seq, 0);

            let backend = s.backend.clone();
            let wal = s.wal.clone();
            let pending = tokio::task::spawn_blocking(move || {
                let summary = backend.restore_all_windows_blocking(&snapshot, LIMIT);
                let clean = wal.finish_wayland(Some(summary), Some(&snapshot)).unwrap();
                (summary, clean)
            });
            s.last = poll(
                &s.proxy,
                json!({"bridge_id":id,"daemon_epoch":s.last.daemon_epoch,
                "last_ack_seq":s.last.seq}),
            )
            .await;
            let [KWinCommand::RestoreAll { token }] = s.last.commands.as_slice() else {
                panic!("missing restore: {:?}", s.last);
            };
            // A lost reply would report zero restored, even with one failure.
            let mut batch = json!({"bridge_id":id,"daemon_epoch":s.last.daemon_epoch,
                "events":[{"type":"RestoreSummary","token":token,"restored":1,
                    "failed":0,"releases":releases}]});
            if receipt != Receipt::UnfencedReplacement {
                batch["batch_seq"] = json!(1);
            }
            assert!(
                s.proxy
                    .call::<_, _, bool>("PushEventBatch", &(batch.to_string(),))
                    .await
                    .unwrap()
            );
            let (summary, clean) = pending.await.unwrap();
            let exact = receipt == Receipt::Exact;
            assert_eq!(summary.restored, 1, "{receipt:?}");
            assert_eq!(summary.failed, usize::from(!exact), "{receipt:?}");
            assert_eq!(clean, exact, "{receipt:?}");
            if exact {
                assert!(!path.try_exists().unwrap());
            } else {
                assert_eq!(std::fs::read(&path).unwrap(), before, "{receipt:?}");
            }
            s.backend.shutdown();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn kwin_failed_rehide_retries_even_with_a_prior_wal_entry() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.dispatch().await;
        let first = s.hide_generation();
        s.command(&["workspace", "1"]);
        let show = s.dispatch().await.remove(0);
        s.command(&["workspace", "2"]);
        s.fail_hide().await;
        s.feedback(
            1,
            json!([{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":show.tx_gen,"observed_rect":show.target_rect,"restored_hide":first}]),
        )
        .await;
        s.check_hidden(true);
        // A second hidden workspace refresh must not consume the timer.
        s.command(&["workspace", "3"]);
        s.enqueue().await;
        assert_eq!(s.wal.recorded_writes().len(), 1);
        s.brain.expire_deadlines(s.clock.advance_ms(101));
        s.dispatch().await;
        assert!(s.hide_generation() > show.tx_gen);
        s.check_hidden(true);
    })
    .await
    .unwrap();
}

// Reproduce #290's controlled fault: both journal renames succeed before
// their coordinator deadlines, but neither acknowledgement arrives in time.
struct LateAck {
    disk: DiskWalWriter,
    published: mpsc::Sender<std::sync::mpsc::SyncSender<()>>,
    delay_through: u64,
}

impl WalWriter for LateAck {
    fn write_wal(&self, doc: &aero_daemon::WalDocument) -> std::io::Result<()> {
        self.disk.write_wal(doc)?;
        if doc.payload.wal_seq <= self.delay_through {
            let (release, resume) = std::sync::mpsc::sync_channel(0);
            self.published
                .try_send(release)
                .map_err(std::io::Error::other)?;
            resume.recv_timeout(LIMIT).map_err(std::io::Error::other)?;
        }
        Ok(())
    }
    fn prune_wal(&self, doc: &aero_daemon::WalDocument) -> std::io::Result<()> {
        self.disk.prune_wal(doc)
    }
}

#[tokio::test]
async fn kwin_late_acks_need_one_final_fresh_authorization() {
    for (delay_through, refresh) in [(3, false), (4, false), (3, true)] {
        tokio::time::timeout(LIMIT, Box::pin(late_ack_case(delay_through, refresh)))
            .await
            .unwrap();
    }
}

async fn late_ack_case(delay_through: u64, refresh: bool) {
    let bus = PrivateDbus::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state/recovery.json");
    let (published, mut ready) = mpsc::channel(1);
    let writer = LateAck {
        disk: DiskWalWriter::new(path.clone()),
        published,
        delay_through,
    };
    let mut s = Session::with_wal(&bus, true, writer).await;
    s.dispatch().await;
    s.command(&["workspace", "2"]);
    for seq in 2..=delay_through {
        let mut plans = s.brain.take_pending_async_plans();
        assert_eq!(plans.len(), 1, "expected fresh hide {seq}");
        let packet = plans.pop().unwrap();
        assert_eq!(packet.plan.wal_seq, seq);
        assert_eq!(packet.plan.hides.len(), 2);
        tokio::time::pause();
        let task = tokio::spawn(s.coordinator.clone().execute_packet_async(packet));
        let release = ready.recv().await.unwrap();
        let saved = read_and_verify_wal(&path).unwrap().unwrap();
        assert_eq!(saved.payload.wal_seq, seq);
        assert_eq!(saved.payload.entries.len(), 2);
        tokio::time::advance(
            PlanCoordinatorConfig::default().wal_timeout + Duration::from_millis(1),
        )
        .await;
        let failed = task.await.unwrap();
        tokio::time::resume();
        release.send(()).unwrap();
        // A failed attempt may still offer focus, but never a hide.
        s.next_poll().await;
        assert!(matches!(
            s.last.commands.as_slice(),
            [KWinCommand::HideAndFocus { hides, .. }] if hides.is_empty()
        ));
        assert!(matches!(
            failed.as_slice(),
            [ApplyOutcome::WalFailed {
                kind: aero_platform::backend::WalFailure::Deadline,
                ..
            }]
        ));
        for outcome in failed {
            s.brain.push_platform_event(PlatformEvent::ApplyOutcome {
                outcome,
                at: s.clock.now(),
            });
        }
        s.brain.drain_all(s.clock.now());
        let delay = if seq == 2 { 100 } else { 500 };
        s.brain.expire_deadlines(s.clock.advance_ms(delay - 1));
        assert!(s.brain.take_pending_async_plans().is_empty());
        s.brain.expire_deadlines(s.clock.advance_ms(1));
    }
    if refresh {
        check_refreshed_final_retry(&mut s, &path).await;
    } else if delay_through == 4 {
        s.brain.expire_deadlines(s.clock.advance_ms(5000));
        assert!(s.brain.take_pending_async_plans().is_empty());
        assert_eq!(
            read_and_verify_wal(&path).unwrap().unwrap().payload.wal_seq,
            4
        );
    } else {
        let mut plans = s.brain.take_pending_async_plans();
        assert_eq!(plans.len(), 1, "missing final fresh authorization");
        let packet = plans.pop().unwrap();
        assert_eq!(packet.plan.wal_seq, 4);
        let generation = packet.plan.hides[0].tx_gen;
        assert_eq!(s.coordinator.clone().execute_packet_async(packet).await, []);
        s.next_poll().await;
        let [KWinCommand::HideAndFocus { hides, .. }] = s.last.commands.as_slice() else {
            panic!("expected final authorized hides: {:?}", s.last.commands);
        };
        let mut delivered: Vec<_> = hides
            .iter()
            .map(|h| (h.internal_id.as_str(), h.tx_gen))
            .collect();
        delivered.sort_unstable();
        assert_eq!(delivered, [("silent", generation), ("witness", generation)]);
        let doc = read_and_verify_wal(&path).unwrap().unwrap();
        assert_eq!(doc.payload.wal_seq, 4);
        assert_eq!(
            doc.payload.entries,
            s.coordinator.current_recovery_entries()
        );
    }
}

async fn check_refreshed_final_retry(s: &mut Session<LateAck>, path: &std::path::Path) {
    // Hold the final retry packet outside the queue while a
    // same-session refresh fences it. Only its replacement may hide.
    let mut queued = s.brain.take_pending_async_plans();
    assert_eq!(queued.len(), 1);
    let stale = queued.pop().unwrap();
    let prior = stale.plan.hides[0].tx_gen;
    s.feedback(
        1,
        json!([{"type":"FullSnapshot","monitors":[],
            "windows":[window("silent", 100), window("witness", 200)]}]),
    )
    .await;
    assert_eq!(s.coordinator.clone().execute_packet_async(stale).await, []);
    s.next_poll().await;
    let current = s.hide_generation();
    assert!(current > prior);
    let delivered: usize = s
        .last
        .commands
        .iter()
        .map(|cmd| match cmd {
            KWinCommand::HideAndFocus { hides, .. } => {
                assert!(hides.iter().all(|h| h.tx_gen == current));
                hides.len()
            }
            _ => 0,
        })
        .sum();
    assert_eq!(delivered, 2);
    let doc = read_and_verify_wal(path).unwrap().unwrap();
    assert!(doc.payload.wal_seq > 4);
    assert_eq!(doc.payload.entries.len(), 2);
    assert_eq!(
        doc.payload.entries,
        s.coordinator.current_recovery_entries()
    );
}

#[tokio::test]
async fn kwin_exhausted_storage_retry_needs_a_new_hide_intent() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.fail_hide().await;
        s.brain.expire_deadlines(s.clock.advance_ms(100));
        s.fail_hide().await;
        s.brain.expire_deadlines(s.clock.advance_ms(600));
        s.command(&["workspace", "3"]);
        s.enqueue().await;
        assert_eq!(s.wal.recorded_writes().len(), 0);
        s.command(&["workspace", "1"]);
        s.enqueue().await;
        s.command(&["workspace", "2"]);
        s.enqueue().await;
        s.check_hidden(true);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_same_stream_refresh_cannot_replenish_exhausted_retries() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        let refresh =
            json!([{"type":"FullSnapshot","monitors":[],"windows":[window("silent", 100)]}]);
        s.fail_hide().await;
        s.feedback(1, refresh.clone()).await;
        assert!(!s.brain.is_window_hidden(s.handles[0]));
        s.brain.expire_deadlines(s.clock.advance_ms(99));
        s.fail_hide().await;
        s.feedback(2, refresh).await;
        s.brain.expire_deadlines(s.clock.advance_ms(5000));
        s.enqueue().await;
        assert!(!s.brain.is_window_hidden(s.handles[0]));
        assert_eq!(s.coordinator.current_recovery_entries(), []);
        s.last = poll(
            &s.proxy,
            json!({"bridge_id":"replacement","batch_floor":0,
            "monitors":[],"windows":[window("silent", 100)]}),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.advance_ms(1));
        s.enqueue().await;
        s.check_hidden(true);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_successor_carries_a_queued_storage_retry() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.fail_hide().await;
        s.brain.expire_deadlines(s.clock.advance_ms(100));
        s.feedback(1, json!([{"type":"WindowCreated","window":window("peer", 555)}])).await;
        s.check_hidden(true);
        s.next_poll().await;
        assert!(s.last.commands.iter().any(|cmd| matches!(cmd,
            KWinCommand::HideAndFocus { hides, .. } if hides.iter().any(|h| h.internal_id == "silent"))));
        assert_eq!(s.wal.recorded_writes().len(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_cancelled_first_hide_does_not_reposition_visible_client_on_disable() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.command(&["workspace", "1"]);
        let show = s.dispatch().await.remove(0);
        assert_eq!(s.wal.recorded_writes().len(), 0);
        s.feedback(
            1,
            json!([{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":show.tx_gen,"observed_rect":show.target_rect}]),
        )
        .await;
        s.command(&["enable", "off"]);
        assert!(matches!(
            s.brain.take_pending_coordinator_ops().as_slice(),
            [PendingCoordinatorOp::PruneAllHidden { .. }]
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_retirement_queues_behind_first_uncommitted_hide() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        let initial = s.dispatch().await.remove(0);
        s.command(&["workspace", "2"]);
        // Only the old show has been offered; its late WindowGone cannot
        // erase the identity needed to retire the queued hide.
        s.push(
            1,
            json!([{"type":"WindowGone","internal_id":"silent","tx_gen":initial.tx_gen},
                   {"type":"WindowDestroyed","internal_id":"silent"}]),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.advance_ms(1));
        s.enqueue().await;
        assert_eq!(s.wal.recorded_writes().len(), 1);
        s.check_hidden(false);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_disable_requires_offered_native_show_and_successful_prune() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.dispatch().await;
        s.check_hidden(true);
        let hide = s.hide_generation();
        s.command(&["enable", "off"]);
        s.enqueue().await;
        s.check_hidden(true);
        s.next_poll().await;
        let show = s
            .last
            .commands
            .iter()
            .find_map(|c| match c {
                KWinCommand::ShowAndMove { ops } => ops.first(),
                _ => None,
            })
            .unwrap();
        assert!(show.unhide);
        let frame = json!({"type":"FrameApplied","internal_id":"silent",
            "tx_gen":show.tx_gen,"observed_rect":show.target_rect});
        let mut receipt = frame.clone();
        receipt["restored_hide"] = json!(hide);
        let mut stale = receipt.clone();
        stale["tx_gen"] = json!(show.tx_gen - 1);
        s.feedback(1, json!([frame, stale])).await;
        s.check_hidden(true);
        s.wal.fail_next_prunes(1, "disk failure");
        s.feedback(2, json!([receipt])).await;
        s.check_hidden(true);
        s.feedback(
            3,
            json!([{"type":"WindowDestroyed","internal_id":"silent"}]),
        )
        .await;
        s.check_hidden(false);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_reconnect_retires_the_offer_but_not_the_journal() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.dispatch().await;
        let hide = s.hide_generation();
        s.command(&["enable", "off"]);
        let show = s.dispatch().await.remove(0);
        let frame = json!({"type":"FrameApplied","internal_id":"silent",
            "tx_gen":show.tx_gen,"observed_rect":show.target_rect,"restored_hide":hide});
        let mut owned = window("silent", 100);
        owned["hidden_by_aerogrid"] = json!(true);
        owned["minimized"] = json!(true);
        s.last = poll(
            &s.proxy,
            json!({"bridge_id":"script","batch_floor":10,
            "monitors":[],"windows":[owned]}),
        )
        .await;
        let rejected = json!({"bridge_id":"script","daemon_epoch":s.last.daemon_epoch,
            "batch_seq":9,"events":[frame]});
        assert!(
            !s.proxy
                .call::<_, _, bool>("PushEventBatch", &(rejected.to_string(),))
                .await
                .unwrap()
        );
        s.feedback(11, json!([frame])).await;
        s.check_hidden(true);
        s.next_poll().await;
        let retry = s
            .last
            .commands
            .iter()
            .find_map(|c| match c {
                KWinCommand::ShowAndMove { ops } => ops.first(),
                _ => None,
            })
            .unwrap();
        assert!(retry.unhide && retry.tx_gen > show.tx_gen);
        let mut confirmed = frame;
        confirmed["tx_gen"] = json!(retry.tx_gen);
        s.feedback(12, json!([confirmed])).await;
        s.check_hidden(false);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_bulk_prune_and_rehide_do_not_release_a_live_registration() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.command(&["workspace", "2"]);
        s.dispatch().await;
        s.check_hidden(true);
        let seq = s.wal.latest().unwrap().payload.wal_seq;
        s.coordinator
            .clone()
            .prune_all_hidden_async(seq + 1, vec![], 0, None)
            .await;
        s.check_hidden(true);
        let first_hide = s.hide_generation();
        let restored = |op: &KWinShowMoveWire, hide: u64| {
            json!([{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":op.tx_gen,"observed_rect":op.target_rect,"restored_hide":hide}])
        };
        s.command(&["workspace", "1"]);
        let first = s.dispatch().await.remove(0);
        s.check_hidden(true);
        s.command(&["workspace", "2"]);
        s.dispatch().await;
        let second_hide = s.hide_generation();
        s.feedback(1, restored(&first, first_hide)).await;
        s.check_hidden(true);
        s.command(&["workspace", "1"]);
        let second = s.dispatch().await.remove(0);
        assert!(second.tx_gen > first.tx_gen);
        s.feedback(2, restored(&first, first_hide)).await;
        s.check_hidden(true);
        s.feedback(3, restored(&second, first_hide)).await;
        s.check_hidden(true);
        s.feedback(4, restored(&second, second_hide)).await;
        s.check_hidden(false);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn overflow_snapshot_preserves_acked_suffix_but_replacement_retires_it() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        for epoch in 1..=256 {
            s.backend.request_full_refresh(epoch);
        }
        s.enqueue().await;
        s.next_poll().await;
        assert!(s.last.resync_required);
        let op = s
            .last
            .commands
            .iter()
            .find_map(|cmd| match cmd {
                KWinCommand::ShowAndMove { ops } => ops.first().cloned(),
                _ => None,
            })
            .unwrap();
        s.backend.request_full_refresh(257);
        s.next_poll().await;
        assert!(!s.last.resync_required);
        let frame = json!({"type":"FrameApplied","internal_id":"silent",
            "tx_gen":op.tx_gen,"observed_rect":op.target_rect});
        let windows = [window("silent", 100)];
        s.push(
            1,
            json!([{"type":"FullSnapshot","monitors":[],"windows":windows},frame]),
        )
        .await;
        assert_eq!(
            s.outcomes(),
            [ApplyOutcome::Applied {
                handle: s.handles[0],
                tx_gen: op.tx_gen,
                observed_rect: op.target_rect
            }]
        );
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let retry = s.dispatch().await.remove(0);
        s.last = poll(
            &s.proxy,
            json!({"bridge_id":"script","batch_floor":2,
            "monitors":[],"windows":windows}),
        )
        .await;
        s.push(
            3,
            json!([{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":retry.tx_gen,"observed_rect":retry.target_rect},
            {"type":"WindowGone","internal_id":"silent","tx_gen":retry.tx_gen}]),
        )
        .await;
        assert_eq!(s.outcomes(), []);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restore_retires_old_move_without_consuming_new_fullscreen_readback() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        let first = s.dispatch().await.remove(0);
        let backend = s.backend.clone();
        let restore =
            tokio::task::spawn_blocking(move || backend.restore_all_windows_blocking(&[], LIMIT));
        s.next_poll().await;
        let [KWinCommand::RestoreAll { token }] = s.last.commands.as_slice() else {
            panic!("missing RestoreAll: {:?}", s.last);
        };
        let token = *token;
        s.push(
            1,
            json!([{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":first.tx_gen,"observed_rect":first.target_rect}]),
        )
        .await;
        assert_eq!(s.outcomes(), []);
        let handle = s.handles[0];
        let tx_gen = first.tx_gen + 1;
        s.backend.dispatch_show_and_move(
            2,
            vec![WindowShowMoveOp {
                handle,
                tx_gen,
                topology_epoch: 1,
                unhide: true,
                target_rect: first.target_rect,
                is_floating: false,
                is_native_fullscreen: true,
                cross_dpi_move: false,
            }],
        );
        s.next_poll().await;
        let observed_rect = Rect::new(0, 0, 1600, 900);
        s.push(
            2,
            json!([{"type":"RestoreSummary","token":token,"restored":1,"failed":0},
            {"type":"FrameApplied","internal_id":"silent","tx_gen":tx_gen,
                "observed_rect":observed_rect}]),
        )
        .await;
        assert_eq!(restore.await.unwrap().restored, 1);
        assert_eq!(
            s.outcomes(),
            [ApplyOutcome::Applied {
                handle,
                tx_gen,
                observed_rect
            }]
        );
        s.push(
            3,
            json!([{"type":"WindowGeometryObserved","internal_id":"silent",
            "rect":observed_rect}]),
        )
        .await;
        assert!(matches!(s.events.recv().await,
            Some(PlatformEvent::ConfigureGeometryObserved {tx_gen: captured, ..})
                if captured == tx_gen));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tagged_commit_after_silent_retry_sweep_is_not_a_clamp() {
    late_retry_confirmation(false).await;
}

#[tokio::test]
async fn matching_frame_readback_after_silent_retry_sweep_settles_without_signal() {
    late_retry_confirmation(true).await;
}

async fn late_retry_confirmation(readback: bool) {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, true).await;
        let original = s.dispatch().await;
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let ops = s.dispatch().await;
        let silent = ops.iter().find(|op| op.internal_id == "silent").unwrap();
        let witness = ops.iter().find(|op| op.internal_id == "witness").unwrap();
        assert!(original.iter().all(|op| op.tx_gen < silent.tx_gen));
        assert!(s.handles[0] < s.handles[1]);
        let old = Rect::new(0, 0, 800, 600);
        s.push(
            1,
            json!([{"type":"FrameApplied","internal_id":"witness",
            "tx_gen":witness.tx_gen,"observed_rect":old}]),
        )
        .await;
        // A divergent sibling marks the end of this retry's 250 ms sweep.
        loop {
            let ev = s.events.recv().await.unwrap();
            if let PlatformEvent::ApplyOutcome { outcome, .. } = ev {
                assert_eq!(
                    outcome,
                    ApplyOutcome::Applied {
                        handle: s.handles[1],
                        tx_gen: witness.tx_gen,
                        observed_rect: old
                    }
                );
                break;
            }
        }
        let sample = if readback {
            json!({"type":"FrameApplied","internal_id":"silent",
                "tx_gen":silent.tx_gen,"observed_rect":silent.target_rect})
        } else {
            json!({"type":"WindowGeometryObserved","internal_id":"silent",
                "tx_gen":silent.tx_gen,"rect":silent.target_rect})
        };
        s.push(2, json!([sample])).await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.advance_ms(300));
        s.brain.expire_deadlines(s.clock.advance_ms(200));
        let state = s.brain.geometry_fsm().state(s.handles[0]);
        assert!(
            matches!(state,Some(GeometryState::Idle {last_expected_rect: Some(r)})
            if *r == silent.target_rect),
            "{state:?}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn silent_kwin_expiry_does_not_confirm_the_target() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, true).await;
        let ack = s.last.seq;
        let ops = s.dispatch().await;
        assert_eq!(ops.len(), 2);
        let silent = ops.iter().find(|o| o.internal_id == "silent").unwrap();
        let witness = ops.iter().find(|o| o.internal_id == "witness").unwrap();
        assert!(!silent.is_native_fullscreen && !witness.is_native_fullscreen);
        let old = Rect::new(0, 0, 800, 600);
        assert_ne!(silent.target_rect, old);
        assert_ne!(witness.target_rect, old);
        // Both expectations share one deadline. The reaper visits the silent
        // handle first, so the divergent witness fences the sweep without sleeps.
        assert!(s.handles[0] < s.handles[1]);
        s.push(
            1,
            json!([{"type":"FrameApplied","internal_id":"witness",
                "tx_gen":witness.tx_gen,"observed_rect":old}]),
        )
        .await;
        let mut outcomes = Vec::new();
        loop {
            let ev = s.events.recv().await.unwrap();
            if let PlatformEvent::ApplyOutcome {
                outcome: outcome @ ApplyOutcome::Applied { handle, .. },
                ..
            } = &ev
            {
                outcomes.push(outcome.clone());
                if *handle == s.handles[1] {
                    break;
                }
            }
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.now());
        let state = s.brain.geometry_fsm().state(s.handles[0]);
        assert_eq!(
            outcomes,
            [ApplyOutcome::Applied {
                handle: s.handles[1],
                tx_gen: witness.tx_gen,
                observed_rect: old
            }],
            "silent Brain state: {state:?}"
        );
        assert!(
            matches!(state, Some(GeometryState::Applying { worker_acked:false,
            last_observed_rect:None, expected_gen, .. }) if *expected_gen == silent.tx_gen)
        );
        let replay = poll(
            &s.proxy,
            json!({"bridge_id":"script",
            "daemon_epoch":s.last.daemon_epoch,"last_ack_seq":ack}),
        )
        .await;
        assert_eq!(replay, s.last);
        let frame = json!({"type":"FrameApplied","internal_id":"silent",
            "tx_gen":silent.tx_gen,"observed_rect":silent.target_rect});
        s.push(2, json!([frame, frame])).await;
        let mut readbacks = 0;
        while let Ok(ev) = s.events.try_recv() {
            assert!(!matches!(ev, PlatformEvent::ApplyOutcome { .. }), "{ev:?}");
            if matches!(ev, PlatformEvent::LateConfigureReadback { .. }) {
                readbacks += 1;
            }
            s.brain.push_platform_event(ev);
        }
        assert_eq!(readbacks, 1);
        // Even a matching readback cannot bypass the deadline if the Brain
        // drains it at expiry, before running its deadline sweep.
        s.brain.drain_all(s.clock.advance_ms(500));
        assert!(s.brain.take_pending_async_plans().iter().any(|packet| {
            packet
                .plan
                .show_and_move
                .iter()
                .any(|op| op.handle == s.handles[0] && op.tx_gen > silent.tx_gen)
        }));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn buffered_kwin_frames_cannot_settle_a_later_move_in_the_same_poll() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.enqueue().await;
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let ops = s.dispatch().await;
        let [first, retry] = ops.as_slice() else {
            panic!("unexpected poll: {ops:?}")
        };
        assert!(retry.tx_gen > first.tx_gen);
        let sample = |tx_gen: u64| {
            json!({"type":"WindowGeometryObserved",
            "internal_id":"silent","rect":retry.target_rect,"tx_gen":tx_gen})
        };
        s.push(1, json!([sample(0), sample(first.tx_gen)])).await;
        while let Ok(ev) = s.events.try_recv() {
            assert!(
                !matches!(
                    ev,
                    PlatformEvent::WindowGeometryObserved { .. }
                        | PlatformEvent::ConfigureGeometryObserved { .. }
                        | PlatformEvent::ApplyOutcome { .. }
                ),
                "{ev:?}"
            );
        }
        s.push(2, json!([sample(retry.tx_gen)])).await;
        assert_eq!(
            s.outcomes(),
            [ApplyOutcome::Applied {
                handle: s.handles[0],
                tx_gen: retry.tx_gen,
                observed_rect: retry.target_rect
            }]
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retry_staged_before_coordinator_rejects_old_native_sample() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        let first = s.dispatch().await.remove(0);
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        // Brain has staged the retry; the backend still owns the first offer.
        s.push(
            1,
            json!([{"type":"WindowGeometryObserved","internal_id":"silent",
            "rect":Rect::new(0,0,800,600),"tx_gen":first.tx_gen}]),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.now());
        assert!(matches!(
            s.brain.geometry_fsm().state(s.handles[0]),
            Some(GeometryState::Applying {
                last_observed_rect: None,
                ..
            })
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_current_gone_is_authoritative_after_silent_exhaustion() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        s.dispatch().await;
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let retry = s.dispatch().await.remove(0);
        let screen = Rect::new(0, 0, 1920, 1080);
        s.push(
            1,
            json!([{"type":"MonitorsChanged","monitors":[{
            "id":"virtual","name":"virtual","is_primary":true,"rect":screen,
            "work_area":screen,"scale_factor":1.0}]}]),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.now());
        assert!(
            s.brain
                .take_pending_async_plans()
                .iter()
                .all(|p| p.plan.show_and_move.is_empty())
        );
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let h = s.handles[0];
        assert!(s.brain.world().window_by_handle(h).is_some());
        s.push(
            2,
            json!([{"type":"WindowGone","internal_id":"silent","tx_gen":retry.tx_gen}]),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.now());
        assert!(s.brain.world().window_by_handle(h).is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queued_kwin_retry_rejects_pre_offer_feedback() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        let first = s.dispatch().await.remove(0);
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        s.enqueue().await;
        let geom = json!({"type":"WindowGeometryObserved","internal_id":"silent",
            "rect":first.target_rect,"left_mouse_down":false});
        let gone = json!({"type":"WindowGone","internal_id":"silent","tx_gen":first.tx_gen});
        s.push(1,json!([geom,gone,{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":first.tx_gen,"observed_rect":first.target_rect}])).await;
        while let Ok(ev) = s.events.try_recv() {
            assert!(!matches!(ev, PlatformEvent::WindowGeometryObserved { .. }
                | PlatformEvent::ConfigureGeometryObserved { .. }
                | PlatformEvent::ApplyOutcome { .. }), "{ev:?}");
        }
        let retry = s.dispatch().await.remove(0);
        assert!(retry.tx_gen > first.tx_gen);
        s.push(2,json!([gone,geom,{"type":"FrameApplied","internal_id":"silent",
            "tx_gen":retry.tx_gen,"observed_rect":retry.target_rect}])).await;
        let mut outcomes = Vec::new();
        while let Ok(ev) = s.events.try_recv() {
            if let PlatformEvent::ApplyOutcome { outcome,.. } = &ev {
                outcomes.push(outcome.clone());
            }
            s.brain.push_platform_event(ev);
        }
        assert_eq!(outcomes,[ApplyOutcome::Applied {handle:s.handles[0],
            tx_gen:retry.tx_gen, observed_rect:retry.target_rect}]);
        s.brain.drain_all(s.clock.now());
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        assert!(matches!(s.brain.geometry_fsm().state(s.handles[0]),
            Some(GeometryState::Idle {last_expected_rect:Some(rect)}) if *rect == retry.target_rect));
    }).await.unwrap();
}

#[tokio::test]
async fn silent_kwin_deadlines_do_not_invent_a_clamp() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        let first = s.dispatch().await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].target_rect, Rect::new(0, 0, 1920, 1080));
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let retry = s.dispatch().await;
        assert_eq!(retry.len(), 1);
        assert!(retry[0].tx_gen > first[0].tx_gen);
        assert_eq!(retry[0].target_rect, first[0].target_rect);
        s.brain.expire_deadlines(s.clock.advance_ms(500));
        let handle = s.handles[0];
        let key = s.brain.world().window_by_handle(handle).unwrap();
        assert_eq!(
            s.brain.world().windows()[key].manageability,
            Manageability::Managed,
            "silent Brain state: {:?}",
            s.brain.geometry_fsm().state(handle)
        );
        assert!(s.brain.take_pending_async_plans().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn kwin_focus_receipt_rejection_preserves_focus_only_retry() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let mut s = Session::new(&bus, false).await;
        let first = s.dispatch().await.remove(0);
        let generation = |reply: &KWinPollResponse| {
            reply
                .commands
                .iter()
                .find_map(|cmd| match cmd {
                    KWinCommand::HideAndFocus { focus: Some(f), .. }
                        if f.internal_id.as_deref() == Some("silent") =>
                    {
                        Some(f.focus_gen)
                    }
                    _ => None,
                })
                .unwrap()
        };
        let initial = generation(&s.last);
        s.push(
            1,
            json!([
                {"type":"FrameApplied","internal_id":"silent","tx_gen":first.tx_gen,
                    "observed_rect":first.target_rect},
                {"type":"FocusApplied","internal_id":null,"focus_gen":initial},
                {"type":"FocusApplied","internal_id":"silent","focus_gen":initial-1}
            ]),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.now());
        let pending = s.brain.focus_fsm().expectation().unwrap();
        assert_eq!(pending.focus_gen, initial);
        assert_eq!(pending.settled_until, None);
        s.brain.expire_deadlines(s.clock.advance_ms(1199));
        assert!(s.brain.take_pending_async_plans().is_empty());
        s.brain.expire_deadlines(s.clock.advance_ms(1));
        assert_eq!(s.dispatch().await, []);
        let retry = generation(&s.last);
        assert!(retry > initial);
        s.push(
            2,
            json!([
                {"type":"FocusApplied","internal_id":"silent","focus_gen":retry}
            ]),
        )
        .await;
        while let Ok(ev) = s.events.try_recv() {
            s.brain.push_platform_event(ev);
        }
        s.brain.drain_all(s.clock.now());
        let applied = s.brain.focus_fsm().expectation().unwrap();
        assert_eq!(applied.focus_gen, retry);
        assert_eq!(
            applied.settled_until,
            Some(s.clock.now().saturating_add_us(100_000))
        );
        s.brain.expire_deadlines(s.clock.advance_ms(1201));
        assert!(s.brain.focus_fsm().expectation().is_none());
        assert!(s.brain.take_pending_async_plans().is_empty());
    })
    .await
    .unwrap();
}
