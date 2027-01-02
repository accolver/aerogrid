//! Force interleavings inside the real zbus methods on a separate bus per test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::support::PrivateDbus;
use super::*;
use crate::kglobalaccel::{
    KGLOBALACCEL_COMPONENT, KGLOBALACCEL_PATH, KGlobalAccelBinding, KGlobalAccelKeySeqList,
};
use crate::protocol::{KWinEventBatchRequest, KWinPollRequest};
use aero_platform::{HideMethod, Rect};
use serde_json::json;

mod wal;

#[path = "../../tests/support/kga.rs"]
mod kga;

#[derive(Default)]
pub(super) struct Gates {
    pub(super) pause: AtomicBool,
    pub(super) parked: Notify,
    pub(super) awake: Notify,
    pub(super) resume: Notify,
    pub(super) contended: Notify,
}

async fn start(bus: &PrivateDbus, sink: WaylandEventSink) -> (Arc<KdeBackend>, Proxy<'static>) {
    start_with_origin(bus, sink, None, None).await
}

async fn start_with_origin(
    bus: &PrivateDbus,
    sink: WaylandEventSink,
    origin: Option<Instant>,
    trace: Option<Arc<KwinWalTrace>>,
) -> (Arc<KdeBackend>, Proxy<'static>) {
    let client = bus.connect().await;
    client.request_name(KDE_KWIN_BUS_NAME).await.unwrap();
    let mut cfg = KdeBackendConfig::new(CompiledKeymap::default());
    cfg.clock_origin = origin;
    cfg.wal_trace = trace;
    cfg.include_system_lock_bus = false;
    let backend = KdeBackend::start(cfg, bus.connect().await, sink)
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
    (backend, proxy)
}

fn snapshot(id: &str) -> KWinPollRequest {
    KWinPollRequest {
        batch_floor: None,
        bridge_id: id.into(),
        daemon_epoch: 0,
        last_ack_seq: 0,
        monitors: Some(vec![]),
        windows: Some(vec![]),
    }
}

async fn poll(proxy: Proxy<'static>, req: KWinPollRequest) -> KWinPollResponse {
    let reply: String = proxy
        .call("PollCommands", &(serde_json::to_string(&req).unwrap(),))
        .await
        .unwrap();
    serde_json::from_str(&reply).unwrap()
}

async fn replace_awake(id: &str, future_ack: bool) {
    let bus = PrivateDbus::start().await;
    let (backend, proxy) = start(&bus, Arc::new(|_| {})).await;
    let iface = backend
        .dbus_conn
        .object_server()
        .interface::<_, KWinBridgeIface>(KWIN_BRIDGE_OBJECT_PATH)
        .await
        .unwrap();
    let gates = &iface.get().await.gates;
    let first = poll(proxy.clone(), snapshot("first")).await;
    let mut req = KWinPollRequest {
        batch_floor: None,
        bridge_id: "first".into(),
        daemon_epoch: first.daemon_epoch,
        last_ack_seq: if future_ack { u64::MAX } else { first.seq },
        monitors: None,
        windows: None,
    };
    gates.pause.store(true, Ordering::Release);
    let old = tokio::spawn(poll(proxy.clone(), req.clone()));
    gates.parked.notified().await;
    backend.request_full_refresh(41);
    gates.awake.notified().await;
    let replacement = poll(proxy.clone(), snapshot(id)).await;
    assert!(!replacement.superseded);
    backend.request_full_refresh(42);
    gates.resume.notify_one();
    let stale = old.await.unwrap();
    assert!(stale.superseded && stale.commands.is_empty(), "{stale:?}");
    req.bridge_id = id.into();
    req.last_ack_seq = replacement.seq;
    let current = poll(proxy, req).await;
    assert_eq!(current.seq, replacement.seq + 1);
    assert!(matches!(
        current.commands.as_slice(),
        [KWinCommand::RequestFullRefresh { epoch: 42 }]
    ));
}

const LIMIT: Duration = Duration::from_secs(5);

fn shortcut(
    mode: &str,
    id: u32,
    key: &str,
    physical: aero_platform::PhysicalKey,
) -> Arc<CompiledKeymap> {
    Arc::new(CompiledKeymap {
        mode: mode.into(),
        bindings: vec![aero_platform::CompiledBinding {
            id,
            raw_notation: format!("alt-{key}"),
            modifiers: aero_platform::KeyModifiers::ALT,
            logical_key: aero_platform::LogicalKey(key.into()),
            ansi_physical_key: physical,
            repeatable: true,
        }],
    })
}

#[derive(Default)]
pub(super) struct BindingGate(Mutex<Option<(oneshot::Sender<()>, std_mpsc::Receiver<()>)>>);

impl BindingGate {
    pub(super) fn before_lock(&self) {
        let gate = self.0.lock().unwrap().take();
        if let Some((ready, resume)) = gate {
            ready.send(()).unwrap();
            resume.recv_timeout(LIMIT).unwrap();
        }
    }
}

async fn park_live_update(backend: &Arc<KdeBackend>) -> (std_mpsc::SyncSender<()>, JoinHandle<()>) {
    let (ready, parked) = oneshot::channel();
    let (resume, wait) = std_mpsc::sync_channel(1);
    *backend.binding_gate.0.lock().unwrap() = Some((ready, wait));
    let worker = backend.clone();
    let live = tokio::task::spawn_blocking(move || {
        worker.set_active_bindings_async(
            CommandToken(3),
            "resize",
            shortcut("resize", 3, "j", aero_platform::PhysicalKey::J),
        );
    });
    tokio::time::timeout(LIMIT, parked).await.unwrap().unwrap();
    (resume, live)
}

