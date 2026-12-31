//! Workspace and application controls for the macOS status menu.
use super::{MenuItemSpec, TrayActionSinkFn, TrayApp, TrayMenuTarget, app_label};
use aero_platform::{TrayAction, TrayMenuState};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
    rc::Retained, runtime::AnyObject, sel,
};
use objc2_app_kit::{
    NSAnimatablePropertyContainer, NSAnimationContext, NSBezelStyle, NSButton, NSButtonType,
    NSControlStateValueOn, NSEvent, NSLineBreakMode, NSMenu, NSMenuItem, NSTrackingArea,
    NSTrackingAreaOptions as Tracking, NSView, NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSObjectProtocol, NSString};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

const COLUMNS: u8 = 5;
const STEP: f64 = 52.;
const HEIGHT: f64 = 32.;
const REST: f64 = 0.78;

pub(super) fn partition(state: &TrayMenuState) -> (Vec<&String>, Vec<&String>) {
    state.workspaces.iter().partition(|ws| {
        state
            .mac
            .by_workspace
            .get(*ws)
            .is_some_and(|apps| !apps.is_empty())
    })
}

struct CellAction {
    name: String,
    send: TrayActionSinkFn,
}

define_class!(
    // SAFETY: AppKit owns this NSButton on the main thread. Ivars contain only owned values.
    #[unsafe(super(NSButton))]
    #[thread_kind = MainThreadOnly]
    #[ivars = CellAction]
    #[name = "AeroGridWorkspaceButton"]
    struct WorkspaceButton;

    // SAFETY: Inherited NSButton conformance.
    unsafe impl NSObjectProtocol for WorkspaceButton {}

    impl WorkspaceButton {
        // SAFETY: AppKit tracking on main. The event is unused and no panic escapes.
        #[unsafe(method(mouseEntered:))]
        fn enter(&self, _event: Option<&NSEvent>) {
            let _ = catch_unwind(AssertUnwindSafe(|| self.fade(1.)));
        }

        // SAFETY: Same tracking lifetime and panic boundary as mouseEntered:.
        #[unsafe(method(mouseExited:))]
        fn exit(&self, _event: Option<&NSEvent>) {
            let _ = catch_unwind(AssertUnwindSafe(|| self.fade(REST)));
        }

        // SAFETY: Main-thread self-target action. Retain all inputs across menu dismissal.
        #[unsafe(method(chooseWorkspace:))]
        fn choose(&self, _sender: Option<&AnyObject>) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let button = self.retain();
                if !button.isEnabled() { return; }
                let Some(item) = button.enclosingMenuItem() else { return };
                // SAFETY: Live enclosing item on main. Retain its menu before any callout.
                let Some(menu) = (unsafe { item.menu() }) else { return };
                let send = Arc::clone(&button.ivars().send);
                let action = TrayAction::SwitchWorkspace(button.ivars().name.clone());
                menu.cancelTracking();
                send(action);
            }));
        }
    }
);

impl WorkspaceButton {
    fn fade(&self, alpha: f64) {
        if !self.isEnabled() {
            return;
        }
        if NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion() {
            self.setAlphaValue(alpha);
        } else {
            NSAnimationContext::beginGrouping();
            NSAnimationContext::currentContext().setDuration(0.12);
            let view: &NSView = self;
            view.animator().setAlphaValue(alpha);
            NSAnimationContext::endGrouping();
        }
    }

    fn make(
        mtm: MainThreadMarker,
        frame: CGRect,
        action: CellAction,
        label: &str,
        current: bool,
        enabled: bool,
    ) -> Retained<Self> {
        let name = NSString::from_str(&action.name);
        let allocated = Self::alloc(mtm).set_ivars(action);
        // SAFETY: Main-thread designated NSButton initializer consumes the allocation once.
        let button: Retained<Self> = unsafe { msg_send![super(allocated), initWithFrame: frame] };
        button.setTitle(&name);
        button.setToolTip(Some(&NSString::from_str(label)));
        button.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        button.setButtonType(NSButtonType::PushOnPushOff);
        button.setBezelStyle(NSBezelStyle::AccessoryBarAction);
        if current {
            button.setState(NSControlStateValueOn);
        }
        button.setEnabled(enabled);
        if enabled {
            button.setAlphaValue(REST);
            // SAFETY: The main-thread button owns its tracking area and is its own
            // weak target. All three selectors above guard against unwinding.
            unsafe {
                button.setTarget(Some(button.as_ref()));
                button.setAction(Some(sel!(chooseWorkspace:)));
                let area = NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    CGRect::ZERO,
                    Tracking::MouseEnteredAndExited
                        | Tracking::ActiveAlways
                        | Tracking::InVisibleRect,
                    Some(button.as_ref()),
                    None,
                );
                button.addTrackingArea(&area);
            }
        }
        button
    }
}

