use super::*;
use aero_platform::mock::{MockDispatch, MockPlatformBackend};

#[tokio::test(start_paused = true)]
async fn wal_deadline_allows_focus_but_never_records_hide_return() {
    let backend = Arc::new(MockPlatformBackend::new(
        aero_config::TargetProfile::LinuxX11.default_capabilities(),
    ));
    let coord = PlanCoordinator::new(
        backend.clone(),
        Arc::new(crate::FaultWalWriter::new()),
        PlanCoordinatorConfig::default(),
    );
    let plan = DesiredLayoutPlan {
        plan_id: 5,
        wal_seq: 3,
        hides: vec![aero_platform::WindowHideOp {
            handle: PlatformWindowHandle(10),
            tx_gen: 1,
            topology_epoch: 1,
            method: HideMethod::X11Unmap,
            park_position: None,
            corner_attempt: None,
            resize_park: None,
            restore_rect: aero_platform::Rect::new(0, 0, 800, 600),
        }],
        focus: Some(aero_platform::FocusOp {
            target: Some(PlatformWindowHandle(20)),
            focus_gen: 1,
            raise: true,
        }),
        ..DesiredLayoutPlan::default()
    };
    coord.mark_latest_plan_id(plan.plan_id);
    let (store, _) = crate::loaded::Store::new();
    assert!(store.x11_origin.set(Instant::now()).is_ok());
    let sample = store.reserve(&plan).unwrap_or_else(|| panic!("attempt"));
    let job = WalJob {
        handle: tokio::spawn(std::future::pending()),
        trace: None,
        sample: Some(sample.clone()),
    };
    let mut outcomes = vec![];
    let allowed = coord
        .await_wal_stage_async(
            Some(job),
            &AtomicBool::new(false),
            false,
            (5, 3, false),
            &[],
            &mut outcomes,
        )
        .await;
    assert!(matches!(
        outcomes.as_slice(),
        [ApplyOutcome::WalFailed {
            kind: WalFailure::Deadline,
            ..
        }]
    ));
    assert!(coord.finish_plan(
        plan,
        None,
        None,
        allowed,
        FinishTelemetry {
            trace: None,
            sample: Some(&sample),
            hide_dispatch: None,
        },
        &mut outcomes
    ));
    assert!(matches!(backend.dispatches().as_slice(),
        [MockDispatch::HideAndFocus { plan_id: 5, hides, focus: Some(_) }] if hides.is_empty()));
    assert_eq!(sample.admission_status(), Some("blocked"));
    assert!(
        sample
            .x11
            .as_ref()
            .is_some_and(|times| times.hide.get().is_none())
    );
}
