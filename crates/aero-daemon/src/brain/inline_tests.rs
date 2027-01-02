mod placement;

use super::*;
use crate::desktop::Editor;
use crate::wal::FaultWalWriter;
use aero_platform::backend::{TrayRuleEdit, TrayRuleFeedback, TrayRuleStatus};
use aero_platform::mock::MockPlatformBackend;
use std::error::Error;

pub(super) const CONFIG: &str = "config-version = 2\npersistent-workspaces = ['1', '2']\n";
const APP: &str = "org.example.Browser";

fn fixture(path: &Path) -> (BrainConfig, Arc<MockPlatformBackend>, Arc<PlanCoordinator>) {
    let parsed = aero_config::parse_config_str(
        CONFIG,
        &aero_config::ParseOptions {
            active_profile: TargetProfile::MacOs,
            ..Default::default()
        },
    );
    assert!(parsed.allow_reload_config(), "{:?}", parsed.errors);
    let backend = Arc::new(MockPlatformBackend::new(BackendCapabilities::TRAY_ICON));
    let coord = Arc::new(PlanCoordinator::new(
        backend.clone(),
        Arc::new(FaultWalWriter::new()),
        crate::PlanCoordinatorConfig::default(),
    ));
    let cfg = BrainConfig {
        profile: TargetProfile::MacOs,
        config: parsed.active_config().clone(),
        explicit_config_path: Some(path.to_owned()),
        config_path: Some(path.to_owned()),
        initial_config_hash: Some(*blake3::hash(CONFIG.as_bytes()).as_bytes()),
        monitors: vec![runtime_gaps_tests::test_monitor("one", 0, 1200)],
        read_only: false,
        server_version_and_hash: "test".into(),
        sync_plan_execution: true,
    };
    (cfg, backend, coord)
}

fn window() -> PlatformEvent {
    PlatformEvent::WindowCreated {
        at: SimInstant(10),
        info: WindowCreationInfo {
            handle: PlatformWindowHandle(901),
            pid: 901,
            process_start_time: 1,
            app_id: APP.into(),
            app_name: "Browser".into(),
            title: "Browser".into(),
            frame: Rect::new(100, 100, 900, 700),
            is_rule_float: false,
            is_floating_default: false,
            is_native_fullscreen: false,
            is_minimized: false,
            is_app_hidden: false,
            is_xwayland: false,
        },
    }
}

fn gesture(menu: &TrayMenuState) -> Result<TrayRuleEdit, &'static str> {
    let (origin, apps) = menu
        .mac
        .by_workspace
        .first_key_value()
        .ok_or("missing window")?;
    Ok(TrayRuleEdit {
        request_id: 1,
        token: apps[0].token,
        origin: origin.clone(),
        rule_generation: menu.mac.rule_generation,
        revision: menu.mac.rule_revision.ok_or("missing accepted revision")?,
        floating: true,
        workspace: Some("2".into()),
    })
}

fn action(action: TrayAction) -> PlatformEvent {
    PlatformEvent::TrayAction {
        action,
        at: SimInstant(20),
    }
}

#[tokio::test]
async fn paused_edit_is_saved_and_confirmed_by_manual_reload() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    std::fs::write(&path, CONFIG)?;
    let (cfg, backend, coord) = fixture(&path);
    let handle = runtime::DaemonHandle::spawn(cfg, backend.clone(), coord, SubscriberHub::new());
    handle.try_send_platform_event(window());
    handle.try_send_platform_event(action(TrayAction::ToggleEnable));
    let menu = wait_for(&backend, |menu| !menu.enabled).await?;
    let edit = gesture(&menu)?;
    handle.try_send_platform_event(action(TrayAction::EditAppRule(edit.clone())));
    let done = wait_for(&backend, |menu| {
        menu.mac
            .rule_feedback
            .as_ref()
            .is_some_and(|f| f.status != TrayRuleStatus::Saving)
    })
    .await?;
    assert_eq!(
        done.mac.rule_feedback,
        Some(TrayRuleFeedback {
            request_id: edit.request_id,
            token: edit.token,
            status: TrayRuleStatus::Saved
        })
    );
    assert!(!done.enabled);
    let bytes = std::fs::read(&path)?;
    assert_ne!(bytes, CONFIG.as_bytes());
    assert_eq!(
        done.mac.rule_revision,
        Some(*blake3::hash(&bytes).as_bytes())
    );
    let app = &done.mac.by_workspace[&edit.origin][0];
    assert_eq!(app.token, edit.token);
    assert!(app.floating);
    assert_eq!(app.workspace, edit.workspace);

    // The recovery action offered after an unconfirmed save works while paused too.
    std::fs::write(&path, CONFIG)?;
    handle.try_send_platform_event(action(TrayAction::ReloadConfig));
    let reset = wait_for(&backend, |m| m.mac.rule_revision == Some(edit.revision)).await?;
    handle.stop_actor_without_restore().await;
    assert!(!reset.enabled);
    assert!(!reset.mac.by_workspace[&edit.origin][0].floating);
    Ok(())
}

