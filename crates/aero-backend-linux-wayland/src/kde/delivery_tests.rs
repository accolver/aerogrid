//! Force interleavings inside the real zbus methods on a separate bus per test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::support::PrivateDbus;
use super::*;
use crate::protocol::{KWinEventBatchRequest, KWinPollRequest};

#[derive(Default)]
pub(super) struct Gates {
    pub(super) pause: AtomicBool,
    pub(super) parked: Notify,
    pub(super) awake: Notify,
    pub(super) resume: Notify,
    pub(super) contended: Notify,
}

async fn start(bus: &PrivateDbus, sink: WaylandEventSink) -> (Arc<KdeBackend>, Proxy<'static>) {
    let client = bus.connect().await;
    client.request_name(KDE_KWIN_BUS_NAME).await.unwrap();
    let mut cfg = KdeBackendConfig::new(CompiledKeymap::default());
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