async fn start_with_main(
    bus: &PrivateDbus,
) -> (
    Arc<KdeBackend>,
    Proxy<'static>,
    tokio::sync::mpsc::Receiver<PlatformEvent>,
) {
    use aero_platform::PhysicalKey;
    let (tx, mut events) = tokio::sync::mpsc::channel(16);
    let (backend, proxy) = start(
        bus,
        Arc::new(move |ev| {
            if matches!(
                ev,
                PlatformEvent::RpcResult { .. }
                    | PlatformEvent::HotkeyTriggered { .. }
                    | PlatformEvent::HotkeyRepeat { .. }
            ) {
                tx.try_send(ev).unwrap();
            }
        }),
    )
    .await;
    backend.set_active_bindings_async(
        CommandToken(1),
        "main",
        shortcut("main", 1, "h", PhysicalKey::H),
    );
    assert!(matches!(
        tokio::time::timeout(LIMIT, events.recv()).await.unwrap(),
        Some(PlatformEvent::RpcResult {
            token: CommandToken(1),
            result: Ok(RpcPayload::BindingsApplied { .. }),
            ..
        })
    ));

    (backend, proxy, events)
}

async fn wait_for_replay(state: &Mutex<kga::MockKgaState>) {
    // Require actual replay of the previous mode before admitting the live update.
    tokio::time::timeout(LIMIT, async {
        while state.lock().unwrap().set_calls.len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn terminal_restore_fences_live_shortcut_waiting_for_admission() {
    let bus = PrivateDbus::start().await;
    let state = Arc::new(Mutex::new(kga::MockKgaState::default()));
    let _registrar = kga::serve_kglobalaccel(&bus, state.clone()).await;
    let (backend, proxy, mut events) = start_with_main(&bus).await;
    let first = poll(proxy.clone(), snapshot("script")).await;
    wait_for_replay(&state).await;
    assert_eq!(backend.kga_action_map.lock().unwrap().bindings.len(), 1);
    let active = backend.state.lock().unwrap().cache.runtime_config;
    assert!(active.wm_active);
    let (resume, live) = park_live_update(&backend).await;
    let worker = backend.clone();
    let restore =
        tokio::task::spawn_blocking(move || worker.restore_all_windows_blocking(&[], LIMIT));
    let terminal = poll(
        proxy.clone(),
        KWinPollRequest {
            daemon_epoch: first.daemon_epoch,
            last_ack_seq: first.seq,
            monitors: None,
            windows: None,
            ..snapshot("script")
        },
    )
    .await;
    assert!(matches!(
        terminal.commands.as_slice(),
        [KWinCommand::RestoreAll { .. }]
    ));
    resume.send(()).unwrap();
    live.await.unwrap();
    let result = tokio::time::timeout(LIMIT, events.recv()).await.unwrap();
    backend.on_runtime_config_changed(active);
    let replay = poll(proxy, snapshot("replacement")).await;
    assert_eq!(restore.await.unwrap().failed, 1);
    assert!(matches!(
        result,
        Some(PlatformEvent::RpcResult {
            token: CommandToken(3),
            result: Err(PlatformError::BridgeDisconnected),
            ..
        })
    ));
    assert!(replay.commands.iter().any(|cmd| matches!(
        cmd,
        KWinCommand::UpdateRuntimeConfig {
            wm_active: false,
            ..
        }
    )));
    assert!(
        backend
            .state
            .lock()
            .unwrap()
            .cache
            .active_bindings
            .is_none()
    );
    assert!(backend.kga_action_map.lock().unwrap().bindings.is_empty());
    let st = state.lock().unwrap();
    assert_eq!(st.set_calls.len(), 2);
    assert_eq!(st.registered_actions, Vec::<String>::new());
}

#[tokio::test]
async fn live_shortcut_wins_over_snapshot_before_cache_admission() {
    async fn hold(registrar: &Connection, action: &str) {
        for member in ["globalShortcutPressed", "globalShortcutRepeated"] {
            registrar
                .emit_signal(
                    None::<&str>,
                    "/component/aerogrid",
                    "org.kde.kglobalaccel.Component",
                    member,
                    &(KGLOBALACCEL_COMPONENT, action, 1_i64),
                )
                .await
                .unwrap();
        }
    }
    let bus = PrivateDbus::start().await;
    let state = Arc::new(Mutex::new(kga::MockKgaState::default()));
    let registrar = kga::serve_kglobalaccel(&bus, state.clone()).await;
    let (backend, proxy, mut events) = start_with_main(&bus).await;
    let (resume, live) = park_live_update(&backend).await;
    assert!(!poll(proxy, snapshot("script")).await.superseded);
    wait_for_replay(&state).await;
    // Wait for publication, not just setShortcutKeys: a replay must keep
    // the original Brain token rather than becoming a startup registration.
    drop(
        tokio::time::timeout(LIMIT, backend.kga_lock.lock())
            .await
            .unwrap(),
    );
    let action = state.lock().unwrap().registered_actions[0].clone();
    hold(&registrar, &action).await;
    assert!(matches!(
        tokio::time::timeout(LIMIT, events.recv()).await.unwrap(),
        Some(PlatformEvent::HotkeyTriggered { binding_id: 1, .. })
    ));
    let Some(PlatformEvent::HotkeyRepeat {
        binding_id: 1,
        registration: Some(CommandToken(1)),
        mode,
        permit,
        ..
    }) = tokio::time::timeout(LIMIT, events.recv()).await.unwrap()
    else {
        panic!("missing replayed main repeat");
    };
    assert_eq!(mode, "main");
    resume.send(()).unwrap();
    live.await.unwrap();
    assert!(
        matches!(tokio::time::timeout(LIMIT, events.recv()).await.unwrap(),
        Some(PlatformEvent::RpcResult {token: CommandToken(3), result: Ok(RpcPayload::BindingsApplied { mode, warnings }), ..}) if mode == "resize" && warnings.is_empty())
    );
    assert!(!permit.claim(), "replacement must cancel any queued repeat");
    let (old, new) = {
        let st = state.lock().unwrap();
        let old = st.set_calls[0].0.clone();
        assert_eq!(st.set_calls[1].0, old);
        let [action] = st.registered_actions.as_slice() else {
            panic!("{:?}", st.registered_actions)
        };
        assert!(action.ends_with(":mode-resize-id-3"), "{action}");
        let (name, keys, flags) = st.set_calls.last().unwrap();
        assert_eq!(name, action);
        assert_eq!(*flags, 0x6);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, [crate::keymap::QT_ALT_MODIFIER | 0x4a, 0, 0, 0]);
        (old, action.clone())
    };
    hold(&registrar, &old).await;
    hold(&registrar, &new).await;
    assert!(matches!(
        tokio::time::timeout(LIMIT, events.recv()).await.unwrap(),
        Some(PlatformEvent::HotkeyTriggered { binding_id: 3, .. })
    ));
    assert!(matches!(
        tokio::time::timeout(LIMIT, events.recv()).await.unwrap(),
        Some(PlatformEvent::HotkeyRepeat { binding_id: 3, registration: Some(CommandToken(3)), mode, permit, .. }) if mode == "resize" && permit.claim()
    ));
}

async fn observed(
    bus: &PrivateDbus,
) -> (
    Arc<KdeBackend>,
    Proxy<'static>,
    Arc<KdeServiceWitness>,
    KWinPollResponse,
) {
    let client = bus.connect().await;
    client.request_name(KDE_KWIN_BUS_NAME).await.unwrap();
    client.request_name(KGLOBALACCEL_BUS_NAME).await.unwrap();
    let mut cfg = KdeBackendConfig::new(CompiledKeymap::default());
    cfg.include_system_lock_bus = false;
    let witness = Arc::new(KdeServiceWitness::new());
    let backend =
        KdeBackend::start_observed(cfg, bus.connect().await, Arc::new(|_| {}), witness.clone())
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
    let mut req = snapshot("script");
    req.windows = Some(
        (1..=50)
            .map(|i| {
                serde_json::from_value(json!({
                    "internal_id": i.to_string(), "pid": 42, "resource_class": "konsole",
                    "normal_window": true, "frame": Rect::new(0, 0, 800, 600)
                }))
                .unwrap()
            })
            .collect(),
    );
    let first = poll(proxy.clone(), req).await;
    (backend, proxy, witness, first)
}

async fn complete_schedule(
    backend: &KdeBackend,
    proxy: &Proxy<'static>,
    witness: &KdeServiceWitness,
    first: &KWinPollResponse,
) {
    let rect = Rect::new(0, 0, 800, 600);
    for index in 0..200 {
        let plan = u64::try_from(index).unwrap() + 10;
        let at = SimInstant(plan * 100);
        let binding = if index % 2 == 0 { 2 } else { 1 };
        witness.ingress(binding, at);
        assert_eq!(witness.consume_ingress(binding, at), Some(1));
        assert!(witness.reserve(index, plan, 1));
        if binding == 2 {
            backend.dispatch_hide_and_focus(
                plan,
                (1..=50)
                    .map(|i| WindowHideOp {
                        handle: PlatformWindowHandle(i),
                        tx_gen: plan,
                        topology_epoch: 1,
                        method: HideMethod::WaylandMinimize,
                        corner_attempt: None,
                        resize_park: None,
                        park_position: None,
                        restore_rect: rect,
                    })
                    .collect(),
                None,
            );
            assert_eq!(witness.batch(index), Some((0, 0, 50)));
        } else {
            backend.dispatch_show_and_move(
                plan,
                (1..=50)
                    .rev()
                    .map(|i| WindowShowMoveOp {
                        handle: PlatformWindowHandle(i),
                        tx_gen: plan,
                        topology_epoch: 1,
                        unhide: true,
                        target_rect: rect,
                        is_floating: false,
                        is_native_fullscreen: false,
                        cross_dpi_move: false,
                    })
                    .collect(),
            );
            backend.dispatch_hide_and_focus(
                plan,
                vec![],
                Some(FocusOp {
                    target: Some(PlatformWindowHandle(1)),
                    focus_gen: plan,
                    raise: true,
                }),
            );
            assert_eq!(witness.batch(index), Some((50, 50, 0)));
        }
        if index == 99 {
            let reply = poll(
                proxy.clone(),
                KWinPollRequest {
                    bridge_id: "script".into(),
                    daemon_epoch: first.daemon_epoch,
                    last_ack_seq: first.seq,
                    monitors: None,
                    windows: None,
                    batch_floor: None,
                },
            )
            .await;
            assert_eq!(reply.commands.len(), 150);
            backend.request_full_refresh(1);
            let ack = poll(
                proxy.clone(),
                KWinPollRequest {
                    bridge_id: "script".into(),
                    daemon_epoch: first.daemon_epoch,
                    last_ack_seq: reply.seq,
                    monitors: None,
                    windows: None,
                    batch_floor: None,
                },
            )
            .await;
            assert_eq!(ack.commands.len(), 1);
        }
    }
}

#[tokio::test]
async fn service_checks_translated_sets_and_seals_before_teardown() {
    let bus = PrivateDbus::start().await;
    let (backend, proxy, witness, first) = observed(&bus).await;
    complete_schedule(&backend, &proxy, &witness, &first).await;
    assert_ne!(witness.summary().1, 0); // missing actor handoff
    witness.freeze();
    assert_eq!(witness.summary(), (1, 0));
    poll(proxy, snapshot("script")).await;
    backend.shutdown();
    assert_eq!(witness.summary(), (1, 0));
}

#[tokio::test]
async fn service_freeze_during_resolved_ingress_cannot_pass() {
    let bus = PrivateDbus::start().await;
    let (backend, proxy, witness, first) = observed(&bus).await;
    complete_schedule(&backend, &proxy, &witness, &first).await;
    // An extra press reaches the clock after action resolution. Freeze at
    // that exact point, before the listener can publish ingress or call the sink.
    let sealed = Arc::new(std::sync::OnceLock::new());
    let capture = sealed.clone();
    let clock_witness = witness.clone();
    let delivered = Arc::new(Notify::new());
    let sink = delivered.clone();
    let listener = spawn_listener(
        bus.connect().await,
        KGLOBALACCEL_BUS_NAME.into(),
        Arc::new(Mutex::new(KGlobalAccelActionMap::new(
            "main".into(),
            None,
            BTreeMap::from([(
                "mode-main-id-2".into(),
                KGlobalAccelBinding {
                    binding_id: 2,
                    repeatable: false,
                    registered_at: zbus::message::Sequence::default(),
                },
            )]),
        ))),
        Arc::new(move |ev| {
            assert!(matches!(
                ev,
                PlatformEvent::HotkeyTriggered {
                    binding_id: 2,
                    at: SimInstant(30000)
                }
            ));
            sink.notify_one();
        }),
        Arc::new(move || {
            clock_witness.freeze();
            capture.get_or_init(|| clock_witness.summary());
            SimInstant(30000)
        }),
        Some(service::StreamGuard(witness.clone())),
    );
    // The listener subscribes asynchronously; only the first delivered
    // signal can set the captured verdict.
    tokio::time::timeout(LIMIT, async {
        loop {
            tokio::select! {
                () = delivered.notified() => break,
                result = proxy.connection().emit_signal(
                    None::<&str>, "/component/aerogrid", "org.kde.kglobalaccel.Component",
                    "globalShortcutPressed", &("aerogrid", "mode-main-id-2", 0_i64)
                ) => result.unwrap(),
            }
        }
    })
    .await
    .unwrap();
    listener.abort();
    assert_ne!(*sealed.get().unwrap(), (1, 0));
    assert_eq!(sealed.get(), Some(&witness.summary()));
}

#[tokio::test]
async fn service_owner_reacquisition_only_invalidates_before_freeze() {
    for (index, name) in [KDE_KWIN_BUS_NAME, KGLOBALACCEL_BUS_NAME]
        .into_iter()
        .enumerate()
    {
        for freeze_first in [false, true] {
            let bus = PrivateDbus::start().await;
            let (backend, proxy, witness, first) = observed(&bus).await;
            complete_schedule(&backend, &proxy, &witness, &first).await;
            // Startup installs these two tasks in name order. Join the actual
            // watcher to fence delivery even when the interval is sealed.
            let watcher = backend.tasks.lock().unwrap().remove(index);
            if freeze_first {
                witness.freeze();
                assert_eq!(witness.summary(), (1, 0));
            }
            let before = witness.summary();
            let owner = proxy.connection();
            assert!(owner.release_name(name).await.unwrap());
            owner.request_name(name).await.unwrap();
            tokio::time::timeout(LIMIT, watcher).await.unwrap().unwrap();
            assert_eq!(witness.summary() == before, freeze_first, "{name}");
            witness.freeze();
            assert_eq!(witness.summary() == (1, 0), freeze_first, "{name}");
        }
    }
}

#[tokio::test]
async fn service_rejects_duplicate_uuid_even_on_full_count_and_later_retry() {
    let bus = PrivateDbus::start().await;
    let (backend, _proxy, witness, _) = observed(&bus).await;
    witness.ingress(2, SimInstant(7));
    assert_eq!(witness.consume_ingress(2, SimInstant(7)), Some(1));
    assert!(witness.reserve(0, 41, 1));
    let mut hides: Vec<_> = (1..=50)
        .map(|i| WindowHideOp {
            handle: PlatformWindowHandle(i),
            tx_gen: 41,
            topology_epoch: 1,
            method: HideMethod::WaylandMinimize,
            corner_attempt: None,
            resize_park: None,
            park_position: None,
            restore_rect: Rect::new(0, 0, 800, 600),
        })
        .collect();
    hides[0].handle = PlatformWindowHandle(2);
    backend.dispatch_hide_and_focus(41, hides.clone(), None);
    assert_ne!(witness.summary().1 & service::TRANSLATION, 0);
    hides[0].handle = PlatformWindowHandle(1);
    backend.dispatch_hide_and_focus(41, hides, None);
    assert_eq!(witness.batch(0), None);
    assert_eq!(witness.consume_ingress(2, SimInstant(7)), None);
    assert!(!witness.reserve(1, 41, 1));
}

#[tokio::test]
async fn service_latches_replays_qml_and_same_script_reconnect() {
    let bus = PrivateDbus::start().await;
    let (_backend, proxy, witness, first) = observed(&bus).await;
    let replay = poll(
        proxy.clone(),
        KWinPollRequest {
            bridge_id: "script".into(),
            daemon_epoch: first.daemon_epoch,
            last_ack_seq: 0,
            monitors: None,
            windows: None,
            batch_floor: None,
        },
    )
    .await;
    assert_eq!(replay.seq, first.seq);
    assert_ne!(witness.summary().1 & service::REPLAY, 0);
    let batch = json!({"bridge_id":"script","daemon_epoch":first.daemon_epoch,"batch_seq":1,
        "events":[{"type":"HotkeyTriggered","binding_id":2}]});
    assert!(
        proxy
            .call::<_, _, bool>("PushEventBatch", &(batch.to_string(),))
            .await
            .unwrap()
    );
    assert_ne!(witness.summary().1 & service::BATCH, 0);
    let mut next = snapshot("script");
    next.batch_floor = Some(2);
    poll(proxy, next).await;
    witness.freeze();
    assert_eq!(witness.summary().0, 2);
    assert_ne!(witness.summary().1 & service::AUTHORITY, 0);
}

#[tokio::test]
async fn focus_receipt_distinguishes_missing_window_from_desktop() {
    let bus = PrivateDbus::start().await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    let (backend, proxy) = start(&bus, Arc::new(move |ev| log.lock().unwrap().push(ev))).await;
    let mut req = snapshot("script");
    let first = poll(proxy.clone(), req.clone()).await;
    let malformed = json!({"bridge_id":"script","daemon_epoch":first.daemon_epoch,"batch_seq":1,"events":[
        {"type":"FocusApplied","focus_gen":2,"internal_id":null},
        {"type":"FocusApplied","focus_gen":3}
    ]});
    assert!(parse_kwin_event_batch(&malformed.to_string()).is_err());
    assert!(matches!(
        proxy
            .call::<_, _, bool>("PushEventBatch", &(malformed.to_string(),))
            .await,
        Err(zbus::Error::FDO(err))
            if matches!(err.as_ref(), zbus::fdo::Error::InvalidArgs(..))
    ));
    assert_eq!(events.lock().unwrap().len(), 1);
    // The rejected batch neither partially publishes nor consumes its number.
    let raw = json!({"bridge_id":"script","daemon_epoch":first.daemon_epoch,"batch_seq":1,"events":[
        {"type":"FocusApplied","focus_gen":1,"internal_id":"gone"},
        {"type":"FocusApplied","focus_gen":2,"internal_id":null}
    ]});
    for _ in 0..2 {
        assert!(
            proxy
                .call::<_, _, bool>("PushEventBatch", &(raw.to_string(),))
                .await
                .unwrap()
        );
    }
    assert!(matches!(
        events.lock().unwrap().as_slice(),
        [
            PlatformEvent::BridgeReconnected { .. },
            PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen: 2,
                    target: None
                },
                ..
            }
        ]
    ));
    for (focus_gen, target) in [(1, Some(PlatformWindowHandle(99))), (2, None)] {
        backend.dispatch_hide_and_focus(
            focus_gen,
            vec![],
            Some(FocusOp {
                target,
                focus_gen,
                raise: true,
            }),
        );
    }
    req.windows = None;
    req.monitors = None;
    req.daemon_epoch = first.daemon_epoch;
    req.last_ack_seq = first.seq;
    let response = poll(proxy, req).await;
    assert!(matches!(
        response.commands.as_slice(),
        [KWinCommand::HideAndFocus {
            focus: Some(KWinFocusWire {
                internal_id: None,
                focus_gen: 2
            }),
            ..
        }]
    ));
}