async fn wait_for(
    backend: &MockPlatformBackend,
    predicate: impl Fn(&TrayMenuState) -> bool,
) -> Result<TrayMenuState, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(menu) = backend.last_tray_state().filter(&predicate) {
                return menu;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
}

pub(super) fn setup(path: &Path) -> Result<(DaemonBrain, TrayRuleEdit), Box<dyn Error>> {
    let (cfg, backend, coord) = fixture(path);
    let mut brain = DaemonBrain::new(cfg, backend, coord, SubscriberHub::new(), SimInstant(0));
    brain.settings_editor = Some(Editor::capture().0);
    brain.push_platform_event(window());
    brain.drain_all(SimInstant(10));
    let edit = gesture(brain.last_tray_state.as_ref().ok_or("missing menu")?)?;
    Ok((brain, edit))
}

pub(super) fn submit(brain: &mut DaemonBrain, edit: &TrayRuleEdit) {
    brain.push_platform_event(action(TrayAction::EditAppRule(edit.clone())));
    brain.drain_all(SimInstant(20));
}

#[tokio::test]
async fn startup_flags_only_conflicting_choices_until_shared_reload() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let raw = format!("{CONFIG}os.windows.app-launch.'{APP}' = {{}}\n");
    std::fs::write(&path, &raw)?;
    let (mut cfg, backend, coord) = fixture(&path);
    let parsed = aero_config::parse_config_str(
        &raw,
        &aero_config::ParseOptions {
            active_profile: cfg.profile,
            ..Default::default()
        },
    );
    assert!(parsed.allow_reload_config(), "{:?}", parsed.errors);
    let profiles;
    (cfg.config, profiles) = InlineRuleProfiles::split(parsed);
    cfg.initial_config_hash = Some(*blake3::hash(raw.as_bytes()).as_bytes());
    let handle = runtime::DaemonHandle::spawn_with_inline_profiles(
        cfg,
        backend.clone(),
        coord,
        SubscriberHub::new(),
        std::time::Instant::now(),
        false,
        profiles,
    );
    handle.try_send_platform_event(window());
    let menu = wait_for(&backend, |m| !m.mac.by_workspace.is_empty()).await?;
    let edit = gesture(&menu)?;
    assert_eq!(menu.mac.platform_specific_rules, [edit.token].into());

    let shared = format!(
        "{CONFIG}app-launch.'{APP}'.floating = true\nos.windows.app-launch.'{APP}'.floating = true\nos.linux.app-launch.Other = {{}}\n"
    );
    std::fs::write(&path, &shared)?;
    let revision = *blake3::hash(shared.as_bytes()).as_bytes();
    handle.try_send_platform_event(action(TrayAction::ReloadConfig));
    let menu = wait_for(&backend, |m| m.mac.rule_revision == Some(revision)).await?;
    handle.stop_actor_without_restore().await;
    assert!(menu.mac.by_workspace[&edit.origin][0].floating);
    assert!(menu.mac.platform_specific_rules.is_empty());
    Ok(())
}

