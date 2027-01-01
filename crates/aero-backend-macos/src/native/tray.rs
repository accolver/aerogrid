#![allow(unsafe_code)]

//! macOS `NSStatusBar` menubar popover, fallback `NSMenuDelegate`, and safe post-restore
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

use std::cell::{Cell, RefCell};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aero_platform::backend::{TRAY_WARNING_MAX_CHARS, TrayApp, truncate_tray_label};
use aero_platform::{TrayAction, TrayMenuState};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSControl,
    NSControlStateValueOff, NSControlStateValueOn, NSFont, NSFontAttributeName, NSMenu,
    NSMenuDelegate, NSMenuItem, NSPopoverDelegate, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};

use objc2_foundation::{
    NSBundle, NSMutableAttributedString, NSNotification, NSNumber, NSObject, NSObjectProtocol,
    NSRange, NSString, ns_string,
};

mod grid;
mod popover;
#[cfg(feature = "popover-smoke")]
pub mod smoke;

use crate::audio_math::{tray_label, validate_tcc_reset_bundle};
use crate::native::spawn::tray_status;

/// Callback invoked when the user confirms `"Reset Accessibility Permission..."` (`C2`):
/// receives the allowlisted `bundle_id` so shutdown runs clean 6-step restore FIRST and executes
/// `/usr/bin/tccutil reset Accessibility <bundle_id>` ONLY iff `outcome.all_restored()`.
pub(crate) type RequestTccResetShutdownFn = Arc<dyn Fn(String) + Send + Sync>;

/// Callback forwarding non-blocking [`TrayAction`]s to `MacOsEngine`.
pub(crate) type TrayActionSinkFn = Arc<dyn Fn(TrayAction) + Send + Sync>;

/// An odd generation suppresses pointer focus. A probe from before an open/close
/// cycle must stay invalid even after focus tracking resumes.
#[derive(Default)]
pub(crate) struct ProbeGate(AtomicU64);

impl ProbeGate {
    pub(super) fn ticket(&self) -> Option<u64> {
        let generation = self.0.load(Ordering::Acquire);
        (generation.is_multiple_of(2)).then_some(generation)
    }

    pub(super) fn accepts(&self, ticket: u64) -> bool {
        self.ticket() == Some(ticket)
    }

