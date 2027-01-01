use super::*;

#[tokio::test]
async fn confirmed_edit_routes_only_new_finder_windows() -> Result<(), Box<dyn Error>> {
    const FINDER: &str = "com.apple.finder";
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join(".aerogrid.toml");
    std::fs::write(&path, CONFIG)?;
    let (cfg, backend, _) = fixture(&path);
    let coord = Arc::new(PlanCoordinator::new(
        backend.clone(),
        Arc::new(crate::DiskWalWriter::new(dir.path().join("recovery.json"))),
        crate::PlanCoordinatorConfig::default(),
    ));
    let handle = runtime::DaemonHandle::spawn(cfg, backend.clone(), coord, SubscriberHub::new());
    handle.trigger_after_startup().await;
    let PlatformEvent::WindowCreated { mut info, at } = window() else {
        return Err("expected a window creation fixture".into());
    };
    info.app_id = FINDER.into();
    info.app_name = "Finder".into();
    info.title = "Documents".into();
    handle
        .send_platform_event(PlatformEvent::WindowCreated {
            info: info.clone(),
            at,
        })
        .await;
    let before = wait_for(&backend, |menu| menu.mac.by_workspace.contains_key("1")).await?;
    assert!(before.enabled);
    let edit = TrayRuleEdit {
        floating: false,
        ..gesture(&before)?
    };
    assert_eq!(edit.origin, "1");
    assert_eq!(edit.revision, *blake3::hash(CONFIG.as_bytes()).as_bytes());
    handle
        .send_platform_event(action(TrayAction::EditAppRule(edit.clone())))
        .await;

    let saved = wait_for(&backend, |menu| {
        menu.mac
            .rule_feedback
            .as_ref()
            .is_some_and(|f| f.status != TrayRuleStatus::Saving)
    })
    .await?;
    assert_eq!(
        saved.mac.rule_feedback,
        Some(TrayRuleFeedback {
            request_id: edit.request_id,
            token: edit.token,
            status: TrayRuleStatus::Saved,
        })
    );
    assert_eq!(saved.mac.config_path.as_ref(), Some(&path));
    let source = std::fs::read_to_string(&path)?;
    assert_eq!(
        saved.mac.rule_revision,
        Some(*blake3::hash(source.as_bytes()).as_bytes())
    );
    let parsed = aero_config::parse_config_str(&source, &aero_config::ParseOptions::default());
    assert!(parsed.allow_reload_config(), "{:?}", parsed.errors);
    let rule = &parsed.active_config().app_launch[FINDER];
    assert!(!rule.floating);
    assert_eq!(
        rule.workspace.as_ref().map(LogicalWorkspaceName::as_str),
        Some("2")
    );
    assert_eq!(saved.mac.by_workspace["1"][0].token, edit.token);
    assert_eq!(saved.active_workspace, "1");

    // Reuse the Finder process, not its native window handle. Group membership
    // reflects actual placement; TrayApp.workspace is only the launch preference.
    info.handle.0 += 1;
    info.title = "Downloads".into();
    handle
        .send_platform_event(PlatformEvent::WindowCreated {
            info,
            at: SimInstant(30),
        })
        .await;
    let after = wait_for(&backend, |menu| menu.mac.by_workspace.contains_key("2")).await?;
    handle.stop_actor_without_restore().await;
    assert!(after.enabled);
    assert_eq!(after.active_workspace, "1");
    let existing = &after.mac.by_workspace["1"][0];
    let new = &after.mac.by_workspace["2"][0];
    assert_eq!(
        (existing.id.as_str(), existing.count, existing.token),
        (FINDER, 1, edit.token)
    );
    assert_eq!((new.id.as_str(), new.count), (FINDER, 1));
    assert_ne!(new.token, existing.token);
    Ok(())
}
