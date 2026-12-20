#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

//! Shutdown requires an explicit reply from the current `KWin` bridge (#163).

use std::sync::Arc;
use std::time::Duration;

use aero_backend_linux_wayland::detect::KDE_KWIN_BUS_NAME;
use aero_backend_linux_wayland::kde::{
    KWIN_BRIDGE_BUS_NAME, KWIN_BRIDGE_OBJECT_PATH, KdeBackend, KdeBackendConfig,
};
use aero_backend_linux_wayland::protocol::{KWinCommand, KWinPollResponse};
use aero_platform::{
    CompiledKeymap, HideMethod, PlatformBackend, PlatformWindowHandle, RecoveryEntry, Rect,
    RestoreSummary,
};
use serde_json::{Value, json};
use zbus::Proxy;

mod support;
use support::PrivateDbus;

async fn poll(proxy: &Proxy<'_>, request: Value) -> KWinPollResponse {
    let response: String = proxy
        .call("PollCommands", &(request.to_string(),))
        .await
        .unwrap();
    serde_json::from_str(&response).unwrap()
}

// Both callers bound the entire exchange. An empty heartbeat may arrive
// before the blocking worker has queued RestoreAll; never ACK ahead of it.
async fn await_restore(proxy: &Proxy<'_>, request: Value) -> KWinPollResponse {
    loop {
        let response = poll(proxy, request.clone()).await;
        assert!(!response.resync_required, "unexpected resync: {response:?}");
        if !response.commands.is_empty() {
            return response;
        }
    }
}

fn token(response: &KWinPollResponse) -> u64 {
    let [KWinCommand::RestoreAll { token }] = response.commands.as_slice() else {
        panic!("expected RestoreAll: {response:?}");
    };
    *token
}

async fn session(bus: &PrivateDbus) -> (Arc<KdeBackend>, zbus::Connection) {
    let client = bus.connect().await;
    client.request_name(KDE_KWIN_BUS_NAME).await.unwrap();
    let mut cfg = KdeBackendConfig::new(CompiledKeymap::default());
    cfg.include_system_lock_bus = false;
    let backend = KdeBackend::start_with_heartbeat(
        cfg,
        bus.connect().await,
        Arc::new(|_| {}),
        Duration::from_millis(250),
    )
    .await
    .unwrap();
    (backend, client)
}

#[tokio::test]
async fn kwin_resnapshot_releases_discarded_restore_before_deadline() {
    let bus = PrivateDbus::start().await;
    let (backend, client) = session(&bus).await;
    let proxy = Proxy::new(
        &client,
        KWIN_BRIDGE_BUS_NAME,
        KWIN_BRIDGE_OBJECT_PATH,
        KWIN_BRIDGE_BUS_NAME,
    )
    .await
    .unwrap();
    let snapshot = json!({"bridge_id":"same","monitors":[],"windows":[]});
    let initial = poll(&proxy, snapshot.clone()).await;
    let worker = backend.clone();
    let pending = tokio::task::spawn_blocking(move || {
        worker.restore_all_windows_blocking(&[], Duration::from_secs(5))
    });
    let request = json!({"bridge_id":"same","daemon_epoch":initial.daemon_epoch,
                         "last_ack_seq":initial.seq});
    tokio::time::timeout(Duration::from_secs(2), async {
        let _token = token(&await_restore(&proxy, request).await);
        let reconnect = poll(&proxy, snapshot).await;
        assert!(
            reconnect.commands.iter().any(|cmd| matches!(
                cmd,
                KWinCommand::UpdateRuntimeConfig {
                    wm_active: false,
                    ..
                }
            )),
            "shutdown replay re-enabled the window manager"
        );
        let result = pending.await.unwrap();
        assert_eq!((result.restored, result.failed), (0, 1));
    })
    .await
    .unwrap();
    backend.shutdown();
}

#[tokio::test]
async fn kwin_restore_requires_current_confirmation_even_without_entries() {
    let bus = PrivateDbus::start().await;
    let (backend, client) = session(&bus).await;
    let proxy = Proxy::new(
        &client,
        KWIN_BRIDGE_BUS_NAME,
        KWIN_BRIDGE_OBJECT_PATH,
        KWIN_BRIDGE_BUS_NAME,
    )
    .await
    .unwrap();
    let snapshot = |id| json!({"bridge_id":id,"monitors":[],"windows":[]});
    let initial = poll(&proxy, snapshot("first")).await;
    let next =
        |id, seq| json!({"bridge_id":id,"daemon_epoch":initial.daemon_epoch,"last_ack_seq":seq});
    let restore = |entries: Vec<RecoveryEntry>, timeout| {
        let backend = backend.clone();
        tokio::task::spawn_blocking(move || backend.restore_all_windows_blocking(&entries, timeout))
    };
    let reply = async |id: &str, token| {
        let batch = json!({"bridge_id":id,"daemon_epoch":initial.daemon_epoch,
            "events":[{"type":"RestoreSummary","token":token,"restored":0,"failed":0}]});
        assert!(
            proxy
                .call::<_, _, bool>("PushEventBatch", &(batch.to_string(),))
                .await
                .unwrap()
        );
    };

    // No responder until the deadline has deterministically expired. A replacement
    // snapshot must disconnect a live waiter well before its own deadline.
    tokio::time::timeout(Duration::from_secs(5), async {
        let expired = restore(vec![], Duration::ZERO).await.unwrap();
        let old = await_restore(&proxy, next("first", initial.seq)).await;
        assert_eq!((expired.restored, expired.failed), (0, 1));

        let deadline = Duration::from_secs(10);
        let pending = restore(vec![], deadline);
        let current = await_restore(&proxy, next("first", old.seq)).await;
        assert_ne!(token(&old), token(&current));
        reply("first", token(&old)).await;
        let replacement = poll(&proxy, snapshot("second")).await;
        assert!(
            replacement.commands.iter().any(|cmd| matches!(
                cmd,
                KWinCommand::UpdateRuntimeConfig {
                    wm_active: false,
                    ..
                }
            )),
            "shutdown replay re-enabled the window manager"
        );
        let disconnected = pending.await.unwrap();
        assert_eq!((disconnected.restored, disconnected.failed), (0, 1));

        let pending = restore(vec![], deadline);
        let fresh = await_restore(&proxy, next("second", replacement.seq)).await;
        reply("second", token(&fresh)).await;
        assert_eq!(pending.await.unwrap(), RestoreSummary::default());

        let entries = (1..=2)
            .map(|id| RecoveryEntry {
                handle: PlatformWindowHandle(id),
                pid: 123,
                process_start_time: 1,
                restore_rect: Rect::new(0, 0, 800, 600),
                parked_corner_pos: None,
                parked_size: None,
                hide_method: HideMethod::WaylandMinimize,
                taskbar_removed: false,
            })
            .collect();
        let failed = restore(entries, Duration::ZERO).await.unwrap();
        assert_eq!((failed.restored, failed.failed), (0, 2));
    })
    .await
    .unwrap();
    backend.shutdown();
}