    // Only the main thread changes the presentation generation.
    pub(super) fn set_open(&self, open: bool) {
        let generation = self.0.load(Ordering::Relaxed);
        self.0.store(
            (generation | 1).wrapping_add(u64::from(!open)),
            Ordering::Release,
        );
    }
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

struct TrayTargetIvars {
    state: RefCell<TrayMenuState>,
    secure_input_culprit: RefCell<Option<String>>,
    gate: Arc<ProbeGate>,
    popover: popover::Presentation,
    status_item: Retained<NSStatusItem>,
    fallback: Retained<NSMenu>,
    locked: Cell<bool>,
    asleep: Cell<bool>,
    removed: Cell<bool>,
    tcc_modal_open: Arc<AtomicBool>,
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
                self.ivars().gate.set_open(true);
            }));
        }

        // SAFETY: `NSMenuDelegate.menuDidClose:` ObjC callback on Main Thread; wrapped in `catch_unwind`.
        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.ivars().gate.set_open(false);
            }));
        }
    }

    // SAFETY: AppKit delivers close notifications on the main thread to the retained target.
    unsafe impl NSPopoverDelegate for TrayMenuTarget {
        // SAFETY: No reference escapes the main-thread callback or unwinds into AppKit.
        #[unsafe(method(popoverDidClose:))]
        fn did_close(&self, notification: &NSNotification) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.retain().popover_did_close(notification);
            }));
        }
    }

    impl TrayMenuTarget {
        // SAFETY: Delayed main-runloop call with the retained numeric request ID.
        #[unsafe(method(checkSubmission:))]
        fn check_submission(&self, request: &NSNumber) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.retain().edit_timeout(request.unsignedLongLongValue());
            }));
        }

        // SAFETY: Installed on the status button only. Retain self through nested AppKit calls.
        #[unsafe(method(onStatusClick:))]
        fn status_click(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.retain().toggle_popover();
            }));
        }

        // SAFETY: Main-thread controls use this selector; no borrowed sender escapes.
        #[unsafe(method(onPopoverAction:))]
        fn popover_action(&self, sender: Option<&NSControl>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(control) = sender {
                    self.retain().activate_control(control);
                }
            }));
        }

        // SAFETY: AppKit dispatches the retained menu target on main. No borrowed state escapes.
        #[unsafe(method(onEditConfig:))]
        fn edit(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if !self.ivars().state.borrow().read_only {
                    (self.ivars().on_action)(TrayAction::EditConfig);
                }
            }));
        }

        // SAFETY: AppKit dispatches the retained menu target on main. No borrowed state escapes.
        #[unsafe(method(onOpenAppRules:))]
        fn open_app_rules(&self, _sender: Option<&AnyObject>) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if !self.ivars().state.borrow().read_only {
                    (self.ivars().on_action)(TrayAction::OpenAppRules);
                }
            }));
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
                self.request_accessibility_reset();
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
    fn request_accessibility_reset(&self) {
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
            let confirmed =
                MainThreadMarker::new().is_some_and(|mtm| confirm_tcc_reset_modal(mtm, &bundle_id));
            modal_flag.store(false, Ordering::Release);
            if confirmed {
                cb(bundle_id);
            }
        });
    }

    fn new(
        mtm: MainThreadMarker,
        gate: Arc<ProbeGate>,
        status_item: Retained<NSStatusItem>,
        on_action: TrayActionSinkFn,
        on_tcc_reset_shutdown: RequestTccResetShutdownFn,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TrayTargetIvars {
            state: RefCell::new(initial_menu()),
            secure_input_culprit: RefCell::new(None),
            gate,
            status_item,
            popover: popover::Presentation::default(),
            fallback: NSMenu::new(mtm),
            locked: Cell::new(false),
            asleep: Cell::new(false),
            removed: Cell::new(false),
            tcc_modal_open: Arc::new(AtomicBool::new(false)),
            on_action,
            on_tcc_reset_shutdown,
        });
        // SAFETY: Initializes `NSObject` superclass on the Main Thread (`mtm`).
        unsafe { objc2::msg_send![super(this), init] }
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
        if state.enabled
            && let Some(ref mode) = state.active_mode
            && mode != "main"
        {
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
            let label = truncate_tray_label(&format!("WAL warning: {wal}"), TRAY_WARNING_MAX_CHARS);
            Self::add_disabled_label(mtm, menu, &label);
            any_warning = true;
        }
        if let Some(ref login_warn) = state.login_item_warning {
            let label = truncate_tray_label(login_warn, TRAY_WARNING_MAX_CHARS);
            Self::add_disabled_label(mtm, menu, &label);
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
                // The fallback has no editor. Never show an app icon that switches workspace.
                let summary = apps
                    .iter()
                    .map(|a| format!("{} × {}", app_label(a), a.count))
                    .collect::<Vec<_>>()
                    .join(", ");
                item.setToolTip(Some(&NSString::from_str(&summary)));
            }
        }

        if !empty.is_empty() {
            self.add_empty_workspaces(mtm, menu, &empty, state, interactive);
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        // 4. Operational controls routed strictly via Brain/PlanCoordinator (`C3`).
        self.append_operational_items(mtm, menu, state);
    }

    fn append_operational_items(
        &self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        state: &TrayMenuState,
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
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "Settings…",
                action: sel!(onEditConfig:),
                enabled: !state.read_only,
                checked: false,
                represented: None,
            },
        );
        self.add_action_item(
            mtm,
            menu,
            MenuItemSpec {
                title: "App Rules…",
                action: sel!(onOpenAppRules:),
                enabled: !state.read_only,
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
        gate: Arc<ProbeGate>,
        on_action: TrayActionSinkFn,
        on_tcc_reset_shutdown: RequestTccResetShutdownFn,
    ) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let target = TrayMenuTarget::new(mtm, gate, status_item, on_action, on_tcc_reset_shutdown);
        let menu = &target.ivars().fallback;
        menu.setAutoenablesItems(false);
        let delegate: &ProtocolObject<dyn NSMenuDelegate> = ProtocolObject::from_ref(&*target);
        menu.setDelegate(Some(delegate));

        let status = &target.ivars().status_item;
        if let Some(button) = status.button(mtm) {
            // A status item with an attached menu ignores its button's action.
            status.setMenu(None);
            button.setTitle(ns_string!("1"));
            button.setToolTip(Some(ns_string!("AeroGrid")));
            // SAFETY: Main-thread target retained until button detachment in teardown.
            unsafe {
                button.setTarget(Some(target.as_ref()));
                button.setAction(Some(sel!(onStatusClick:)));
            }
        } else {
            status.setMenu(Some(menu));
        }
        Self { target }
    }

    pub(super) fn set_screen_locked(&self, locked: bool) {
        self.target.ivars().locked.set(locked);
        if locked {
            self.target.dismiss();
        }
    }

    pub(super) fn set_display_asleep(&self, asleep: bool) {
        self.target.ivars().asleep.set(asleep);
        if asleep {
            self.target.dismiss();
        }
    }

    /// Updates cached menu state and refreshes the menubar button title (`C3`).
    pub(crate) fn update_state(&self, mtm: MainThreadMarker, state: TrayMenuState) {
        if *self.target.ivars().state.borrow() == state {
            return;
        }
        let secure_active = self.target.ivars().secure_input_culprit.borrow().is_some();
        let title = tray_label(&state, secure_active);
        *self.target.ivars().state.borrow_mut() = state;
        self.target.refresh();
        self.apply_button_title(mtm, title);
    }

    /// Updates the Secure Input culprit indicator shown in the menubar title & menu.
    pub(crate) fn update_secure_input(&self, mtm: MainThreadMarker, culprit: Option<String>) {
        let title = {
            let state = self.target.ivars().state.borrow();
            tray_label(&state, culprit.is_some())
        };
        *self.target.ivars().secure_input_culprit.borrow_mut() = culprit;
        self.target.refresh();
        self.apply_button_title(mtm, title);
    }

    fn apply_button_title(
        &self,
        mtm: MainThreadMarker,
        (title, bold): (String, Option<(usize, usize)>),
    ) {
        if let Some(button) = self.target.ivars().status_item.button(mtm) {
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
    pub(crate) fn teardown(&self) {
        let ivars = self.target.ivars();
        ivars.removed.set(true);
        self.target.dismiss();
        if let Some(button) = ivars
            .status_item
            .button(MainThreadMarker::from(&*self.target))
        {
            // SAFETY: Detach on main before releasing the manager's strong target reference.
            unsafe {
                button.setAction(None);
                button.setTarget(None);
            }
        }
        ivars.fallback.setDelegate(None);
        clear_menu_items_safely(&ivars.fallback);
        ivars.status_item.setMenu(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&ivars.status_item);
    }
}
