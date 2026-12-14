#![allow(unsafe_code)]

//! macOS 2× Retina `NSStatusBar` menubar tray, lazy `NSMenuDelegate`, and safe post-restore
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

use aero_platform::{TrayAction, TrayMenuState};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSBitmapImageRep,
    NSControlStateValueOff, NSControlStateValueOn, NSDeviceRGBColorSpace, NSImage, NSMenu,
    NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSBundle, NSObject, NSObjectProtocol, NSString, ns_string};

use crate::audio_math::{format_tray_button_title, validate_tcc_reset_bundle};
use crate::native::ffi::configure_child_default_signals;

/// Callback invoked when the user confirms `"Reset Accessibility Permission..."` (`C2`):
/// receives the allowlisted `bundle_id` so shutdown runs clean 6-step restore FIRST and executes
/// `/usr/bin/tccutil reset Accessibility <bundle_id>` ONLY iff `outcome.all_restored()`.
pub(crate) type RequestTccResetShutdownFn = Arc<dyn Fn(String) + Send + Sync>;

/// Callback forwarding non-blocking [`TrayAction`]s to `MacOsEngine`.
pub(crate) type TrayActionSinkFn = Arc<dyn Fn(TrayAction) + Send + Sync>;

struct TrayTargetIvars {
    state: RefCell<TrayMenuState>,
    secure_input_culprit: RefCell<Option<String>>,
    menu_is_open: Arc<AtomicBool>,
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
            state: RefCell::new(TrayMenuState {
                enabled: true,
                read_only: false,
                active_mode: Some("main".to_owned()),
                active_workspace: "1".to_owned(),
                workspaces: vec!["1".to_owned()],
                focused_monitor_id: None,
                wal_warning: None,
                login_item_warning: None,
            }),
            secure_input_culprit: RefCell::new(None),
            menu_is_open,
            tcc_modal_open: Arc::new(AtomicBool::new(false)),
            on_action,
            on_tcc_reset_shutdown,
        });
        // SAFETY: Initializes `NSObject` superclass on the Main Thread (`mtm`).
        unsafe { objc2::msg_send![super(this), init] }
    }

    fn add_action_item(&self, mtm: MainThreadMarker, menu: &NSMenu, spec: MenuItemSpec<'_>) {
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
        Self::add_disabled_label(mtm, menu, &format!("Workspace: {}", state.active_workspace));
        let interactive = state.enabled && !state.read_only;
        for ws in &state.workspaces {
            let is_cur = ws == &state.active_workspace;
            self.add_action_item(
                mtm,
                menu,
                MenuItemSpec {
                    title: &format!("  {ws}"),
                    action: sel!(onSelectWorkspace:),
                    enabled: interactive,
                    checked: is_cur,
                    represented: Some(ws),
                },
            );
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
    configure_child_default_signals(&mut cmd);
    match cmd.status() {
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

/// Synthesizes a crisp 2× Retina (`36×36` px -> `18×18` pt) template tiling-grid menubar icon (`C3`).
fn build_retina_template_icon() -> Option<Retained<NSImage>> {
    const PX: isize = 36;
    const BYTES_PER_ROW: isize = PX * 4;
    // SAFETY: Allocates an RGBA 8-bpc 36×36 `NSBitmapImageRep` with NULL `planes` so AppKit owns
    // and frees the pixel buffer safely.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            PX,
            PX,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            BYTES_PER_ROW,
            32,
        )
    }?;

    let raw = rep.bitmapData();
    if raw.is_null() {
        return None;
    }
    // SAFETY: Slice covers exact initialized RGBA pixel buffer (`36 * 36 * 4` bytes).
    let buf = unsafe { std::slice::from_raw_parts_mut(raw, (PX * BYTES_PER_ROW) as usize) };
    buf.fill(0);

    // Draw crisp 2×2 AeroGrid asymmetric tiling panes inside 36×36 px with 4px outer margin & 3px gutters.
    let mut fill_rect = |x0: usize, y0: usize, w: usize, h: usize| {
        for y in y0..(y0 + h).min(36) {
            for x in x0..(x0 + w).min(36) {
                let off = (y * 36 + x) * 4;
                buf[off] = 0;
                buf[off + 1] = 0;
                buf[off + 2] = 0;
                buf[off + 3] = 255;
            }
        }
    };
    // Left master pane + two stacked right panes.
    fill_rect(4, 5, 13, 26);
    fill_rect(20, 5, 12, 11);
    fill_rect(20, 19, 12, 12);

    let img = NSImage::initWithSize(NSImage::alloc(), CGSize::new(18.0, 18.0));
    img.addRepresentation(&rep);
    img.setTemplate(true);
    img.setAccessibilityDescription(Some(ns_string!("AeroGrid")));
    Some(img)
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
            if let Some(img) = build_retina_template_icon() {
                button.setImage(Some(&img));
            }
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
        let title = format_tray_button_title(&state, secure_active);
        *self.target.ivars().state.borrow_mut() = state;
        self.apply_button_title(mtm, &title);
    }

    /// Updates the Secure Input culprit indicator shown in the menubar title & menu.
    pub(crate) fn update_secure_input(&self, mtm: MainThreadMarker, culprit: Option<String>) {
        let title = {
            let state = self.target.ivars().state.borrow();
            format_tray_button_title(&state, culprit.is_some())
        };
        *self.target.ivars().secure_input_culprit.borrow_mut() = culprit;
        self.apply_button_title(mtm, &title);
    }

    fn apply_button_title(&self, mtm: MainThreadMarker, title: &str) {
        if let Some(button) = self.status_item.button(mtm) {
            let ns = NSString::from_str(title);
            button.setTitle(&ns);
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