#[tokio::test]
async fn delayed_hide_ack_preserves_newer_configure() {
    tokio::time::timeout(LIMIT, delayed_hide()).await.unwrap();
}

async fn delayed_hide() {
    let bus = PrivateDbus::start().await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    // A future origin pins elapsed() to zero for this bounded test. Neither
    // slow D-Bus calls nor a busy CI host can trigger the 250 ms reaper.
    let trace = Arc::new(KwinWalTrace::default());
    let (backend, proxy) = start_with_origin(
        &bus,
        Arc::new(move |ev| log.lock().unwrap().push(ev)),
        Some(Instant::now() + LIMIT),
        Some(trace.clone()),
    )
    .await;
    let old = Rect::new(0, 0, 800, 600);
    let target = Rect::new(960, 32, 960, 1048);
    let mut req = snapshot("script");
    req.windows = Some(serde_json::from_value(json!([{
        "internal_id":"a", "pid":42, "resource_class":"konsole", "normal_window":true, "frame":old
    }])).unwrap());
    let first = poll(proxy.clone(), req.clone()).await;
    let handle = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|ev| match ev {
            PlatformEvent::BridgeReconnected { live_windows, .. } => {
                live_windows.first().map(|w| w.handle)
            }
            _ => None,
        })
        .unwrap();
    req.windows = None;
    req.monitors = None;
    req.daemon_epoch = first.daemon_epoch;
    req.last_ack_seq = first.seq;
    let delivery = trace.begin(1, trace.epoch(), Instant::now(), &[hide_op(handle, old)]);
    poll_hide_then_show(&backend, &proxy, req, handle, old, target).await;
    check_configure_feedback(&proxy, first.daemon_epoch, &events, handle, old, target).await;
    let snapshot = delivery_json(&delivery);
    assert_eq!(snapshot["seq"], first.seq + 1);
    assert_eq!(snapshot["poll"], 2);
    assert_eq!(snapshot["replays"], 0);
    assert!(snapshot["ack_us"].is_u64());
    assert!(snapshot["targets"][0]["superseded_us"].is_u64());
    assert_eq!(snapshot["targets"][0]["receipt"], "hidden");
    assert_eq!(snapshot["targets"][0]["batch"], 1);
}