#[test]
fn reload_rejects_platform_specific_rules_before_writer_admission() -> Result<(), Box<dyn Error>> {
    let path = Path::new("config.toml");
    for rules in [
        "os.windows.app-launch.'org.example.Browser' = {}",
        "os.macos.app-launch.'org.example.Browser'.floating = true",
        "os.linux.x11.app-launch.'org.example.Browser'.workspace = '2'",
        "os.linux.gnome.on-window-detected = [{ if.app-id = 'org.example.Browser', run = 'layout floating' }]",
        "app-launch.'org.example.Browser'.floating = true\nos.linux.kde.app-launch.'org.example.Browser' = {}",
    ] {
        let (mut brain, _) = setup(path)?;
        let raw_toml = format!("{CONFIG}{rules}\n");
        let loaded = LoadedConfigSource {
            content_hash: *blake3::hash(raw_toml.as_bytes()).as_bytes(),
            raw_toml,
            active_path: Some(path.into()),
            merge_defaults: false,
        };
        let reply = brain.apply_background_config_reload(loaded, true);
        assert_eq!(reply.exit_code, 0, "{rules}: {reply:?}");
        let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
        let edit = gesture(menu)?;
        assert!(
            menu.mac.platform_specific_rules.contains(&edit.token),
            "{rules}"
        );
        submit(&mut brain, &edit);
        assert!(brain.take_rule_write().is_none(), "{rules}");
    }
    Ok(())
}

#[test]
fn rejects_stale_or_unauthorized_gestures() -> Result<(), Box<dyn Error>> {
    for case in [
        "token",
        "origin",
        "destination",
        "revision",
        "path",
        "profile",
        "read-only",
        "locked",
        "shutdown",
        "id",
    ] {
        let (mut brain, mut edit) = setup(Path::new("config.toml"))?;
        match case {
            "token" => edit.token += 1,
            "origin" => edit.origin = "wrong".into(),
            "destination" => edit.workspace = Some("missing".into()),
            "revision" => edit.revision[0] ^= 1,
            "path" => brain.config_path = None,
            "profile" => brain.profile = TargetProfile::LinuxKde,
            "read-only" => brain.read_only_daemon = true,
            "locked" => {
                brain.handle_session_locked(SimInstant(15));
                brain.auto_unlock_on_live_activity();
            }
            "shutdown" => brain.handle_shutdown_requested(),
            "id" => {
                brain
                    .last_tray_state
                    .as_mut()
                    .ok_or("missing menu")?
                    .mac
                    .by_workspace
                    .get_mut(&edit.origin)
                    .ok_or("missing origin")?[0]
                    .id = "wrong".into();
            }
            _ => unreachable!(),
        }
        submit(&mut brain, &edit);
        assert!(brain.take_rule_write().is_none(), "{case}");
        if case != "profile" {
            let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
            let f = menu.mac.rule_feedback.as_ref().ok_or("missing failure")?;
            assert_eq!((f.token, f.request_id), (edit.token, edit.request_id));
            assert!(matches!(f.status, TrayRuleStatus::Failed(_)), "{case}");
        }
    }
    Ok(())
}

#[test]
fn identical_bytes_at_a_new_accepted_path_invalidate_queued_gestures() -> Result<(), Box<dyn Error>>
{
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let first = root.join("first.toml");
    let second = root.join("second.toml");
    std::fs::write(&first, CONFIG)?;
    std::fs::write(&second, CONFIG)?;
    let (mut brain, stale) = setup(&first)?;
    let loaded = crate::config_discovery::load_config_source_blocking(Some(&second))?;
    assert_eq!(
        brain.apply_background_config_reload(loaded, true).exit_code,
        0
    );
    brain.sync_tray_state();
    let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
    assert_eq!(menu.mac.config_path.as_ref(), Some(&second));
    let mut fresh = gesture(menu)?;
    assert_eq!(fresh.revision, stale.revision);
    assert_eq!(fresh.token, stale.token);
    assert_eq!(fresh.origin, stale.origin);

    submit(&mut brain, &stale);
    assert!(
        brain.take_rule_write().is_none(),
        "stale gesture authorized"
    );
    let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
    assert!(matches!(
        menu.mac.rule_feedback.as_ref().map(|f| &f.status),
        Some(TrayRuleStatus::Failed(_))
    ));

    fresh.request_id += 1;
    submit(&mut brain, &fresh);
    brain
        .take_rule_write()
        .ok_or("fresh gesture rejected")?
        .save()?;
    assert_eq!(std::fs::read_to_string(first)?, CONFIG);
    assert_ne!(std::fs::read_to_string(second)?, CONFIG);
    Ok(())
}

