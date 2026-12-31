#![allow(unsafe_code)]

//! macOS `NSStatusBar` menubar tray, lazy `NSMenuDelegate`, and safe post-restore
//! allowlisted `/usr/bin/tccutil reset Accessibility` flow (`TDD.md §7.3.4`, `C2`, `C3`).
//!
//! Hard invariants enforced here:
//! - Zero `RefCell` borrows are held across ANY `AppKit` callout (`menuNeedsUpdate:`, `NSAlert::runModal`,
//!   `removeStatusItem`) to prevent `NSEventTrackingRunLoopMode` reentrancy `SIGABRT` (`C3`).
//! - Every `define_class!` `#[unsafe(method(...))]` wraps its body in `std::panic::catch_unwind`.
//! - Every tray click dispatches a non-blocking [`TrayAction`] into `MacOsEngine` / Brain — NEVER
//!   blocks Main Thread or mutates Carbon hotkeys directly without Brain awareness (`C3`).
//! - `"Reset Accessibility Permission..."` is enabled ONLY inside an allowlisted `.app` bundle
//!   (`validate_tcc_reset_bundle`), requires explicit `NSAlert` confirmation deferred outside menu
//!   tracking, executes clean 6-step `C4` shutdown FIRST, and invokes `/usr/bin/tccutil reset
//!   Accessibility <bundle_id>` ONLY iff `outcome.all_restored()` (`C2`).

use std::cell::RefCell;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aero_platform::backend::TrayApp;
use aero_platform::{TrayAction, TrayMenuState};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication,
    NSAttributedStringAttachmentConveniences, NSControlStateValueOff, NSControlStateValueOn,
    NSFont, NSFontAttributeName, NSMenu, NSMenuDelegate, NSMenuItem, NSMutableParagraphStyle,
    NSParagraphStyleAttributeName, NSRunningApplication, NSStatusBar, NSStatusItem,
    NSTextAlignment, NSTextAttachment, NSTextTab, NSVariableStatusItemLength,
};

use objc2_foundation::{
    NSArray, NSAttributedString, NSBundle, NSDictionary, NSMutableAttributedString, NSObject,
    NSObjectProtocol, NSRange, NSString, ns_string,
};

mod grid;

use crate::audio_math::{tray_label, validate_tcc_reset_bundle};
use crate::native::spawn::tray_status;

/// Callback invoked when the user confirms `"Reset Accessibility Permission..."` (`C2`):
/// receives the allowlisted `bundle_id` so shutdown runs clean 6-step restore FIRST and executes
/// `/usr/bin/tccutil reset Accessibility <bundle_id>` ONLY iff `outcome.all_restored()`.
pub(crate) type RequestTccResetShutdownFn = Arc<dyn Fn(String) + Send + Sync>;

/// Callback forwarding non-blocking [`TrayAction`]s to `MacOsEngine`.
pub(crate) type TrayActionSinkFn = Arc<dyn Fn(TrayAction) + Send + Sync>;

fn workspace_title(
    name: &str,
    apps: &[TrayApp],
    column: f64,
) -> Retained<NSMutableAttributedString> {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    let title = NSMutableAttributedString::initWithString(
        NSMutableAttributedString::alloc(),
        &NSString::from_str(&format!("  {name}\t")),
    );
    let text = |s: &str| {
        NSAttributedString::initWithString(NSAttributedString::alloc(), &NSString::from_str(s))
    };
    for (index, app) in apps.iter().enumerate() {
        if index > 0 {
            title.appendAttributedString(&text("  "));
        }
        let icon = i32::try_from(app.pid)
            .ok()
            .and_then(NSRunningApplication::runningApplicationWithProcessIdentifier)
            .filter(|running| {
                !app.id.is_empty()
                    && running
                        .bundleIdentifier()
                        .is_some_and(|id| id.to_string() == app.id)
            })
            .and_then(|running| running.icon());
        if let Some(icon) = icon {
            let attachment = NSTextAttachment::new();
            attachment.setImage(Some(&icon));
            attachment.setBounds(CGRect::new(CGPoint::new(0., -4.), CGSize::new(18., 18.)));
            title.appendAttributedString(&NSAttributedString::attributedStringWithAttachment(
                &attachment,
            ));
        } else {
            title.appendAttributedString(&text(&app_label(app)));
        }
        if app.count > 1 {
            title.appendAttributedString(&text(&format!(" {}", app.count)));
        }
    }
    let style = NSMutableParagraphStyle::new();
    // SAFETY: Main-thread AppKit, empty options are valid for a right tab.
    // The style retains the stop and the title copies the paragraph style.
    unsafe {
        let tab = NSTextTab::initWithTextAlignment_location_options(
            NSTextTab::alloc(),
            NSTextAlignment::Right,
            column,
            &NSDictionary::new(),
        );
        style.setTabStops(Some(&NSArray::from_slice(&[&*tab])));
        title.addAttribute_value_range(
            NSParagraphStyleAttributeName,
            &style,
            NSRange::new(0, title.length()),
        );
    }
    title
}

