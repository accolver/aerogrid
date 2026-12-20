use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;

use super::super::LoadedProbe;
use super::*;
use crate::loaded::KdeServiceWitness;

mod releases;

#[test]
fn wal_trace_closes_before_tray_binding_handoff() -> Result<(), Box<dyn std::error::Error>> {
    let writer = Arc::new(FaultWalWriter::new());
    let (_, cfg, inner, _) = linux_fixture(
        TargetProfile::LinuxKde,
        GNOME_CHORD_BINDINGS,
        writer.clone(),
    );
    let hooked = HookedGnomeBackend::new(inner);
    let coord = Arc::new(
        PlanCoordinator::new(
            hooked.clone(),
            writer,
            crate::PlanCoordinatorConfig::default(),
        )
        .with_kwin_wal_timings(Arc::default()),
    );
    let clock = SimClock::new(0);
    let mut brain = DaemonBrain::new(
        cfg,
        hooked.clone(),
        coord.clone(),
        SubscriberHub::new(),
        clock.now(),
    );
    let enabled = || {
        coord
            .kwin_debug_enabled()
            .is_some_and(|v| v.load(std::sync::atomic::Ordering::Acquire))
    };
    assert!(enabled());
    let c = coord.clone();
    *hooked.before_bindings.lock().map_err(|_| "hook")? = Some(Box::new(move || {
        assert!(
            !c.kwin_debug_enabled()
                .is_some_and(|v| v.load(std::sync::atomic::Ordering::Acquire))
        );
    }));
    brain.push_platform_event(PlatformEvent::TrayAction {
        action: aero_platform::TrayAction::ToggleEnable,
        at: clock.advance_ms(1),
    });
    brain.drain_all(clock.now());
    assert!(hooked.before_bindings.lock().map_err(|_| "hook")?.is_none());
    assert!(!enabled());
    Ok(())
}

// Reuse the external dispatch hook, but never attach a loaded scoring probe.
#[tokio::test]
async fn wal_trace_distinguishes_lost_currency_on_return_from_focus_only_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    for blocked in [false, true] {
        let writer = Arc::new(FaultWalWriter::new());
        let (_, cfg, inner, _) = linux_fixture(
            TargetProfile::LinuxKde,
            GNOME_CHORD_BINDINGS,
            writer.clone(),
        );
        let hooked = HookedGnomeBackend::new(inner);
        let coord = Arc::new(
            PlanCoordinator::new(
                hooked.clone(),
                writer.clone(),
                crate::PlanCoordinatorConfig::default(),
            )
            .with_kwin_wal_timings(Arc::default()),
        );
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(
            cfg,
            hooked.clone(),
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        brain.push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: None,
            minimize_ownership_known: true,
            monitors,
            live_windows: vec![window(10)],
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        drain_plans(&mut brain, &coord).await;
        brain.submit_ipc_request(1, request("2"), false, clock.advance_ms(1));
        brain.drain_all(clock.now());
        let mut packet = brain
            .take_pending_async_plans()
            .pop()
            .ok_or("missing hide")?;
        let id = packet.plan.plan_id;
        let generation = packet.plan.hides[0].tx_gen;
        coord.remap_handle_sync(
            id,
            PlatformWindowHandle(10),
            PlatformWindowHandle(20),
            1,
            vec![],
            0,
        );
        if blocked {
            writer.fail_next_writes(1, "disk");
            packet.plan.focus = Some(aero_platform::FocusOp {
                target: None,
                focus_gen: 7,
                raise: true,
            });
        }
        let c = coord.clone();
        hooked.after_next_hide_admit(move || {
            let raw = c.kwin_wal_timings().unwrap_or_default();
            let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
            let attempt = &snapshot["attempts"][0];
            assert_eq!(attempt["dispatch_us"].is_u64(), !blocked);
            assert!(attempt["dispatch_return_us"].is_null());
            c.mark_latest_plan_id(id + 1);
        });
        let outcomes = coord.clone().execute_packet_async(packet).await;
        assert_eq!(
            matches!(outcomes.as_slice(), [ApplyOutcome::WalFailed { .. }]),
            blocked
        );
        let data: serde_json::Value =
            serde_json::from_str(&coord.kwin_wal_timings().ok_or("trace")?)?;
        let a = &data["attempts"][0];
        assert_eq!(a["delivery"]["targets"][0]["handle"], 20);
        assert_eq!(a["delivery"]["targets"][0]["tx_gen"], generation);
        assert_eq!(a["current"], true);
        assert_eq!(a["authorized"], !blocked);
        assert_eq!(a["verdict"], if blocked { "write_error" } else { "ack" });
        assert_eq!(
            a["current_on_return"].as_bool(),
            (!blocked).then_some(false)
        );
        assert_eq!(hooked.inner.is_hidden(PlatformWindowHandle(20)), !blocked);
        assert!(!hooked.inner.is_hidden(PlatformWindowHandle(10)));
    }
    Ok(())
}