#[test]
fn settings_startup_and_pending_writes_are_mutually_exclusive() -> Result<(), Box<dyn Error>> {
    let (mut brain, mut edit) = setup(Path::new("config.toml"))?;
    let (editor, requests) = Editor::capture();
    brain.settings_editor = Some(editor);
    brain.handle_tray_action(TrayAction::EditConfig);
    assert!(
        brain
            .last_tray_state
            .as_ref()
            .is_some_and(|s| s.mac.settings_open)
    );
    submit(&mut brain, &edit);
    assert!(brain.take_rule_write().is_none());
    let active = requests.try_recv()?;
    edit.request_id += 1;
    submit(&mut brain, &edit);
    assert!(brain.take_rule_write().is_none());
    drop(active);
    brain.sync_tray_state();
    edit.request_id += 1;
    submit(&mut brain, &edit);
    let job = brain.take_rule_write().ok_or("missing write")?;
    brain.handle_tray_action(TrayAction::EditConfig);
    assert!(requests.try_recv().is_err());
    edit.request_id += 1;
    submit(&mut brain, &edit);
    assert!(brain.take_rule_write().is_none());
    assert!(!brain.rule_write_completed(&job, Err("write failed".into())));
    submit(&mut brain, &edit);
    assert!(brain.take_rule_write().is_none(), "duplicate request");
    brain.handle_tray_action(TrayAction::EditConfig);
    assert!(requests.try_recv().is_ok());
    Ok(())
}

#[test]
fn overdue_writer_rechecks_time_before_the_next_brain_tick() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    std::fs::write(&path, CONFIG)?;
    let (mut brain, edit) = setup(&path)?;
    submit(&mut brain, &edit);
    let job = brain.take_rule_write().ok_or("missing job")?;
    let deadline = brain.now.plus_millis(5_000);
    assert!(job.save_at(|| deadline).is_err());
    assert_eq!(std::fs::read_to_string(path)?, CONFIG);
    Ok(())
}

#[test]
fn expired_write_releases_settings_but_keeps_one_worker_slot() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    std::fs::write(&path, CONFIG)?;
    let (cfg, backend, coord) = fixture(&path);
    let mut brain = DaemonBrain::new(cfg, backend, coord, SubscriberHub::new(), SimInstant(0));
    let (editor, requests) = Editor::capture();
    brain.settings_editor = Some(editor);
    // Pause before discovery to isolate the inline deadline from layout echoes.
    brain.handle_tray_action(TrayAction::ToggleEnable);
    brain.push_platform_event(window());
    brain.drain_all(SimInstant(10));
    assert!(!brain.has_pending_deadlines());
    let mut edit = gesture(brain.last_tray_state.as_ref().ok_or("missing menu")?)?;
    submit(&mut brain, &edit);
    let job = brain.take_rule_write().ok_or("missing write")?;
    brain.expire_deadlines(SimInstant(5_000_019));
    assert!(brain.has_pending_deadlines());
    brain.handle_tray_action(TrayAction::EditConfig);
    assert!(requests.try_recv().is_err());
    brain.expire_deadlines(SimInstant(5_000_020));
    assert!(!brain.inline.busy());
    assert!(!brain.has_pending_deadlines());
    let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
    assert!(matches!(
        menu.mac.rule_feedback.as_ref().map(|f| &f.status),
        Some(TrayRuleStatus::TimedOut)
    ));
    brain.handle_tray_action(TrayAction::EditConfig);
    drop(requests.try_recv()?);
    edit.request_id += 1;
    submit(&mut brain, &edit);
    assert!(brain.take_rule_write().is_none());
    let result = job.save();
    assert!(result.is_err());
    assert_eq!(std::fs::read_to_string(&path)?, CONFIG);
    assert!(!brain.rule_write_completed(&job, result));
    let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
    assert_eq!(
        menu.mac.rule_feedback.as_ref().map(|f| f.request_id),
        Some(edit.request_id)
    );
    // A queued job that never dispatched must not reserve a worker slot.
    edit.request_id += 1;
    submit(&mut brain, &edit);
    assert!(brain.inline.busy());
    brain.expire_deadlines(SimInstant(10_000_020));
    assert!(brain.take_rule_write().is_none());
    edit.request_id += 1;
    submit(&mut brain, &edit);
    assert!(brain.take_rule_write().is_some());
    Ok(())
}