fn submenu(mtm: MainThreadMarker, parent: &NSMenu, title: &str, enabled: bool) -> Retained<NSMenu> {
    let heading = NSMenuItem::new(mtm);
    heading.setTitle(&NSString::from_str(title));
    let list = NSMenu::new(mtm);
    list.setAutoenablesItems(false);
    heading.setSubmenu(Some(&list));
    heading.setEnabled(enabled);
    parent.addItem(&heading);
    list
}

impl TrayMenuTarget {
    pub(super) fn add_applications(
        &self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        workspace: &str,
        apps: &[TrayApp],
        state: &TrayMenuState,
    ) {
        let list = submenu(mtm, menu, &format!("Applications on {workspace}"), true);
        for app in apps {
            let name = app_label(app);
            let title = if app.count > 1 {
                format!("{name} ×{}", app.count)
            } else {
                name
            };
            if state.read_only || app.token == 0 || app.id.is_empty() {
                Self::add_disabled_label(mtm, &list, &title);
                continue;
            }
            let choices = submenu(mtm, &list, &title, true);
            let token = app.token.to_string();
            let destination = app.workspace.as_deref().map_or_else(
                || "Current workspace".to_owned(),
                |ws| state.workspace_label(ws),
            );
            for (title, checked) in [
                ("Start floating…", app.floating),
                (&format!("Open on {destination}…"), app.workspace.is_some()),
            ] {
                self.add_action_item(
                    mtm,
                    &choices,
                    MenuItemSpec {
                        title,
                        action: sel!(onAppSettings:),
                        enabled: true,
                        checked,
                        represented: Some(&token),
                    },
                );
            }
        }
    }

    pub(super) fn add_empty_workspaces(
        &self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        names: &[&String],
        state: &TrayMenuState,
        enabled: bool,
    ) {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let list = submenu(mtm, menu, "Empty workspaces", enabled);

        // One item per row lets AppKit scroll tall menus without clipping a large view.
        for row in names.chunks(usize::from(COLUMNS)) {
            let item = NSMenuItem::new(mtm);
            let view = NSView::initWithFrame(
                NSView::alloc(mtm),
                CGRect::new(
                    CGPoint::ZERO,
                    CGSize::new(STEP * f64::from(COLUMNS) + 16., HEIGHT),
                ),
            );
            let mut x = 10.;
            for &name in row {
                let current = name == &state.active_workspace;
                let label = state.workspace_label(name);
                self.add_action_item(
                    mtm,
                    &list,
                    MenuItemSpec {
                        title: &label,
                        action: sel!(onSelectWorkspace:),
                        enabled,
                        checked: current,
                        represented: Some(name),
                    },
                );
                let frame = CGRect::new(CGPoint::new(x, 2.), CGSize::new(STEP - 4., HEIGHT - 4.));
                let action = CellAction {
                    name: name.clone(),
                    send: Arc::clone(&self.ivars().on_action),
                };
                let button = WorkspaceButton::make(mtm, frame, action, &label, current, enabled);
                view.addSubview(&button);
                x += STEP;
            }
            item.setView(Some(&view));
            item.setEnabled(enabled);
            menu.addItem(&item);
        }
    }
}

#[test]
fn groups_by_membership_without_losing_order_or_partial_rows() {
    use aero_platform::backend::TrayApp;
    let mut state = TrayMenuState {
        workspaces: ["B", "A", "C", "D", "E", "F", "G", "開発"]
            .map(String::from)
            .to_vec(),
        ..Default::default()
    };
    let app = TrayApp {
        name: "Test".into(),
        id: "test".into(),
        pid: 1,
        count: 1,
        token: 1,
        floating: false,
        workspace: None,
    };
    assert_eq!(partition(&state).1.len(), 8);
    state.mac.by_workspace.insert("B".into(), vec![]);
    for name in ["G", "A", "stale"] {
        state
            .mac
            .by_workspace
            .insert(name.into(), vec![app.clone()]);
    }
    let (filled, empty) = partition(&state);
    assert_eq!(filled, ["A", "G"]);
    let rows = empty.chunks(usize::from(COLUMNS)).collect::<Vec<_>>();
    assert_eq!(rows[0], ["B", "C", "D", "E", "F"]);
    assert_eq!(rows[1], ["開発"]);
    state.workspaces = vec!["G".into()];
    assert_eq!(partition(&state).1.len(), 0);
}
