//! Opt-in, real `AppKit` smoke test. This process owns only its own status item;
//! it never binds the daemon socket or writes a user's rules.
use super::{MacOsTrayManager, ProbeGate, TrayAction, TrayApp, TrayMenuState};
use objc2::{DefinedClass, MainThreadMarker, Message, rc::Retained};
use objc2_app_kit::{
    NSAccessibility, NSAppearance, NSAppearanceCustomization, NSApplication,
    NSApplicationActivationPolicy, NSBitmapImageFileType, NSControl, NSRunningApplication, NSView,
};
use objc2_foundation::{NSDate, NSDictionary, NSRunLoop, NSString};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn app(id: &str, name: &str, token: u64) -> TrayApp {
    let instances =
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(id));
    let pid = instances
        .firstObject()
        .and_then(|a| u32::try_from(a.processIdentifier()).ok())
        .unwrap_or_default();
    TrayApp {
        id: id.into(),
        name: name.into(),
        pid,
        count: 1,
        token,
        floating: false,
        workspace: None,
    }
}

fn fixture() -> TrayMenuState {
    let mut state = TrayMenuState {
        enabled: true,
        active_workspace: "G".into(),
        workspaces: ["1", "2", "G", "M", "5", "6", "7", "8"]
            .map(String::from)
            .into(),
        ..TrayMenuState::default()
    };
    state.mac.rule_revision = Some([42; 32]);
    let mut browser = app("com.brave.Browser", "Brave", 3);
    browser.count = 2;
    state.mac.by_workspace = [
        (
            "1".into(),
            vec![
                app("com.mitchellh.ghostty", "Ghostty", 1),
                app("com.apple.Terminal", "Terminal", 2),
            ],
        ),
        ("2".into(), vec![browser]),
        (
            "G".into(),
            vec![
                app("com.apple.finder", "Finder", 4),
                app("org.whispersystems.signal-desktop", "Signal", 5),
            ],
        ),
        ("M".into(), vec![app("com.spotify.client", "Spotify", 6)]),
    ]
    .into();
    state
}

fn find(root: &NSView, label: &str) -> Option<Retained<NSControl>> {
    if let Some(control) = root.downcast_ref::<NSControl>()
        && control.action().is_some()
        && control.isEnabled()
        && control
            .accessibilityLabel()
            .is_some_and(|s| s.to_string().contains(label))
    {
        return Some(control.retain());
    }
    root.subviews()
        .to_vec()
        .into_iter()
        .find_map(|child| find(&child, label))
}

fn wait<T>(description: &str, mut probe: impl FnMut() -> Option<T>) -> Result<T, String> {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(value) = probe() {
            return Ok(value);
        }
        if Instant::now() >= until {
            return Err(format!("Timed out waiting for {description}"));
        }
        NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
}

fn control(application: &NSApplication, label: &str) -> Result<Retained<NSControl>, String> {
    wait(label, || {
        application
            .windows()
            .to_vec()
            .into_iter()
            .filter(|w| w.isVisible())
            .find_map(|w| find(&*w.contentView()?, label))
    })
}

fn click(control: &NSControl) {
    // SAFETY: Main thread. Live native controls owned by this fixture have valid
    // target/action pairs. No outstanding borrows; nil sender is permitted.
    unsafe {
        control.performClick(None);
    }
}

fn capture(root: &NSView, name: &str) -> Result<(), String> {
    let Some(dir) = std::env::var_os("AEROGRID_POPOVER_CAPTURES") else {
        return Ok(());
    };
    let bounds = root.bounds();
    let rep = root
        .bitmapImageRepForCachingDisplayInRect(bounds)
        .ok_or("No bitmap available")?;
    root.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    // SAFETY: Main-thread, retained image of our own view, empty options are
    // valid for PNG, no mutable borrows; nil is reported to the caller.
    let data = unsafe {
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .ok_or("PNG encoding failed")?;
    std::fs::write(
        std::path::PathBuf::from(dir).join(format!("popover-{name}.png")),
        data.to_vec(),
    )
    .map_err(|e| e.to_string())
}

/// Run on the main thread of an interactive macOS login session.
pub fn run() -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("Needs main thread")?;
    let application = NSApplication::sharedApplication(mtm);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    application.finishLaunching();
    let gate = Arc::new(ProbeGate::default());
    let (tx, rx) = mpsc::sync_channel(8);
    let tray = MacOsTrayManager::install(
        mtm,
        Arc::clone(&gate),
        Arc::new(move |event| {
            let _ = tx.try_send(event);
        }),
        Arc::new(|_| {}),
    );
    let status = &tray.target.ivars().status_item;
    let button = status.button(mtm).ok_or("Missing status button")?;
    if status.menu(mtm).is_some() {
        return Err("Expected popover, not a workspace menu".into());
    }
    for (theme, appearance) in [
        ("light", "NSAppearanceNameAqua"),
        ("dark", "NSAppearanceNameDarkAqua"),
    ] {
        let appearance = NSAppearance::appearanceNamed(&NSString::from_str(appearance))
            .ok_or("Missing appearance")?;
        application.setAppearance(Some(&appearance));
        let mut state = fixture();
        tray.update_state(mtm, state.clone());
        wait("visible status item", || {
            let window = button.window()?;
            let frame = window.frame();
            let screen = window.screen()?.frame();
            (window.isVisible()
                && button.visibleRect().size.width > 0.
                && frame.origin.y >= screen.origin.y
                && frame.origin.x >= screen.origin.x)
                .then_some(())
        })?;
        click(&button);
        let finder = control(&application, "Finder")?;
        assert!(gate.ticket().is_none());
        click(&finder);
        let toggle = control(&application, "Always float")?;
        assert!(
            rx.try_recv().is_err(),
            "icon click dispatched a workspace or write"
        );
        click(&toggle);
        let action = wait("toggle gesture", || rx.try_recv().ok())?;
        let TrayAction::EditAppRule(edit) = action else {
            return Err(format!("unexpected {action:?}"));
        };
        assert_eq!(
            (edit.token, edit.origin.as_str(), edit.floating),
            (4, "G", true)
        );
        state
            .mac
            .by_workspace
            .get_mut("G")
            .ok_or("Missing workspace")?[0]
            .floating = true;
        state.mac.rule_feedback = Some(aero_platform::backend::TrayRuleFeedback {
            request_id: edit.request_id,
            token: edit.token,
            status: aero_platform::backend::TrayRuleStatus::Saved,
        });
        tray.update_state(mtm, state);
        let destination = control(&application, "Open on")?;
        let root = destination
            .window()
            .and_then(|w| w.contentView())
            .ok_or("Missing view")?;
        root.setAppearance(Some(&appearance));
        root.layoutSubtreeIfNeeded();
        root.displayIfNeeded();
        capture(&root, theme)?;
        click(&button);
        wait("dismissal", || gate.ticket())?;
    }
    tray.teardown();
    Ok(())
}
