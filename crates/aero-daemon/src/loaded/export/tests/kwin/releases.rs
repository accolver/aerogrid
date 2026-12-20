use super::*;
use crate::brain::PendingCoordinatorOp;
use crate::coordinator::ShowReceipt;

async fn staged() -> (
    Owner,
    Arc<PlanCoordinator>,
    Arc<FaultWalWriter>,
    Vec<ShowReceipt>,
) {
    let writer = Arc::new(FaultWalWriter::new());
    let (owner, mut cfg, _, _) = fixture_with_witness(writer.clone());
    let backend = Arc::new(MockPlatformBackend::new(
        cfg.profile.default_capabilities() | aero_platform::BackendCapabilities::KWIN_SHOW_RECEIPTS,
    ));
    let mut coord = PlanCoordinator::new(
        backend.clone(),
        writer.clone(),
        crate::PlanCoordinatorConfig::default(),
    );
    coord.loaded = Some(owner.store.clone());
    let coord = Arc::new(coord);
    let clock = SimClock::new(0);
    cfg.monitors[0].rect = Rect::new(0, 0, 8016, 800);
    cfg.monitors[0].work_area = cfg.monitors[0].rect;
    let monitors = cfg.monitors.clone();
    let mut brain = DaemonBrain::new(
        cfg,
        backend,
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    brain.push_platform_event(PlatformEvent::BridgeReconnected {
        gnome: None,
        minimize_ownership_known: true,
        monitors,
        live_windows: (1..=50).rev().map(window).collect(),
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    drain_plans(&mut brain, &coord).await;
    let mut hide_gen = 0;
    let mut shows = Vec::new();
    for (id, target) in [(1, "1"), (2, "2"), (3, "1")] {
        brain.submit_ipc_request(id, request(target), false, clock.advance_ms(1));
        brain.drain_all(clock.now());
        for packet in brain.take_pending_async_plans() {
            if target == "2" {
                assert_eq!(packet.plan.hides.len(), 50);
                hide_gen = packet.plan.hides[0].tx_gen;
            } else {
                shows = packet.plan.show_and_move.clone();
            }
            assert!(coord.clone().execute_packet_async(packet).await.is_empty());
        }
    }
    assert_eq!(shows.len(), 50);
    assert_eq!(coord.current_recovery_entries().len(), 50);
    for show in shows {
        brain.push_platform_event(PlatformEvent::KWinRestored {
            handle: show.handle,
            tx_gen: show.tx_gen,
            hide_gen,
        });
    }
    brain.drain_all(clock.now());
    let receipts: Vec<_> = brain
        .take_pending_coordinator_ops()
        .into_iter()
        .filter_map(|op| {
            if let PendingCoordinatorOp::ConfirmShow(receipt) = op {
                Some(receipt)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(receipts.len(), 50);
    assert!(!owner.store.is_invalid());
    (owner, coord, writer, receipts)
}

#[test]
fn full_fifo_prefix_and_last_publication_races() -> Result<(), &'static str> {
    for scenario in [
        "complete",
        "duplicate",
        "foreign",
        "gap",
        "wrong hide",
        "freeze",
    ] {
        let (store, _) = Store::with_probes(false, Some(Arc::new(KdeServiceWitness::new())));
        let releases = store.releases.as_ref().ok_or("releases")?;
        releases.snapshot(&(1..=50).map(window).collect::<Vec<_>>());
        for i in 0..202_u64 {
            let hide = 2 + 51 * i;
            let plan = aero_platform::DesiredLayoutPlan {
                plan_id: 2 * i + 1,
                wal_seq: hide,
                ..Default::default()
            };
            let attempt = store.reserve(&plan).ok_or("attempt")?;
            attempt.complete("ok", Some(1));
            attempt.verdict("ack");
            attempt.admit(true, true, true, None);
            for n in 1..=50 {
                let last = i == 201 && n == 50;
                let handle = match (last, scenario) {
                    (true, "duplicate") => 1,
                    (true, "foreign") => 51,
                    _ => n,
                };
                let seq = hide + n + u64::from(last && scenario == "gap");
                let release = store
                    .begin_release(PlatformWindowHandle(handle), seq, true)
                    .ok_or("release")?;
                if last && scenario == "freeze" {
                    assert!(!releases.freeze());
                }
                release.finish(hide + u64::from(last && scenario == "wrong hide"), true);
            }
        }
        let success = scenario == "complete";
        assert_eq!(releases.freeze(), success, "{scenario}");
        assert_eq!(store.is_invalid(), !success);
        assert!((0..201).all(|i| releases.count(i) == 50));
        assert_eq!(releases.count(201), if success { 50 } else { 49 });
    }
    Ok(())
}

#[tokio::test]
async fn verified_publications_only_and_failed_prune_cannot_be_repaired() {
    for fail in [false, true] {
        let (owner, coord, writer, receipts) = staged().await;
        for (i, receipt) in receipts.into_iter().enumerate() {
            assert_eq!(receipt.wal_seq, 3 + i as u64);
            if fail && i == 49 {
                writer.fail_next_prunes(1, "rename failed");
                coord.confirm_show(receipt.clone());
                assert_eq!(coord.current_recovery_entries().len(), 1);
                assert!(owner.store.is_invalid());
            }
            coord.confirm_show(receipt);
        }
        assert!(coord.current_recovery_entries().is_empty());
        assert_eq!(writer.recorded_prunes().len(), 50);
        assert_eq!(writer.recorded_writes().len(), 1);
        assert_eq!(owner.store.is_invalid(), fail);
        let data = owner.snapshot(true);
        assert_eq!(
            data["attempts"][0]["release_prunes"],
            if fail { 49 } else { 50 }
        );
    }
}

#[tokio::test]
async fn stale_receipt_does_not_publish_and_freeze_excludes_late_completion() {
    let (owner, coord, writer, receipts) = staged().await;
    let mut stale = receipts[0].clone();
    stale.tx_gen += 1;
    coord.confirm_show(stale);
    assert!(writer.recorded_prunes().is_empty());
    assert_eq!(coord.current_recovery_entries().len(), 50);
    assert!(
        !owner
            .store
            .releases
            .as_ref()
            .unwrap_or_else(|| panic!("witness"))
            .freeze()
    );
    coord.confirm_show(receipts[0].clone());
    assert_eq!(writer.recorded_prunes().len(), 1);
    assert_eq!(owner.snapshot(true)["attempts"][0]["release_prunes"], 0);
}