fn delivery_json(delivery: &KwinDelivery) -> serde_json::Value {
    serde_json::to_value(delivery.try_snapshot().unwrap()).unwrap()
}

fn hide_op(handle: PlatformWindowHandle, old: Rect) -> WindowHideOp {
    WindowHideOp {
        handle,
        tx_gen: 5,
        topology_epoch: 1,
        method: HideMethod::WaylandMinimize,
        corner_attempt: None,
        resize_park: None,
        park_position: None,
        restore_rect: old,
    }
}

async fn poll_hide_then_show(
    backend: &KdeBackend,
    proxy: &Proxy<'static>,
    mut req: KWinPollRequest,
    handle: PlatformWindowHandle,
    old: Rect,
    target: Rect,
) {
    backend.dispatch_hide_and_focus(1, vec![hide_op(handle, old)], None);
    let hide = poll(proxy.clone(), req.clone()).await;
    assert!(
        matches!(hide.commands.as_slice(), [KWinCommand::HideAndFocus { hides, .. }]
        if hides.len() == 1 && hides[0].internal_id == "a" && hides[0].tx_gen == 5)
    );
    req.last_ack_seq = hide.seq;
    backend.dispatch_show_and_move(
        2,
        vec![WindowShowMoveOp {
            handle,
            tx_gen: 6,
            topology_epoch: 1,
            unhide: true,
            target_rect: target,
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }],
    );
    let show = poll(proxy.clone(), req).await;
    assert!(
        matches!(show.commands.as_slice(), [KWinCommand::ShowAndMove { ops }]
        if ops.len() == 1 && ops[0].internal_id == "a" && ops[0].tx_gen == 6
            && ops[0].unhide && !ops[0].is_native_fullscreen && ops[0].target_rect == target)
    );
}