#[tokio::test]
async fn service_requires_fresh_private_kde_opt_in_and_uses_backend_origin()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("loaded.json");
    let select = |profile, flag: &str| {
        LoadedProbe::select(profile, path.clone(), None, Some(OsStr::new(flag)))
    };
    let kde = TargetProfile::LinuxKde;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))?;
    assert!(select(kde, "1").is_none());
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    for (profile, flag) in [
        (kde, "true"),
        (kde, "0"),
        (TargetProfile::LinuxGnome, "1"),
        (TargetProfile::LinuxX11, "1"),
    ] {
        assert!(
            select(profile, flag)
                .ok_or("missing v1")?
                .kwin_witness()
                .is_none()
        );
    }
    let selected = select(kde, "1").ok_or("missing v2")?;
    let witness = selected.kwin_witness().ok_or("missing witness")?;
    let writer = Arc::new(FaultWalWriter::new());
    let (_, cfg, backend, _) = linux_fixture(kde, GNOME_CHORD_BINDINGS, writer.clone());
    let mut coord = PlanCoordinator::new(
        backend.clone(),
        writer,
        crate::PlanCoordinatorConfig::default(),
    );
    let export = selected.attach(&mut coord);
    let store = coord.loaded.clone().ok_or("missing store")?;
    assert!(
        store
            .kwin
            .as_ref()
            .is_some_and(|w| Arc::ptr_eq(w, &witness))
    );
    assert_eq!(store.dispatches.len(), DISPATCHES);
    let start = Instant::now();
    let handle = DaemonHandle::spawn_with_clock_origin_and_options(
        cfg,
        backend,
        Arc::new(coord),
        SubscriberHub::new(),
        start,
        true,
    );
    assert_eq!(store.wayland_origin.get(), Some(&start));
    handle.stop_actor_without_restore().await;
    export(true);
    let data: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(data["handoff"], true);
    assert_eq!(data["invalid"], true);
    assert_eq!(data["snapshots"], 0);
    assert_ne!(data["continuity_faults"], 0);
    assert!(select(kde, "1").is_none());
    Ok(())
}

fn fixture_with_witness(
    writer: Arc<FaultWalWriter>,
) -> (
    Owner,
    BrainConfig,
    Arc<HookedGnomeBackend>,
    Arc<PlanCoordinator>,
) {
    let (_, cfg, inner, _) = linux_fixture(
        TargetProfile::LinuxKde,
        GNOME_CHORD_BINDINGS,
        writer.clone(),
    );
    let hooked = HookedGnomeBackend::new(inner);
    let (store, receiver) = Store::with_probes(false, Some(Arc::new(KdeServiceWitness::new())));
    assert!(store.wayland_origin.set(Instant::now()).is_ok());
    let mut coord = PlanCoordinator::new(
        hooked.clone(),
        writer,
        crate::PlanCoordinatorConfig::default(),
    );
    coord.loaded = Some(store.clone());
    let coord = Arc::new(coord);
    let owner = Owner {
        store,
        receiver,
        backend: "kde",
    };
    (owner, cfg, hooked, coord)
}

#[test]
fn pending_or_repeated_kde_snapshot_is_sticky_at_actor_handoff() {
    for repeat in [false, true] {
        let (owner, cfg, hooked, coord) = fixture_with_witness(Arc::new(FaultWalWriter::new()));
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(cfg, hooked, coord, SubscriberHub::new(), clock.now());
        let snapshot = PlatformEvent::BridgeReconnected {
            gnome: None,
            minimize_ownership_known: true,
            monitors,
            live_windows: vec![window(10)],
            at: clock.advance_ms(1),
        };
        brain.push_platform_event(snapshot.clone());
        assert!(!owner.store.is_invalid());
        if repeat {
            brain.drain_all(clock.now());
            brain.push_platform_event(snapshot);
            brain.drain_all(clock.now());
            assert!(owner.store.is_invalid());
        }
        brain.handoff_loaded();
        assert!(owner.store.is_invalid());
    }
}