fn app_label(app: &TrayApp) -> String {
    if !app.name.is_empty() {
        app.name.clone()
    } else if !app.id.is_empty() {
        app.id.clone()
    } else {
        format!("PID {}", app.pid)
    }
}

fn initial_menu() -> TrayMenuState {
    TrayMenuState {
        enabled: true,
        read_only: true,
        active_mode: Some("main".to_owned()),
        active_workspace: "1".to_owned(),
        workspaces: vec!["1".to_owned()],
        visible_workspaces: Vec::new(),
        focused_monitor_id: None,
        wal_warning: None,
        login_item_warning: None,
        ..Default::default()
    }
}

#[test]
fn editor_is_locked_until_an_authoritative_snapshot_arrives() {
    assert!(initial_menu().read_only);
}

// An open menu can outlive its snapshot. The Brain still validates the live
// window identity, but don't forward a selection already known to be stale.
fn app_selection(state: &TrayMenuState, value: &str) -> Option<TrayAction> {
    let token = value.parse::<u64>().ok()?;
    if state.read_only || token == 0 {
        return None;
    }
    state
        .mac
        .by_workspace
        .values()
        .flatten()
        .any(|app| app.token == token && !app.id.is_empty())
        .then_some(TrayAction::AppSettings(token))
}

#[test]
fn paused_app_selection_requires_a_live_authorized_token() {
    let mut state = TrayMenuState::default();
    let value = u64::MAX.to_string();
    state.mac.by_workspace.insert(
        "M".into(),
        vec![TrayApp {
            name: "Music".into(),
            id: "org.example.Music".into(),
            pid: 42,
            count: 1,
            token: u64::MAX,
            floating: false,
            workspace: None,
        }],
    );
    assert_eq!(
        app_selection(&state, &value),
        Some(TrayAction::AppSettings(u64::MAX))
    );
    assert_eq!(app_selection(&state, "42"), None);
    state.read_only = true;
    assert_eq!(app_selection(&state, &value), None);
    state.read_only = false;
    state.mac.by_workspace.clear();
    assert_eq!(app_selection(&state, &value), None);
}

struct TrayTargetIvars {
    state: RefCell<TrayMenuState>,
    secure_input_culprit: RefCell<Option<String>>,
    menu_is_open: Arc<AtomicBool>,
    tcc_modal_open: Arc<AtomicBool>,
    editing: Arc<AtomicBool>,
    on_action: TrayActionSinkFn,
    on_tcc_reset_shutdown: RequestTccResetShutdownFn,
}