async fn check_configure_feedback(
    proxy: &Proxy<'_>,
    epoch: u64,
    events: &Mutex<Vec<PlatformEvent>>,
    handle: PlatformWindowHandle,
    old: Rect,
    target: Rect,
) {
    let push = async |seq: u64, batch: serde_json::Value| {
        let raw = json!({"bridge_id":"script","daemon_epoch":epoch,
            "batch_seq":seq,"events":batch});
        assert!(
            proxy
                .call::<_, _, bool>("PushEventBatch", &(raw.to_string(),))
                .await
                .unwrap()
        );
    };
    let outcomes = || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|ev| match ev {
                PlatformEvent::ApplyOutcome { outcome, .. } => Some(outcome.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    push(
        1,
        json!([
            {"type":"WindowHidden","internal_id":"a","tx_gen":5},
            {"type":"FrameApplied","internal_id":"a","tx_gen":6,"observed_rect":old}
        ]),
    )
    .await;
    let hidden = ApplyOutcome::Hidden { handle, tx_gen: 5 };
    assert_eq!(
        outcomes(),
        std::slice::from_ref(&hidden),
        "premature configure settlement"
    );
    push(
        2,
        json!([{"type":"WindowGeometryObserved","internal_id":"a","rect":target,
                    "left_mouse_down":false}]),
    )
    .await;
    assert_eq!(
        outcomes(),
        [
            hidden,
            ApplyOutcome::Applied {
                handle,
                tx_gen: 6,
                observed_rect: target,
            }
        ]
    );
}

#[tokio::test]
async fn batch_sequence_fences_reconnect_and_downgrade() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let (_backend, proxy) = start(&bus, Arc::new(move |ev| log.lock().unwrap().push(ev))).await;
        let first = poll(proxy.clone(), snapshot("first")).await;
        let send = async |id: &str, seq: Option<u64>| {
            let mut raw = json!({"bridge_id":id, "daemon_epoch":first.daemon_epoch,
                "events":[{"type":"TrayAction","action":"ExitModeToMain"}]});
            if let Some(n) = seq {
                raw["batch_seq"] = json!(n);
            }
            proxy
                .call::<_, _, bool>("PushEventBatch", &(raw.to_string(),))
                .await
                .unwrap()
        };
        assert!(send("first", None).await);
        assert!(send("first", Some(1)).await);
        assert!(!send("first", None).await);
        let reconnect = json!({"bridge_id":"first","batch_floor":2,"windows":[],"monitors":[]});
        let _: String = proxy
            .call("PollCommands", &(reconnect.to_string(),))
            .await
            .unwrap();
        assert!(!send("first", Some(2)).await);
        assert!(!send("first", None).await);
        assert!(send("first", Some(3)).await);
        for floor in [None, Some(2), Some(3)] {
            let mut stale = snapshot("first");
            stale.batch_floor = floor;
            assert!(
                proxy
                    .call::<_, _, String>(
                        "PollCommands",
                        &(serde_json::to_string(&stale).unwrap(),)
                    )
                    .await
                    .is_err()
            );
        }
        assert!(send("first", Some(3)).await);
        let mut next = snapshot("second");
        next.batch_floor = Some(0);
        poll(proxy.clone(), next).await;
        assert!(!send("second", None).await);
        assert!(!send("first", Some(4)).await);
        assert!(send("second", Some(1)).await);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|ev| matches!(
                    ev,
                    PlatformEvent::TrayAction {
                        action: aero_platform::TrayAction::ExitModeToMain,
                        ..
                    }
                ))
                .count(),
            4
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn lost_batch_reply_does_not_reconcile_a_drag_twice() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let (_backend, proxy) = start(&bus, Arc::new(move |ev| log.lock().unwrap().push(ev))).await;
        let first = poll(proxy.clone(), snapshot("first")).await;
        let push = async |seq: u64, batch: serde_json::Value| {
            let raw = json!({"bridge_id":"first", "daemon_epoch":first.daemon_epoch,
                "batch_seq":seq, "events":batch});
            proxy
                .call::<_, _, bool>("PushEventBatch", &(raw.to_string(),))
                .await
                .unwrap()
        };
        let rect = aero_platform::Rect::new(7, 8, 300, 200);
        let snapshot = json!({"type":"FullSnapshot", "monitors":[], "windows":[{
            "internal_id":"a", "pid":42, "resource_class":"konsole",
            "normal_window":true, "frame":rect
        }]});
        let begin = json!({"type":"UserDragStarted","internal_id":"a","gesture_id":1});
        let end =
            json!({"type":"UserDragEnded","internal_id":"a","gesture_id":1,"move_only":true,"final_rect":rect});
        let batch = json!([snapshot, begin, {"type":"TrayAction","action":"ExitModeToMain"}]);
        events.lock().unwrap().clear();
        assert!(push(1, batch.clone()).await);
        assert!(push(1, batch.clone()).await);
        assert!(push(2, json!([end])).await);
        {
            let log = events.lock().unwrap();
            assert!(
                matches!(log.as_slice(), [
                PlatformEvent::KWinFullRefresh { live_windows, .. },
                PlatformEvent::UserDragStarted { handle, .. },
                PlatformEvent::TrayAction { action: aero_platform::TrayAction::ExitModeToMain, .. },
                PlatformEvent::UserDragEnded { handle:drop_handle, final_rect, move_only:true, .. }
            ] if live_windows.len() == 1 && live_windows[0].handle == *handle
                && handle == drop_handle && *final_rect == rect),
                "{log:?}"
            );
        }
        assert!(!push(1, batch).await);
        let mut next = begin;
        next["gesture_id"] = json!(2);
        assert!(push(3, json!([next])).await);
        // A fresh snapshot cancels the gesture even if the window survives.
        assert!(push(4, json!([snapshot])).await);
        let mut late = end;
        late["gesture_id"] = json!(2);
        assert!(push(5, json!([late])).await);
        assert!(matches!(&events.lock().unwrap()[4..], [
            PlatformEvent::UserDragStarted { .. },
            PlatformEvent::KWinFullRefresh { live_windows, .. }
        ] if live_windows.len() == 1));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_a_fresh_same_script_floor_cancels_the_live_grab() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let (_backend, proxy) = start(&bus, Arc::new(move |ev| log.lock().unwrap().push(ev))).await;
        let rect = aero_platform::Rect::new(7, 8, 300, 200);
        let reconnect = async |floor: u64| {
            let req = json!({"bridge_id":"one", "batch_floor":floor, "monitors":[], "windows":[{
                "internal_id":"a", "pid":42, "resource_class":"konsole",
                "normal_window":true, "frame":rect
            }]});
            proxy
                .call::<_, _, String>("PollCommands", &(req.to_string(),))
                .await
        };
        let first: KWinPollResponse = serde_json::from_str(&reconnect(1).await.unwrap()).unwrap();
        let gesture = async |seq: u64, id: u64, kind: &str| {
            let raw = json!({"bridge_id":"one", "daemon_epoch":first.daemon_epoch, "batch_seq":seq,
                "events":[{"type":kind,"internal_id":"a","gesture_id":id,"final_rect":rect}]});
            proxy
                .call::<_, _, bool>("PushEventBatch", &(raw.to_string(),))
                .await
                .unwrap()
        };
        assert!(gesture(2, 1, "UserDragStarted").await);
        assert!(reconnect(2).await.is_err());
        assert!(gesture(3, 1, "UserDragEnded").await);
        assert!(gesture(4, 2, "UserDragStarted").await);
        // Sequence 5 is the abandoned end. The new snapshot must cancel
        // manipulation even if the window stays live and its end arrives late.
        reconnect(6).await.unwrap();
        assert!(!gesture(5, 2, "UserDragEnded").await);
        assert!(gesture(7, 2, "UserDragEnded").await);
        assert!(gesture(8, 3, "UserDragStarted").await);
        assert!(gesture(9, 3, "UserDragEnded").await);
        let log = events.lock().unwrap();
        assert!(
            matches!(log.as_slice(), [
            PlatformEvent::BridgeReconnected { live_windows: first, .. },
            PlatformEvent::UserDragStarted { handle: start, .. },
            PlatformEvent::UserDragEnded { handle: end, .. },
            PlatformEvent::UserDragStarted { handle: cancelled, .. },
            PlatformEvent::BridgeReconnected { live_windows: next, .. },
            PlatformEvent::UserDragStarted { handle: fresh, .. },
            PlatformEvent::UserDragEnded { handle: drop_handle, move_only: false, .. }
        ] if first.len() == 1 && next.len() == 1 && first[0].handle == *start
            && next[0].handle == *start && start == end && end == cancelled
            && cancelled == fresh && fresh == drop_handle),
            "{log:?}"
        );
    })
    .await
    .unwrap();
}