// A mock backend cannot provide authentic KGlobalAccel or translated UUID
// evidence. Exercise real plans and returns, and require that gap to fail closed.
#[tokio::test]
async fn service_dispatch_join_supersession_and_blocked_focus_fallback() {
    for scenario in ["normal", "superseded", "blocked"] {
        let writer = Arc::new(FaultWalWriter::new());
        let (owner, cfg, hooked, coord) = fixture_with_witness(writer.clone());
        let clock = SimClock::new(0);
        let monitors = cfg.monitors.clone();
        let mut brain = DaemonBrain::new(
            cfg,
            hooked.clone(),
            coord.clone(),
            SubscriberHub::new(),
            clock.now(),
        );
        brain.push_platform_event(PlatformEvent::BridgeReconnected {
            gnome: None,
            minimize_ownership_known: true,
            monitors,
            live_windows: vec![window(10)],
            at: clock.advance_ms(1),
        });
        brain.drain_all(clock.now());
        drain_plans(&mut brain, &coord).await;
        brain.submit_ipc_request(1, request("1"), false, clock.advance_ms(1));
        brain.drain_all(clock.now());
        assert!(brain.take_pending_async_plans().is_empty());
        assert!(!owner.store.is_invalid());

        for (index, binding_id) in [BINDING_ALT_2, BINDING_ALT_1].into_iter().enumerate() {
            brain.push_platform_event(PlatformEvent::HotkeyTriggered {
                binding_id,
                at: clock.advance_ms(1),
            });
            brain.drain_all(clock.now());
            assert!(owner.store.is_invalid(), "missing service ingress");
            let mut packet = brain
                .take_pending_async_plans()
                .pop()
                .unwrap_or_else(|| panic!("hotkey packet"));
            assert!(
                packet
                    .loaded_dispatch
                    .as_ref()
                    .is_some_and(|slot| Arc::ptr_eq(slot, &owner.store.dispatches[index]))
            );
            if scenario == "superseded" {
                let next = packet.plan.plan_id + 1;
                let c = coord.clone();
                if index == 0 {
                    hooked.after_next_hide_admit(move || c.mark_latest_plan_id(next));
                } else {
                    hooked.after_next_show_admit(move || c.mark_latest_plan_id(next));
                }
            } else if scenario == "blocked" {
                writer.fail_next_writes(1, "disk");
                packet.plan.focus = Some(aero_platform::FocusOp {
                    target: Some(PlatformWindowHandle(99)),
                    focus_gen: 7,
                    raise: true,
                });
            }
            let outcomes = coord.clone().execute_packet_async(packet).await;
            if scenario == "blocked" {
                assert!(matches!(
                    outcomes.as_slice(),
                    [ApplyOutcome::WalFailed { .. }]
                ));
                assert!(
                    matches!(hooked.inner.dispatches().last(), Some(aero_platform::mock::MockDispatch::HideAndFocus { hides, focus: Some(_), .. }) if hides.is_empty())
                );
                break;
            }
            assert_eq!(outcomes, [] as [ApplyOutcome; 0]);
        }
        if scenario == "normal" {
            brain.push_platform_event(PlatformEvent::WindowCreated {
                info: window(20),
                at: clock.advance_ms(1),
            });
            brain.drain_all(clock.now());
            let stray = brain.take_pending_async_plans();
            assert_eq!(stray.len(), 1);
            assert!(stray[0].loaded_dispatch.is_none() && stray[0].plan.hides.is_empty());
        }
        brain.handoff_loaded();
        let data = owner.snapshot(true);
        assert_service_rows(&data, scenario);
    }
}

fn assert_service_rows(data: &serde_json::Value, scenario: &str) {
    assert_eq!(data["version"], 2);
    assert_eq!(data["backend"], "kde");
    assert!(data.get("hellos").is_none() && data.get("cancellations").is_none());
    assert_eq!(data["invalid"], true);
    assert_eq!(
        data["unexpected_packets"],
        usize::from(scenario == "normal")
    );
    assert_eq!(data["attempts"].as_array().map(Vec::len), Some(1));
    assert_eq!(data["attempts"][0]["release_prunes"], 0);
    assert_eq!(
        data["attempts"][0]["admission"],
        if scenario == "blocked" {
            "blocked"
        } else {
            "dispatched"
        }
    );
    let rows = data["dispatches"]
        .as_array()
        .unwrap_or_else(|| panic!("dispatches"));
    assert_eq!(rows.len(), if scenario == "blocked" { 1 } else { 2 });
    for (index, row) in rows.iter().enumerate() {
        let tx = &data["transactions"][index + 1];
        assert_eq!(row.as_object().map(serde_json::Map::len), Some(11));
        assert_eq!(row["ordinal"], index + 2);
        assert_eq!(row["plan"], tx["plan"]);
        assert_eq!(row["seq"], 2);
        assert_eq!(row["seq"], tx["seq"]);
        assert_eq!(row["bridge_gen"], 0);
        assert_eq!(tx["ingress_us"], (index + 3) * 1000);
        // No backend evidence means no translated counts, even on a void return.
        assert_eq!(row["shows"], 0);
        assert_eq!(row["hides"], 0);
        assert_eq!(row["dispatched"], scenario != "blocked");
        assert_eq!(row["current"], scenario == "normal");
        assert_eq!(row["return_us"].is_u64(), scenario == "normal");
        assert_eq!(
            row["status"],
            match scenario {
                "normal" => "returned",
                "blocked" => "blocked_wal",
                _ => "superseded",
            }
        );
    }
}