define_class!(
    // SAFETY: `TrayMenuTarget` subclasses `NSObject` on the Main Thread with `TrayTargetIvars`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TrayTargetIvars]
    #[name = "AeroGridTrayMenuTarget"]
    struct TrayMenuTarget;

    // SAFETY: `TrayMenuTarget` inherits `NSObjectProtocol` from `NSObject`.
    unsafe impl NSObjectProtocol for TrayMenuTarget {}

    // SAFETY: `TrayMenuTarget` conforms to `NSMenuDelegate` on the Main Thread (`C3`).
    unsafe impl NSMenuDelegate for TrayMenuTarget {
        // SAFETY: `NSMenuDelegate.menuNeedsUpdate:` ObjC callback on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mtm = MainThreadMarker::from(self);
                // Clone snapshot & drop `RefCell` borrows strictly BEFORE calling AppKit (`C3`)!
                let snapshot = self.ivars().state.borrow().clone();
                let secure_culprit = self.ivars().secure_input_culprit.borrow().clone();
                self.rebuild_menu(mtm, menu, &snapshot, secure_culprit.as_deref());
            }));
        }

        // SAFETY: `NSMenuDelegate.menuWillOpen:` ObjC callback on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.ivars().menu_is_open.store(true, Ordering::Release);
            }));
        }

        // SAFETY: `NSMenuDelegate.menuDidClose:` ObjC callback on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.ivars().menu_is_open.store(false, Ordering::Release);
            }));
        }
    }

    impl TrayMenuTarget {
        // SAFETY: AppKit dispatches the retained menu target on main. No borrowed state escapes.
        #[unsafe(method(onEditConfig:))]
        fn edit(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if !self.ivars().state.borrow().read_only {
                    (self.ivars().on_action)(TrayAction::EditConfig);
                }
            }));
        }

        // SAFETY: AppKit supplies the live item on main. Copy its opaque token before
        // checking authorization; no AppKit calls with state borrowed or panic across FFI.
        #[unsafe(method(onAppSettings:))]
        fn app_settings(&self, sender: Option<&NSMenuItem>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(item) = sender else { return };
                let Some(obj) = item.representedObject() else { return };
                let Ok(value) = obj.downcast::<NSString>() else { return };
                let value = value.to_string();
                let action = app_selection(&self.ivars().state.borrow(), &value);
                if let Some(action) = action {
                    (self.ivars().on_action)(action);
                }
            }));
        }

        // SAFETY: Same main-thread target lifetime, with panic containment.
        #[unsafe(method(onExternalEditor:))]
        fn external(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.launch_external_editor()));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onSelectWorkspace:))]
        fn on_select_workspace(&self, sender: Option<&NSMenuItem>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(item) = sender else { return };
                let Some(obj) = item.representedObject() else {
                    return;
                };
                if let Ok(ws_ns) = obj.downcast::<NSString>() {
                    (self.ivars().on_action)(TrayAction::SwitchWorkspace(ws_ns.to_string()));
                }
            }));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onExitMode:))]
        fn on_exit_mode(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.ivars().on_action)(TrayAction::ExitModeToMain);
            }));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onToggleEnable:))]
        fn on_toggle_enable(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.ivars().on_action)(TrayAction::ToggleEnable);
            }));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onReloadConfig:))]
        fn on_reload_config(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.ivars().on_action)(TrayAction::ReloadConfig);
            }));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onRecoverWindows:))]
        fn on_recover_windows(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.ivars().on_action)(TrayAction::RecoverWindows);
            }));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onResetAccessibility:))]
        fn on_reset_accessibility(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(bundle_id) = verified_current_tcc_bundle_id() else {
                    return;
                };
                if self.ivars().tcc_modal_open.swap(true, Ordering::AcqRel) {
                    return;
                }
                let modal_flag = Arc::clone(&self.ivars().tcc_modal_open);
                let cb = Arc::clone(&self.ivars().on_tcc_reset_shutdown);
                // Defer `NSAlert::runModal()` outside `NSMenu` tracking loop (`C2`, `C3`, `#8`).
                DispatchQueue::main().exec_async(move || {
                    let confirmed = MainThreadMarker::new()
                        .is_some_and(|mtm| confirm_tcc_reset_modal(mtm, &bundle_id));
                    modal_flag.store(false, Ordering::Release);
                    if confirmed {
                        cb(bundle_id);
                    }
                });
            }));
        }

        // SAFETY: `NSMenuItem` target-action ObjC selector on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(onQuit:))]
        fn on_quit(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.ivars().on_action)(TrayAction::Quit);
            }));
        }
    }
);