async fn unseen_ack(count: u64) {
    let bus = PrivateDbus::start().await;
    let (backend, proxy) = start(&bus, Arc::new(|_| {})).await;
    let iface = backend
        .dbus_conn
        .object_server()
        .interface::<_, KWinBridgeIface>(KWIN_BRIDGE_OBJECT_PATH)
        .await
        .unwrap();
    let gates = &iface.get().await.gates;
    let first = poll(proxy.clone(), snapshot("first")).await;
    for epoch in 1..=count {
        backend.request_full_refresh(epoch);
    }
    let mut req = KWinPollRequest {
        batch_floor: None,
        bridge_id: "first".into(),
        daemon_epoch: first.daemon_epoch,
        last_ack_seq: first.seq + count,
        monitors: None,
        windows: None,
    };
    // Even an exact guess at the queue head cannot acknowledge an unseen reply.
    let reply = tokio::select! {
        reply = poll(proxy.clone(), req.clone()) => reply,
        () = gates.parked.notified() => panic!("unseen commands were pruned before delivery"),
    };
    assert!(!reply.superseded);
    assert_eq!(reply.seq, first.seq + count);
    assert_eq!(reply.resync_required, count > 256);
    let expected: Vec<_> = (count.saturating_sub(256) + 1..=count)
        .map(|epoch| KWinCommand::RequestFullRefresh { epoch })
        .collect();
    assert_eq!(reply.commands, expected);

    // Lost reply: repeat the last valid ACK. Then acknowledge the replay.
    req.last_ack_seq = first.seq;
    assert_eq!(poll(proxy.clone(), req.clone()).await, reply);
    req.last_ack_seq = reply.seq;
    let waiting = tokio::spawn(poll(proxy.clone(), req.clone()));
    gates.parked.notified().await;
    backend.request_full_refresh(500);
    let delayed = waiting.await.unwrap();
    assert!(!delayed.resync_required);
    assert_eq!(
        delayed.commands,
        [KWinCommand::RequestFullRefresh { epoch: 500 }]
    );
    req.last_ack_seq = delayed.seq;
    backend.request_full_refresh(501);
    assert_eq!(
        poll(proxy.clone(), req.clone()).await.commands,
        [KWinCommand::RequestFullRefresh { epoch: 501 }]
    );

    let reconnect = poll(proxy.clone(), snapshot("first")).await;
    assert!(matches!(
        reconnect.commands.as_slice(),
        [KWinCommand::UpdateRuntimeConfig { .. }]
    ));
    backend.request_full_refresh(502);
    req.last_ack_seq = u64::MAX;
    let current = poll(proxy, req).await;
    assert_eq!(current.seq, reconnect.seq + 1);
    assert_eq!(
        current.commands,
        [KWinCommand::RequestFullRefresh { epoch: 502 }]
    );
}

