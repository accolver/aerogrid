use super::*;

fn initial() -> KWinPollRequest {
    let mut req = snapshot("script");
    req.windows = Some(
        serde_json::from_value(json!([{
            "internal_id":"a", "pid":42, "resource_class":"konsole", "normal_window":true,
            "frame":Rect::new(0, 0, 800, 600)
        }]))
        .unwrap(),
    );
    req
}

fn next(first: &KWinPollResponse) -> KWinPollRequest {
    KWinPollRequest {
        windows: None,
        monitors: None,
        daemon_epoch: first.daemon_epoch,
        last_ack_seq: first.seq,
        ..snapshot("script")
    }
}

async fn push(proxy: &Proxy<'_>, epoch: u64, seq: u64, events: serde_json::Value) -> bool {
    let raw = json!({"bridge_id":"script","daemon_epoch":epoch,"batch_seq":seq,"events":events});
    proxy
        .call("PushEventBatch", &(raw.to_string(),))
        .await
        .unwrap()
}

fn op() -> WindowHideOp {
    hide_op(PlatformWindowHandle(1), Rect::new(0, 0, 800, 600))
}

#[tokio::test]
async fn partial_and_coalesced_hides_retain_exact_insertion_and_offer_identity() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let trace = Arc::new(KwinWalTrace::default());
        let (backend, proxy) =
            start_with_origin(&bus, Arc::new(|_| {}), None, Some(trace.clone())).await;
        let first = poll(proxy.clone(), initial()).await;
        let mut ops = vec![op(); 10];
        for (i, hide) in ops.iter_mut().enumerate() {
            hide.handle = PlatformWindowHandle(i as u64 + 1);
        }
        let a = trace.begin(1, trace.epoch(), Instant::now(), &ops);
        backend.dispatch_hide_and_focus(1, ops, None);
        let next_op = WindowHideOp { tx_gen: 6, ..op() };
        let b = trace.begin(
            2,
            trace.epoch(),
            Instant::now(),
            std::slice::from_ref(&next_op),
        );
        backend.dispatch_hide_and_focus(2, vec![next_op], None);
        let offered = poll(proxy.clone(), next(&first)).await;
        assert_eq!(offered.commands.len(), 2);
        let old = delivery_json(&a);
        let new = delivery_json(&b);
        assert_eq!(old["total"], 10);
        assert_eq!(old["translated"], 1);
        let targets = old["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 8);
        assert_eq!(targets[0]["inserted"], true);
        assert!(targets[1..].iter().all(|t| t["inserted"] == false));
        assert_eq!(old["seq"], offered.seq - 1);
        assert_eq!(new["seq"], offered.seq);
        assert!(old["poll"].is_u64());
        assert_eq!(old["poll"], new["poll"]);
        assert!(old["ack_us"].is_null());
        backend.request_full_refresh(1);
        poll(proxy.clone(), next(&offered)).await;
        assert!(delivery_json(&a)["ack_us"].is_u64());
        assert!(
            push(
                &proxy,
                first.daemon_epoch,
                1,
                json!([
                    {"type":"WindowHidden","internal_id":"a","tx_gen":5}
                ])
            )
            .await
        );
        assert_eq!(delivery_json(&a)["targets"][0]["receipt"], "hidden");
        assert!(delivery_json(&b)["targets"][0]["receipt"].is_null());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn duplicate_generations_and_destroyed_identities_fail_closed() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let trace = Arc::new(KwinWalTrace::default());
        let (backend, proxy) =
            start_with_origin(&bus, Arc::new(|_| {}), None, Some(trace.clone())).await;
        let first = poll(proxy.clone(), initial()).await;
        let mut deliveries = Vec::new();
        for plan in 1..=2 {
            deliveries.push(trace.begin(plan, trace.epoch(), Instant::now(), &[op()]));
            backend.dispatch_hide_and_focus(plan, vec![op()], None);
        }
        poll(proxy.clone(), next(&first)).await;
        assert!(
            push(
                &proxy,
                first.daemon_epoch,
                1,
                json!([
                    {"type":"WindowHidden","internal_id":"a","tx_gen":5},
                    {"type":"WindowDestroyed","internal_id":"a"}
                ])
            )
            .await
        );
        for delivery in deliveries {
            let data = delivery_json(&delivery);
            assert_eq!(data["targets"][0]["receipt"], "ambiguous");
            assert!(data["targets"][0]["retired_us"].is_u64());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reconnect_never_acknowledges_or_rebinds_old_packets() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let trace = Arc::new(KwinWalTrace::default());
        let (backend, proxy) =
            start_with_origin(&bus, Arc::new(|_| {}), None, Some(trace.clone())).await;
        let first = poll(proxy.clone(), initial()).await;
        let epoch = trace.epoch();
        assert_eq!(epoch, 1);
        let old = trace.begin(1, epoch, Instant::now(), &[op()]);
        backend.dispatch_hide_and_focus(1, vec![op()], None);
        let mut guessed = next(&first);
        guessed.last_ack_seq = u64::MAX;
        poll(proxy.clone(), guessed).await;
        assert!(delivery_json(&old)["offered_us"].is_u64());
        assert!(delivery_json(&old)["ack_us"].is_null());
        poll(proxy.clone(), next(&first)).await;
        assert_eq!(delivery_json(&old)["replays"], 1);
        let replacement = poll(proxy.clone(), initial()).await;
        assert_eq!(trace.epoch(), 2);
        let late = trace.begin(2, epoch, Instant::now(), &[op()]);
        backend.dispatch_hide_and_focus(2, vec![op()], None);
        let sent = poll(proxy.clone(), next(&replacement)).await;
        backend.request_full_refresh(42);
        poll(proxy.clone(), next(&sent)).await;
        assert!(
            push(
                &proxy,
                first.daemon_epoch,
                1,
                json!([
                    {"type":"WindowHidden","internal_id":"a","tx_gen":5}
                ])
            )
            .await
        );
        let late = delivery_json(&late);
        assert_eq!(late["dispatch_epoch"], 2);
        assert_eq!(late["epoch"], 1);
        assert_eq!(late["targets"][0]["inserted"], true);
        assert_eq!(late["seq"], sent.seq);
        assert!(late["offered_us"].is_null());
        for data in [late, delivery_json(&old)] {
            assert!(data["ack_us"].is_null());
            assert!(data["targets"][0]["receipt"].is_null());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_accepted_post_offer_batches_supply_historical_receipts() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let trace = Arc::new(KwinWalTrace::default());
        let (backend, proxy) =
            start_with_origin(&bus, Arc::new(|_| {}), None, Some(trace.clone())).await;
        let first = poll(proxy.clone(), initial()).await;
        let epoch = first.daemon_epoch;
        let old = trace.begin(1, trace.epoch(), Instant::now(), &[op()]);
        backend.dispatch_hide_and_focus(1, vec![op()], None);
        let gone = json!({"type":"WindowGone","internal_id":"a","tx_gen":5});
        assert!(push(&proxy, epoch, 2, json!([gone])).await);
        let sent = poll(proxy.clone(), next(&first)).await;
        assert!(!push(&proxy, epoch, 1, json!([gone])).await);
        assert!(push(&proxy, epoch, 2, json!([gone])).await);
        assert!(delivery_json(&old)["targets"][0]["receipt"].is_null());
        let newer = WindowHideOp { tx_gen: 6, ..op() };
        let current = trace.begin(
            2,
            trace.epoch(),
            Instant::now(),
            std::slice::from_ref(&newer),
        );
        backend.dispatch_hide_and_focus(2, vec![newer], None);
        poll(proxy.clone(), next(&sent)).await;
        let resync = json!({"type":"FullSnapshot","monitors":[],"windows":initial().windows});
        assert!(push(&proxy, epoch, 3, json!([resync, gone])).await);
        assert_eq!(trace.epoch(), 1);
        let old = delivery_json(&old);
        assert_eq!(old["targets"][0]["receipt"], "gone");
        assert_eq!(old["targets"][0]["batch"], 3);
        assert!(old["targets"][0]["superseded_us"].is_u64());
        assert!(
            push(
                &proxy,
                epoch,
                4,
                json!([
                    {"type":"FullSnapshot","monitors":[],"windows":[]}, resync,
                    {"type":"WindowHidden","internal_id":"a","tx_gen":6}
                ])
            )
            .await
        );
        let current = delivery_json(&current);
        assert!(current["targets"][0]["retired_us"].is_u64());
        assert!(current["targets"][0]["receipt"].is_null());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn filtered_hides_and_evicted_unseen_sequences_have_no_offer_or_ack() {
    tokio::time::timeout(LIMIT, async {
        let bus = PrivateDbus::start().await;
        let trace = Arc::new(KwinWalTrace::default());
        let (backend, proxy) =
            start_with_origin(&bus, Arc::new(|_| {}), None, Some(trace.clone())).await;
        let first = poll(proxy.clone(), initial()).await;
        let missing = WindowHideOp {
            handle: PlatformWindowHandle(99),
            ..op()
        };
        let filtered = trace.begin(
            1,
            trace.epoch(),
            Instant::now(),
            std::slice::from_ref(&missing),
        );
        let focus = Some(FocusOp {
            target: None,
            focus_gen: 1,
            raise: true,
        });
        backend.dispatch_hide_and_focus(1, vec![], focus);
        assert!(delivery_json(&filtered)["dispatch_epoch"].is_null());
        backend.dispatch_hide_and_focus(1, vec![missing], focus);
        let filtered = delivery_json(&filtered);
        assert_eq!(filtered["translated"], 0);
        assert!(filtered["seq"].is_null());
        assert!(filtered["queued_us"].is_null());
        assert_eq!(filtered["targets"][0]["inserted"], false);
        let unseen = trace.begin(2, trace.epoch(), Instant::now(), &[op()]);
        backend.dispatch_hide_and_focus(2, vec![op()], None);
        for _ in 0..MAX_KWIN_PENDING_CMDS {
            backend.request_full_refresh(42);
        }
        let suffix = poll(proxy.clone(), next(&first)).await;
        assert!(suffix.resync_required);
        backend.request_full_refresh(43);
        poll(proxy, next(&suffix)).await;
        let unseen = delivery_json(&unseen);
        assert!(unseen["evicted_us"].is_u64());
        assert!(unseen["offered_us"].is_null());
        assert!(unseen["ack_us"].is_null());
    })
    .await
    .unwrap();
}