impl TrayMenuTarget {
    fn new(
        mtm: MainThreadMarker,
        menu_is_open: Arc<AtomicBool>,
        on_action: TrayActionSinkFn,
        on_tcc_reset_shutdown: RequestTccResetShutdownFn,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TrayTargetIvars {
            state: RefCell::new(initial_menu()),
            secure_input_culprit: RefCell::new(None),
            menu_is_open,
            tcc_modal_open: Arc::new(AtomicBool::new(false)),
            editing: Arc::new(AtomicBool::new(false)),
            on_action,
            on_tcc_reset_shutdown,
        });
        // SAFETY: Initializes `NSObject` superclass on the Main Thread (`mtm`).
        unsafe { objc2::msg_send![super(this), init] }
    }

    fn launch_external_editor(&self) {
        let ivars = self.ivars();
        let state = ivars.state.borrow();
        if !state.enabled || state.read_only || ivars.editing.swap(true, Ordering::AcqRel) {
            return;
        }
        let details = state.mac.clone();
        drop(state);
        let done = Arc::clone(&ivars.editing);
        let sink = Arc::clone(&ivars.on_action);
        let worker = std::thread::Builder::new()
            .name("config-editor".into())
            .spawn(move || {
                let result = std::env::current_exe().and_then(|exe| {
                    let mut cmd = Command::new(exe);
                    cmd.arg("--mac-config-editor")
                        .arg("external")
                        .arg(if details.explicit {
                            "explicit"
                        } else {
                            "discover"
                        })
                        .arg(if details.native_tabs {
                            "tabs"
                        } else {
                            "normal"
                        })
                        .arg(details.config_path.unwrap_or_default())
                        .stdin(std::process::Stdio::null());
                    tray_status(&cmd)
                });
                done.store(false, Ordering::Release);
                match result {
                    Ok(status) if status.success() => sink(TrayAction::ReloadConfig),
                    Ok(status) if status.code() == Some(1) => (),
                    other => eprintln!("Config editor exited unexpectedly: {other:?}"),
                }
            });
        if let Err(err) = worker {
            ivars.editing.store(false, Ordering::Release);
            eprintln!("Could not launch config editor: {err}");
        }
    }

    fn add_action_item(
        &self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        spec: MenuItemSpec<'_>,
    ) -> Retained<NSMenuItem> {
        let ns_title = NSString::from_str(spec.title);
        // SAFETY: Allocates & initializes an `NSMenuItem` on the Main Thread (`mtm`) with valid selector.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns_title,
                Some(spec.action),
                ns_string!(""),
            )
        };
        // SAFETY: `self` is retained by `MacOsTrayManager` for the full lifetime of the menu
        // and cleared during `teardown()` before drop (`C3`).
        unsafe {
            item.setTarget(Some(self.as_ref()));
            if let Some(rep) = spec.represented {
                let ns_rep = NSString::from_str(rep);
                item.setRepresentedObject(Some(ns_rep.as_ref()));
            }
        }
        item.setEnabled(spec.enabled);
        item.setState(if spec.checked {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&item);
        item
    }

    fn add_disabled_label(mtm: MainThreadMarker, menu: &NSMenu, title: &str) {
        let ns_title = NSString::from_str(title);
        // SAFETY: Allocates & initializes an informational `NSMenuItem` on the Main Thread (`mtm`).
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &ns_title,
                None,
                ns_string!(""),
            )
        };
        item.setEnabled(false);
        menu.addItem(&item);
    }

    fn rebuild_menu(
        &self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        state: &TrayMenuState,
        secure_culprit: Option<&str>,
    ) {
        clear_menu_items_safely(menu);

        // 1. Prominent top escape hatch when trapped in a non-main binding mode (`C3`, `H8`).
        if state.enabled {
            if let Some(ref mode) = state.active_mode {
                if mode != "main" {
                    self.add_action_item(
                        mtm,
                        menu,
                        MenuItemSpec {
                            title: &format!("Exit '{mode}' mode -> main"),
                            action: sel!(onExitMode:),
                            enabled: true,
                            checked: false,
                            represented: None,
                        },
                    );
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                }
            }
        }

        // 2. Active health / Secure Input warnings (read-only informational rows).
        let mut any_warning = false;
        if let Some(culprit) = secure_culprit {
            Self::add_disabled_label(
                mtm,
                menu,
                &format!("Hotkeys paused: Secure Input ({culprit})"),
            );
            any_warning = true;
        }
        if let Some(ref wal) = state.wal_warning {
            Self::add_disabled_label(mtm, menu, &format!("WAL warning: {wal}"));
            any_warning = true;
        }
        if let Some(ref login_warn) = state.login_item_warning {
            Self::add_disabled_label(mtm, menu, login_warn);
            any_warning = true;
        }
        if any_warning {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }

        // 3. Workspaces list.
        Self::add_disabled_label(
            mtm,
            menu,
            &format!(
                "Workspace: {}",
                state.workspace_label(&state.active_workspace)
            ),
        );
        let interactive = state.enabled && !state.read_only;
        let occupied = &state.mac.by_workspace;
        let n = occupied.values().map(Vec::len).max().unwrap_or_default();
        let column = (f64::from(u32::try_from(n).unwrap_or(6)) * 40. + 80.).max(205.);
        let (filled, empty) = grid::partition(state);
        for ws in filled {
            let label = state.workspace_label(ws);
            let is_cur = ws == &state.active_workspace;
            let item = self.add_action_item(
                mtm,
                menu,
                MenuItemSpec {
                    title: &format!("  {label}"),
                    action: sel!(onSelectWorkspace:),
                    enabled: interactive,
                    checked: is_cur,
                    represented: Some(ws),
                },
            );
            if let Some(apps) = occupied.get(ws) {
                item.setAttributedTitle(Some(&workspace_title(&label, apps, column)));
                let summary = apps
                    .iter()
                    .map(|a| format!("{} × {}", app_label(a), a.count))
                    .collect::<Vec<_>>()
                    .join(", ");
                item.setToolTip(Some(&NSString::from_str(&summary)));
                self.add_applications(mtm, menu, &label, apps, state);
            }
        }

        if !empty.is_empty() {
            self.add_empty_workspaces(mtm, menu, &empty, state, interactive);
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        // 4. Operational controls routed strictly via Brain/PlanCoordinator (`C3`).
        self.append_operational_items(mtm, menu, state, interactive);
    }

    fn append_operational_items(
        &self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        state: &TrayMenuState,
        interactive: bool,
    ) {
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "Enabled",
                action: sel!(onToggleEnable:),
                enabled: !state.read_only,
                checked: state.enabled,
                represented: None,
            },
        );
        for (title, action, enabled) in [
            ("Settings…", sel!(onEditConfig:), !state.read_only),
            (
                "Open in Editor",
                sel!(onExternalEditor:),
                interactive && !self.ivars().editing.load(Ordering::Acquire),
            ),
        ] {
            self.add_action_item(
                mtm,
                menu,
                MenuItemSpec {
                    title,
                    action,
                    enabled,
                    checked: false,
                    represented: None,
                },
            );
        }
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "Reload Config",
                action: sel!(onReloadConfig:),
                enabled: interactive,
                checked: false,
                represented: None,
            },
        );
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "Recover Windows",
                action: sel!(onRecoverWindows:),
                enabled: !state.read_only,
                checked: false,
                represented: None,
            },
        );

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let can_reset_tcc = verified_current_tcc_bundle_id().is_some();
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "Reset Accessibility Permission...",
                action: sel!(onResetAccessibility:),
                enabled: can_reset_tcc,
                checked: false,
                represented: None,
            },
        );
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "Quit AeroGrid",
                action: sel!(onQuit:),
                enabled: true,
                checked: false,
                represented: None,
            },
        );
    }
}