#[tokio::test]
async fn unseen_ack_preserves_queued_refresh() {
    tokio::time::timeout(LIMIT, unseen_ack(1)).await.unwrap();
}

#[tokio::test]
async fn unseen_ack_preserves_overflow_resync_and_suffix() {
    tokio::time::timeout(LIMIT, unseen_ack(257)).await.unwrap();
}

#[tokio::test]
async fn future_ack_cannot_consume_commands_created_after_admission() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let (backend, proxy) = start(&bus, Arc::new(|_| {})).await;
        let iface = backend
            .dbus_conn
            .object_server()
            .interface::<_, KWinBridgeIface>(KWIN_BRIDGE_OBJECT_PATH)
            .await
            .unwrap();
        let gates = &iface.get().await.gates;
        let first = poll(proxy.clone(), snapshot("first")).await;
        let pending = tokio::spawn(poll(
            proxy,
            KWinPollRequest {
                batch_floor: None,
                bridge_id: "first".into(),
                daemon_epoch: first.daemon_epoch,
                last_ack_seq: first.seq + 1,
                monitors: None,
                windows: None,
            },
        ));
        gates.parked.notified().await;
        backend.request_full_refresh(73);
        let reply = pending.await.unwrap();
        assert!(matches!(
            reply.commands.as_slice(),
            [KWinCommand::RequestFullRefresh { epoch: 73 }]
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retired_awake_poll_cannot_prune_new_refresh() {
    tokio::time::timeout(LIMIT, replace_awake("second", true))
        .await
        .unwrap();
}

#[tokio::test]
async fn same_script_reconnect_supersedes_awake_poll() {
    tokio::time::timeout(LIMIT, replace_awake("first", false))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_waits_for_entire_event_batch_at_sink() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let entered = Arc::new(Notify::new());
        let signal = entered.clone();
        let (release, wait) = std_mpsc::sync_channel(1);
        let wait = Mutex::new(wait);
        let (backend, proxy) = start(
            &bus,
            Arc::new(move |ev| {
                let first = matches!(
                    ev,
                    PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::FocusApplied { focus_gen: 1, .. },
                        ..
                    }
                );
                if first {
                    signal.notify_one();
                    tokio::task::block_in_place(|| {
                        wait.lock().unwrap().recv_timeout(LIMIT).unwrap();
                    });
                }
                log.lock().unwrap().push(ev);
            }),
        )
        .await;
        let iface = backend
            .dbus_conn
            .object_server()
            .interface::<_, KWinBridgeIface>(KWIN_BRIDGE_OBJECT_PATH)
            .await
            .unwrap();
        let gates = &iface.get().await.gates;
        let first = poll(proxy.clone(), snapshot("first")).await;
        let batch = KWinEventBatchRequest {
            batch_seq: None,
            bridge_id: "first".into(),
            daemon_epoch: first.daemon_epoch,
            events: (1..=2)
                .map(|focus_gen| KWinBridgeEvent::FocusApplied {
                    focus_gen,
                    internal_id: None,
                })
                .collect(),
        };
        let client = proxy.clone();
        let push = tokio::spawn(async move {
            client
                .call::<_, _, bool>("PushEventBatch", &(serde_json::to_string(&batch).unwrap(),))
                .await
                .unwrap()
        });
        entered.notified().await;
        let replacement = tokio::spawn(poll(proxy, snapshot("second")));
        gates.contended.notified().await;
        release.send(()).unwrap();
        assert!(push.await.unwrap());
        assert!(!replacement.await.unwrap().superseded);
        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [
                PlatformEvent::BridgeReconnected { .. },
                PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied { focus_gen: 1, .. },
                    ..
                },
                PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied { focus_gen: 2, .. },
                    ..
                },
                PlatformEvent::BridgeReconnected { .. },
            ]
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_modal_ack_cannot_replace_main_on_reconnect() {
    check_modal_reconnect(true).await;
}