#[test]
fn late_save_or_reload_does_not_reacquire_settings_admission() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    for case in ["late save", "late reload", "newer request"] {
        std::fs::write(&path, CONFIG)?;
        let (mut brain, mut edit) = setup(&path)?;
        let (editor, requests) = Editor::capture();
        brain.settings_editor = Some(editor);
        submit(&mut brain, &edit);
        let job = brain.take_rule_write().ok_or("missing write")?;
        let hash = job.save()?;
        brain.expire_deadlines(SimInstant(4_000_020));
        if case == "late reload" {
            assert!(brain.rule_write_completed(&job, Ok(hash)));
        }
        brain.expire_deadlines(SimInstant(5_000_020));
        assert!(!brain.inline.busy(), "{case}");
        brain.handle_tray_action(TrayAction::EditConfig);
        let _active = requests.try_recv()?;
        if case == "newer request" {
            edit.request_id += 1;
            submit(&mut brain, &edit);
        }
        if case != "late reload" {
            assert!(brain.rule_write_completed(&job, Ok(hash)));
        }
        assert!(!brain.inline.busy());
        let feedback = |brain: &DaemonBrain| {
            brain
                .last_tray_state
                .as_ref()
                .and_then(|m| m.mac.rule_feedback.clone())
        };
        let receipt = feedback(&brain).ok_or("missing receipt")?;
        assert_eq!(receipt.request_id, edit.request_id);
        if case == "newer request" {
            assert!(matches!(receipt.status, TrayRuleStatus::Failed(_)));
        } else {
            assert_eq!(receipt.status, TrayRuleStatus::Unconfirmed);
        }
        let loaded = crate::config_discovery::load_config_source_blocking(Some(&path))?;
        assert_eq!(
            brain.apply_background_config_reload(loaded, true).exit_code,
            0
        );
        brain.finish_rule_reload();
        assert!(!brain.inline.busy());
        if case == "newer request" {
            assert_eq!(feedback(&brain), Some(receipt));
        } else {
            assert_eq!(
                feedback(&brain).ok_or("missing receipt")?.status,
                TrayRuleStatus::Saved
            );
        }
    }
    Ok(())
}

#[test]
fn invalidation_after_dispatch_stops_real_guarded_replace() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    std::fs::write(&path, CONFIG)?;
    for case in [
        "lock",
        "queued lock",
        "shutdown",
        "destroy",
        "move",
        "reload",
        "actor dropped",
    ] {
        let (mut brain, edit) = setup(&path)?;
        submit(&mut brain, &edit);
        let job = brain.take_rule_write().ok_or("missing write")?;
        match case {
            "lock" => brain.handle_session_locked(SimInstant(25)),
            "queued lock" => {
                brain.push_platform_event(PlatformEvent::SessionLocked { at: SimInstant(25) });
            }
            "shutdown" => brain.handle_shutdown_requested(),
            "destroy" => {
                brain.push_platform_event(PlatformEvent::WindowDestroyed {
                    handle: PlatformWindowHandle(901),
                    at: SimInstant(25),
                });
                brain.drain_all(SimInstant(25));
            }
            "move" => {
                let dest = if edit.origin == "1" { "2" } else { "1" };
                let args = vec![
                    "move-node-to-workspace".into(),
                    "--window-id".into(),
                    edit.token.to_string(),
                    dest.into(),
                ];
                brain.submit_ipc_request(
                    1,
                    ClientRequest::new(args, String::new(), None, None),
                    false,
                    SimInstant(25),
                );
                brain.drain_all(SimInstant(25));
                assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
            }
            "reload" => {
                let loaded = crate::config_discovery::load_config_source_blocking(Some(&path))?;
                assert_eq!(
                    brain.apply_background_config_reload(loaded, true).exit_code,
                    0
                );
            }
            "actor dropped" => drop(brain),
            _ => unreachable!(),
        }
        assert!(job.save().is_err(), "{case}");
        assert_eq!(std::fs::read_to_string(&path)?, CONFIG, "{case}");
    }
    Ok(())
}