#[derive(Clone, Copy)]
struct MenuItemSpec<'a> {
    title: &'a str,
    action: objc2::runtime::Sel,
    enabled: bool,
    checked: bool,
    represented: Option<&'a str>,
}

fn clear_menu_items_safely(menu: &NSMenu) {
    let items = menu.itemArray();
    for idx in 0..items.count() {
        let item = items.objectAtIndex(idx);
        // SAFETY: Clearing weak `target` and `representedObject` before removal avoids dangling
        // pointers during teardown or rebuild (`C3`).
        unsafe {
            item.setTarget(None);
            item.setRepresentedObject(None);
        }
    }
    menu.removeAllItems();
}

/// Returns the current app's bundle ID strictly iff running inside an allowlisted `.app` bundle (`C2`).
#[must_use]
pub(crate) fn verified_current_tcc_bundle_id() -> Option<String> {
    let bundle = NSBundle::mainBundle();
    let path = bundle.bundlePath().to_string();
    let id = bundle.bundleIdentifier()?.to_string();
    validate_tcc_reset_bundle(&id, &path).ok()?;
    Some(id)
}

fn confirm_tcc_reset_modal(mtm: MainThreadMarker, bundle_id: &str) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    // Bring our `LSUIElement` confirmation alert to the front so it never hides behind active windows (`#8`).
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Warning);
    alert.setMessageText(ns_string!("Reset Accessibility Permission?"));
    let info = NSString::from_str(&format!(
        "AeroGrid will first restore all managed windows, reset macOS Accessibility trust strictly for '{bundle_id}', and then quit so you can re-authorize it."
    ));
    alert.setInformativeText(&info);
    let _ = alert.addButtonWithTitle(ns_string!("Restore Windows & Reset"));
    let _ = alert.addButtonWithTitle(ns_string!("Cancel"));
    alert.runModal() == NSAlertFirstButtonReturn
}