#[tokio::test]
async fn modal_reconnect_exits_a_lost_popup_grab() {
    check_modal_reconnect(false).await;
}

async fn check_modal_reconnect(supersede: bool) {
    use aero_platform::PhysicalKey;
    let bus = PrivateDbus::start().await;
    let state = Arc::new(Mutex::new(kga::MockKgaState::default()));
    let _registrar = kga::serve_kglobalaccel(&bus, state.clone()).await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    let (backend, proxy) = start(&bus, Arc::new(move |ev| log.lock().unwrap().push(ev))).await;
    let first = poll(proxy.clone(), snapshot("first")).await;
    let mut service = shortcut("service", 1, "f", PhysicalKey::F);
    let binding = &mut Arc::make_mut(&mut service).bindings[0];
    binding.modifiers = aero_platform::KeyModifiers::empty();
    binding.raw_notation = "f".into();
    backend.set_active_bindings_async(CommandToken(2), "service", service);
    let offered = poll(
        proxy.clone(),
        KWinPollRequest {
            bridge_id: "first".into(),
            daemon_epoch: first.daemon_epoch,
            last_ack_seq: first.seq,
            monitors: None,
            windows: None,
            batch_floor: None,
        },
    )
    .await;
    assert!(matches!(
        offered.commands.as_slice(),
        [KWinCommand::EnterModalOverlay { token: 2, .. }]
    ));
    if supersede {
        backend.set_active_bindings_async(
            CommandToken(3),
            "main",
            shortcut("main", 1, "h", PhysicalKey::H),
        );
    }
    let ack = json!({"bridge_id":"first","daemon_epoch":first.daemon_epoch,
        "events":[{"type":"ModalAck","token":2,"ok":true},
                  {"type":"HotkeyTriggered","binding_id":1}]});
    assert!(
        proxy
            .call::<_, _, bool>("PushEventBatch", &(ack.to_string(),))
            .await
            .unwrap()
    );
    let replay = poll(proxy, snapshot("next")).await;
    assert!(
        !replay
            .commands
            .iter()
            .any(|cmd| matches!(cmd, KWinCommand::EnterModalOverlay { .. }))
    );
    let log = events.lock().unwrap();
    let presses = log
        .iter()
        .filter(|ev| matches!(ev, PlatformEvent::KdeModalHotkeyPressed { .. }))
        .count();
    assert_eq!(presses, usize::from(!supersede));
    if !supersede {
        assert!(log.windows(2).any(|pair| matches!(pair, [
            PlatformEvent::RpcResult { token: CommandToken(2), result: Ok(_), .. },
            PlatformEvent::KdeModalHotkeyPressed { binding_id: 1, registration: CommandToken(2), mode, .. }
        ] if mode == "service")));
    }
    assert!(
        !log.iter()
            .any(|ev| matches!(ev, PlatformEvent::HotkeyTriggered { .. })),
        "A popup ordinal cannot safely run against the currently active mode"
    );
    assert_eq!(
        log.iter()
            .filter(|ev| matches!(
                ev,
                PlatformEvent::TrayAction {
                    action: aero_platform::TrayAction::ExitModeToMain,
                    ..
                }
            ))
            .count(),
        usize::from(!supersede)
    );
    assert!(log.iter().any(|ev| matches!(ev, PlatformEvent::RpcResult {
        token: CommandToken(2), result, ..
    } if result.is_err() == supersede)));
}