#[test]
fn save_requires_the_accepted_path_and_hash_in_either_completion_order()
-> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    for case in ["watcher first", "wrong path", "wrong hash", "read failed"] {
        std::fs::write(&path, CONFIG)?;
        let (mut brain, edit) = setup(&path)?;
        submit(&mut brain, &edit);
        let job = brain.take_rule_write().ok_or("missing write")?;
        let hash = job.save()?;
        let mut loaded = crate::config_discovery::load_config_source_blocking(Some(&path))?;
        assert_eq!(loaded.content_hash, hash);
        if case == "watcher first" {
            assert_eq!(
                brain
                    .apply_background_config_reload(loaded, false)
                    .exit_code,
                0
            );
            assert!(brain.rule_write_completed(&job, Ok(hash)));
        } else {
            assert!(brain.rule_write_completed(&job, Ok(hash)));
            assert!(brain.inline.busy());
            assert!(!brain.rule_write_completed(&job, Err("late completion".into())));
            if case != "read failed" {
                if case == "wrong path" {
                    loaded.active_path = Some(dir.path().join("another.toml"));
                } else {
                    loaded.raw_toml.push_str("\n# competing save\n");
                    loaded.content_hash = *blake3::hash(loaded.raw_toml.as_bytes()).as_bytes();
                }
                assert_eq!(
                    brain.apply_background_config_reload(loaded, true).exit_code,
                    0
                );
            }
            brain.finish_rule_reload();
        }
        assert!(!brain.inline.busy());
        brain.sync_tray_state();
        let feedback = brain
            .last_tray_state
            .as_ref()
            .and_then(|m| m.mac.rule_feedback.as_ref())
            .ok_or("missing receipt")?;
        assert_eq!(feedback.token, edit.token);
        assert_eq!(feedback.request_id, edit.request_id);
        assert_eq!(
            feedback.status,
            if case == "watcher first" {
                TrayRuleStatus::Saved
            } else {
                TrayRuleStatus::Unconfirmed
            },
            "{case}"
        );
    }
    Ok(())
}

#[test]
fn cli_pause_keeps_editor_revision_and_changed_file_is_not_overwritten()
-> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("config.toml");
    std::fs::write(&path, CONFIG)?;
    let (mut brain, edit) = setup(&path)?;
    brain.submit_ipc_request(
        1,
        ClientRequest::new(
            vec!["enable".into(), "off".into()],
            String::new(),
            None,
            None,
        ),
        false,
        SimInstant(12),
    );
    brain.drain_all(SimInstant(12));
    assert_eq!(brain.take_completed_ipc()[0].answer.exit_code, 0);
    assert!(!brain.is_enabled());
    assert_eq!(brain.last_loaded_config_hash(), None);
    assert_eq!(
        gesture(brain.last_tray_state.as_ref().ok_or("missing menu")?)?,
        edit
    );
    submit(&mut brain, &edit);
    let job = brain.take_rule_write().ok_or("missing write")?;
    let changed = format!("{CONFIG}# changed outside the daemon\n");
    std::fs::write(&path, &changed)?;
    assert!(!brain.rule_write_completed(&job, job.save()));
    let menu = brain.last_tray_state.as_ref().ok_or("missing menu")?;
    assert!(matches!(
        menu.mac.rule_feedback.as_ref().map(|f| &f.status),
        Some(TrayRuleStatus::Failed(_))
    ));
    assert!(!menu.mac.by_workspace[&edit.origin][0].floating);
    assert_eq!(std::fs::read_to_string(&path)?, changed);
    Ok(())
}