/// Runs scoped `/usr/bin/tccutil reset Accessibility <bundle_id>` strictly AFTER clean shutdown
/// confirms `outcome.all_restored()` (`C2`).
pub(crate) fn run_post_restore_tcc_reset(bundle_id: &str) {
    let bundle = NSBundle::mainBundle();
    let bundle_path = bundle.bundlePath().to_string();
    if let Err(reason) = validate_tcc_reset_bundle(bundle_id, &bundle_path) {
        eprintln!("WARN: refusing post-restore TCC reset for '{bundle_id}': {reason}");
        return;
    }
    let mut cmd = Command::new("/usr/bin/tccutil");
    cmd.args(["reset", "Accessibility", bundle_id]);
    match tray_status(&cmd) {
        Ok(status) if status.success() => {
            eprintln!("INFO: reset Accessibility permission for '{bundle_id}'");
        }
        Ok(status) => {
            eprintln!("WARN: /usr/bin/tccutil exited with status {status}");
        }
        Err(err) => {
            eprintln!("WARN: failed to run /usr/bin/tccutil: {err}");
        }
    }
}

/// Main-Thread-confined owner of the `NSStatusItem`, `NSMenu`, and `TrayMenuTarget` (`C3`).
pub(crate) struct MacOsTrayManager {
    status_item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    target: Retained<TrayMenuTarget>,
}

impl std::fmt::Debug for MacOsTrayManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsTrayManager").finish_non_exhaustive()
    }
}

impl MacOsTrayManager {
    #[must_use]
    pub(crate) fn install(
        mtm: MainThreadMarker,
        menu_is_open: Arc<AtomicBool>,
        on_action: TrayActionSinkFn,
        on_tcc_reset_shutdown: RequestTccResetShutdownFn,
    ) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let target = TrayMenuTarget::new(mtm, menu_is_open, on_action, on_tcc_reset_shutdown);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let delegate: &ProtocolObject<dyn NSMenuDelegate> = ProtocolObject::from_ref(&*target);
        menu.setDelegate(Some(delegate));

        if let Some(button) = status_item.button(mtm) {
            button.setTitle(ns_string!("1"));
            button.setToolTip(Some(ns_string!("AeroGrid")));
        }
        status_item.setMenu(Some(&menu));

        Self {
            status_item,
            menu,
            target,
        }
    }

    /// Updates cached menu state and refreshes the menubar button title (`C3`).
    pub(crate) fn update_state(&self, mtm: MainThreadMarker, state: TrayMenuState) {
        let secure_active = self.target.ivars().secure_input_culprit.borrow().is_some();
        let title = tray_label(&state, secure_active);
        *self.target.ivars().state.borrow_mut() = state;
        self.apply_button_title(mtm, title);
    }

    /// Updates the Secure Input culprit indicator shown in the menubar title & menu.
    pub(crate) fn update_secure_input(&self, mtm: MainThreadMarker, culprit: Option<String>) {
        let title = {
            let state = self.target.ivars().state.borrow();
            tray_label(&state, culprit.is_some())
        };
        *self.target.ivars().secure_input_culprit.borrow_mut() = culprit;
        self.apply_button_title(mtm, title);
    }

    fn apply_button_title(
        &self,
        mtm: MainThreadMarker,
        (title, bold): (String, Option<(usize, usize)>),
    ) {
        if let Some(button) = self.status_item.button(mtm) {
            let ns = NSString::from_str(&title);
            let label =
                NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &ns);
            let size = NSFont::systemFontSize();
            let regular = NSFont::systemFontOfSize(size);
            let focused = NSFont::boldSystemFontOfSize(size);
            // SAFETY: Main-thread only, no outstanding RefCell borrows or callbacks.
            // NSFontAttributeName accepts live NSFont objects. Both UTF-16 ranges
            // come from the exact unmodified string and cannot exceed its length.
            unsafe {
                label.addAttribute_value_range(
                    NSFontAttributeName,
                    &regular,
                    NSRange::new(0, ns.len_utf16()),
                );
                if let Some((offset, len)) = bold {
                    label.addAttribute_value_range(
                        NSFontAttributeName,
                        &focused,
                        NSRange::new(offset, len),
                    );
                }
            }
            button.setAttributedTitle(&label);
        }
    }

    /// Detaches delegate, clears weak menu-item targets, and removes the status item cleanly (`C3`, `H2`).
    pub(crate) fn teardown(self) {
        self.menu.setDelegate(None);
        clear_menu_items_safely(&self.menu);
        self.status_item.setMenu(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
    }
}
