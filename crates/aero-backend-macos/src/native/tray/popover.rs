//! Main-thread presentation, focus and lifetime of the status-item popover.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use aero_platform::{TrayAction, backend::TrayRuleStatus};
use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, sel};
use objc2_app_kit::{
    NSApplication, NSControl, NSEvent, NSEventMask, NSEventModifierFlags, NSPopover,
    NSPopoverBehavior, NSView, NSViewController, NSWindow,
};
use objc2_foundation::{
    NSNotification, NSNumber, NSObject, NSObjectNSDelayedPerforming, NSPoint, NSRectEdge,
};

use super::{TrayMenuTarget, verified_current_tcc_bundle_id};
use model::{Action, Effect, Model, Row};

mod model;
mod view;

struct Tags<T> {
    first: isize,
    actions: Vec<T>,
}

impl<T> Default for Tags<T> {
    fn default() -> Self {
        Self {
            first: 1,
            actions: Vec::new(),
        }
    }
}

impl<T> Tags<T> {
    fn first(&self) -> isize {
        self.first
    }

    fn action(&self, tag: isize) -> Option<&T> {
        self.actions
            .get(usize::try_from(tag.checked_sub(self.first)?).ok()?)
    }

    fn install(&mut self, actions: Vec<T>) {
        self.actions = actions;
    }

    fn clear(&mut self) -> std::ops::Range<isize> {
        let start = self.first;
        self.first = start.saturating_add_unsigned(self.actions.len());
        self.actions.clear();
        start..self.first
    }
}

fn tab_index(current: Option<usize>, len: usize, reverse: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(if reverse {
        current.and_then(|i| i.checked_sub(1)).unwrap_or(len - 1)
    } else {
        current.map_or(0, |i| (i + 1) % len)
    })
}

#[derive(Default)]
pub(super) struct Presentation {
    model: RefCell<Model>,
    panel: RefCell<Option<Rc<Panel>>>,
    tags: RefCell<Tags<Action>>,
    anchors: RefCell<FocusAnchors>,
    pending: Cell<Option<(u64, u64)>>,
    rendering: Cell<bool>,
    dirty: Cell<bool>,
}

/// Restore the opener of the layer that actually disappeared. In particular,
/// an app chosen from overflow no longer has a visible icon when it collapses.
#[derive(Default)]
struct FocusAnchors {
    editor: Option<Action>,
    chooser: Option<Action>,
    overflow: Option<Action>,
}

impl FocusAnchors {
    fn from_rows(rows: &[Row]) -> Self {
        let mut anchors = Self::default();
        let mut selected = None;
        let mut overflow = None;
        for row in rows {
            match row {
                Row::Workspace {
                    apps,
                    overflow: more,
                    ..
                } => {
                    selected = apps
                        .iter()
                        .find(|(_, selected, _)| *selected)
                        .and_then(|(_, _, action)| action.clone());
                    overflow.clone_from(more);
                }
                Row::Editor { .. } => {
                    anchors.editor = selected.take().or_else(|| overflow.clone());
                    anchors.overflow.clone_from(&overflow);
                }
                Row::Choices(choices) => {
                    anchors.chooser = match choices.first() {
                        Some((_, _, Action::Destination(intent, _))) => {
                            Some(Action::Choose(intent.clone()))
                        }
                        _ => overflow.clone(),
                    };
                }
                _ => {}
            }
        }
        anchors
    }

    fn restore_index(&self, preferred: Option<&Action>, next: &Self, actions: &[Action]) -> usize {
        [preferred, next.editor.as_ref(), self.overflow.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|target| actions.iter().position(|action| action == target))
            .unwrap_or_default()
    }
}

struct Panel {
    popover: Retained<NSPopover>,
    // Keep the controller's view installed while replacing only its child.
    host: Retained<NSView>,
    monitor: Retained<AnyObject>,
    max_height: f64,
}

impl Panel {
    fn control(&self, tag: isize) -> Option<Retained<NSControl>> {
        self.host.viewWithTag(tag)?.downcast().ok()
    }

    fn focus(&self, tag: isize, reveal: bool) {
        let Some(window) = self.host.window() else {
            return;
        };
        let Some(control) = self.control(tag) else {
            return;
        };
        window.makeFirstResponder(Some(&control));
        if reveal {
            control.scrollRectToVisible(control.bounds());
        }
    }

    fn detach(&self, tags: std::ops::Range<isize>) {
        for tag in tags {
            if let Some(control) = self.control(tag) {
                // SAFETY: Live controls on main. Invalidate the weak target before removing
                // their parent, after the controller has already retired all action tags.
                unsafe {
                    control.setAction(None);
                    control.setTarget(None);
                }
            }
        }
    }
}

impl TrayMenuTarget {
    fn panel(&self) -> Option<Rc<Panel>> {
        self.ivars().popover.panel.borrow().clone()
    }

    fn available(&self) -> bool {
        let iv = self.ivars();
        !iv.removed.get()
            && !iv.locked.get()
            && !iv.asleep.get()
            && !iv.state.borrow().mac.locked
            && !iv.tcc_modal_open.load(Ordering::Acquire)
    }

    pub(super) fn toggle_popover(&self) {
        if self.panel().is_some() || !self.available() {
            self.dismiss();
            return;
        }
        self.ivars().gate.set_open(true);
        if !catch_unwind(AssertUnwindSafe(|| self.present())).unwrap_or(false) {
            self.fallback();
        }
    }

    fn fallback(&self) {
        self.dismiss();
        if self.available()
            && let Some(button) = self
                .ivars()
                .status_item
                .button(MainThreadMarker::from(self))
        {
            // Fail safely to the old operational menu without attaching it permanently:
            // a subsequent click must still retry the popover.
            self.ivars()
                .fallback
                .popUpMenuPositioningItem_atLocation_inView(None, NSPoint::ZERO, Some(&button));
            self.ivars().gate.set_open(false);
        }
    }

    fn present(&self) -> bool {
        let mtm = MainThreadMarker::from(self);
        let Some(button) = self.ivars().status_item.button(mtm) else {
            return false;
        };
        let Some(screen) = button.window().and_then(|w| w.screen()) else {
            return false;
        };
        let max_height = screen.visibleFrame().size.height - 24.;
        if !max_height.is_finite() || max_height <= 0. {
            return false;
        }
        let host = NSView::new(mtm);
        let controller = NSViewController::new(mtm);
        controller.setView(&host);
        let popover = NSPopover::new(mtm);
        popover.setBehavior(NSPopoverBehavior::Transient);
        popover.setAnimates(false);
        popover.setContentViewController(Some(&controller));
        popover.setDelegate(Some(ProtocolObject::from_ref(self)));
        let Some(monitor) = self.key_monitor() else {
            return false;
        };
        let panel = Rc::new(Panel {
            popover,
            host,
            monitor,
            max_height,
        });
        *self.ivars().popover.panel.borrow_mut() = Some(Rc::clone(&panel));
        self.refresh();
        let visible = button.visibleRect().size;
        if self.panel().is_none()
            || !controller.isViewLoaded()
            || controller.viewIfLoaded().is_none()
            || panel.host.subviews().count() == 0
            || visible.width <= 0.
            || visible.height <= 0.
            || button.isHiddenOrHasHiddenAncestor()
            || !button.window().is_some_and(|window| window.isVisible())
        {
            return false;
        }
        let edge = if button.isFlipped() {
            NSRectEdge::MaxY
        } else {
            NSRectEdge::MinY
        };
        panel
            .popover
            .showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, edge);
        // With animations disabled an invalid anchor can still make show a no-op.
        if !panel.popover.isShown() {
            return false;
        }
        let Some(window) = panel.host.window() else {
            return false;
        };
        // Accessory applications need explicit activation to receive local key events.
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
        window.makeKeyWindow();
        let first = self.ivars().popover.tags.borrow().first();
        panel.focus(first, false);
        true
    }

    pub(super) fn popover_did_close(&self, notification: &NSNotification) {
        if let Some(panel) = self.panel()
            && notification.object().is_some_and(|object| {
                std::ptr::eq::<AnyObject>(&raw const *object, panel.popover.as_ref())
            })
        {
            self.dismiss();
        }
    }

    pub(super) fn dismiss(&self) {
        let iv = self.ivars();
        let ui = &iv.popover;
        let panel = ui.panel.take();
        let tags = ui.tags.borrow_mut().clear();
        ui.model.borrow_mut().reset();
        ui.anchors.take();
        iv.gate.set_open(false);
        // Dismissal preserves the outstanding gesture. Its deadline must outlive
        // this presentation in case the action or its feedback never arrives.
        if iv.removed.get() {
            self.cancel_timeout();
        }
        if let Some(panel) = panel {
            panel.popover.setDelegate(None);
            // SAFETY: This monitor belongs to this presentation, removed exactly once on main.
            unsafe {
                NSEvent::removeMonitor(&panel.monitor);
            }
            panel.detach(tags);
            if panel.popover.isShown() {
                panel.popover.close();
            }
        } else {
            iv.fallback.cancelTracking();
        }
    }

    fn cancel_timeout(&self) {
        self.ivars().popover.pending.set(None);
        // SAFETY: The main-thread target only schedules checkSubmission:.
        // No Rust borrows or AppKit references span cancellation.
        unsafe { NSObject::cancelPreviousPerformRequestsWithTarget(self.as_ref()) };
    }

    #[cfg(feature = "popover-smoke")]
    pub(super) fn pending_submission(&self) -> Option<(u64, u64)> {
        self.ivars().popover.pending.get()
    }

    pub(super) fn refresh(&self) {
        let iv = self.ivars();
        let ui = &iv.popover;
        let terminal = {
            let state = iv.state.borrow();
            ui.model.borrow_mut().reconcile(&state);
            state.mac.rule_feedback.as_ref().is_some_and(|reply| {
                ui.pending.get() == Some((reply.request_id, reply.token))
                    && reply.status != TrayRuleStatus::Saving
            })
        };
        if terminal {
            self.cancel_timeout();
        }
        if !self.available() {
            self.dismiss();
            return;
        }
        self.render(None);
    }

    fn render(&self, mut preferred: Option<Action>) {
        let ui = &self.ivars().popover;
        if ui.rendering.replace(true) {
            ui.dirty.set(true);
            return;
        }
        while let Some(panel) = self.panel() {
            ui.dirty.set(false);
            let rendered = catch_unwind(AssertUnwindSafe(|| {
                self.render_panel(&panel, preferred.take().as_ref())
            }));
            if !rendered.unwrap_or(false) {
                self.dismiss();
                break;
            }
            if !ui.dirty.get() {
                break;
            }
        }
        ui.rendering.set(false);
    }

    fn render_panel(&self, panel: &Panel, preferred: Option<&Action>) -> bool {
        let iv = self.ivars();
        let ui = &iv.popover;
        let old = panel.host.subviews().firstObject();
        let offset = old.as_deref().map_or(0., view::scroll_offset);
        let focused = preferred.cloned().or_else(|| {
            let control = panel
                .host
                .window()?
                .firstResponder()?
                .downcast::<NSControl>()
                .ok()?;
            let tag = control.tag();
            ui.tags.borrow().action(tag).cloned()
        });
        let retired = ui.tags.borrow_mut().clear();
        panel.detach(retired);
        let can_reset = verified_current_tcc_bundle_id().is_some();
        let rows = {
            let state = iv.state.borrow();
            ui.model.borrow().rows(
                &state,
                iv.secure_input_culprit.borrow().as_deref(),
                can_reset,
            )
        };
        let first = ui.tags.borrow().first();
        if first == isize::MAX {
            return false;
        }
        let (root, actions, offset) = view::render(
            MainThreadMarker::from(self),
            &rows,
            self.as_ref(),
            sel!(onPopoverAction:),
            first,
            panel.max_height,
            (offset, preferred),
        );
        let size = root.frame().size;
        if !size.width.is_finite()
            || size.width <= 0.
            || !size.height.is_finite()
            || size.height <= 0.
            || size.height > panel.max_height
            || first.checked_add_unsigned(actions.len()).is_none()
            || self.panel().is_none()
        {
            return false;
        }
        let anchors = FocusAnchors::from_rows(&rows);
        let index = ui
            .anchors
            .borrow()
            .restore_index(focused.as_ref(), &anchors, &actions);
        ui.anchors.replace(anchors);
        ui.tags.borrow_mut().install(actions);
        panel.host.setFrameSize(size);
        if let Some(old) = old {
            panel.host.replaceSubview_with(&old, &root);
        } else {
            panel.host.addSubview(&root);
        }
        panel.popover.setContentSize(size);
        panel.focus(first.saturating_add_unsigned(index), false);
        view::restore_scroll(&root, offset);
        true
    }

    pub(super) fn activate_control(&self, control: &NSControl) {
        let ui = &self.ivars().popover;
        if !control.isEnabled() || !self.available() || ui.rendering.get() {
            return;
        }
        let tag = control.tag();
        if !self
            .panel()
            .and_then(|panel| panel.control(tag))
            .is_some_and(|live| std::ptr::eq(&raw const *live, control))
        {
            return;
        }
        let Some(action) = ui.tags.borrow().action(tag).cloned() else {
            return;
        };
        let preferred = if matches!(action, Action::Close(_)) {
            ui.anchors.borrow().editor.clone()
        } else {
            Some(action.clone())
        };
        let effect = ui
            .model
            .borrow_mut()
            .activate(action, &self.ivars().state.borrow());
        self.apply_effect(effect, preferred);
    }

    fn apply_effect(&self, effect: Effect, preferred: Option<Action>) {
        match effect {
            Effect::Render => self.render(preferred),
            Effect::Close => self.dismiss(),
            Effect::Dispatch(action) => {
                self.dismiss();
                (self.ivars().on_action)(action);
            }
            Effect::Submit(action) => {
                let TrayAction::EditAppRule(ref edit) = action else {
                    return;
                };
                let request = NSNumber::numberWithUnsignedLongLong(edit.request_id);
                self.ivars()
                    .popover
                    .pending
                    .set(Some((edit.request_id, edit.token)));
                // SAFETY: Typed NSNumber argument retained with the target on the main run
                // loop until checkSubmission: runs or teardown cancels the UI timeout.
                unsafe {
                    self.performSelector_withObject_afterDelay(
                        sel!(checkSubmission:),
                        Some(request.as_ref()),
                        5.,
                    );
                }
                (self.ivars().on_action)(action);
                self.render(preferred);
            }
            Effect::ResetAccessibility => {
                self.dismiss();
                self.request_accessibility_reset();
            }
        }
    }

    pub(super) fn edit_timeout(&self, request: u64) {
        let ui = &self.ivars().popover;
        if ui
            .pending
            .get()
            .is_some_and(|(pending, _)| pending == request)
        {
            ui.pending.set(None);
            ui.model.borrow_mut().timeout(request);
            self.refresh();
        }
    }

    fn key_monitor(&self) -> Option<Retained<AnyObject>> {
        let weak = Weak::new(self);
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            let handled = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: AppKit supplies a live key-down event for this synchronous main-thread callback.
                let event = unsafe { event.as_ref() };
                weak.load().is_some_and(|target| target.key_down(event))
            }))
            .unwrap_or(false);
            if handled {
                std::ptr::null_mut()
            } else {
                event.as_ptr()
            }
        });
        // SAFETY: Main-thread local monitor copies the block; callback only returns its original
        // event or nil, retains the weak target during delivery and catches Rust panics.
        unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                // SAST-ALLOW(macos-global-key-monitor): Local AppKit delivery only. key_down rejects every window except the key popover before reading keys; dismissal removes the monitor.
                NSEventMask::KeyDown, // nosemgrep: aerospace.rust.macos-global-key-monitor
                &handler,
            )
        }
    }

    fn key_down(&self, event: &NSEvent) -> bool {
        let Some(panel) = self.panel() else {
            return false;
        };
        let Some(window) = panel.host.window() else {
            return false;
        };
        if !window.isKeyWindow() || event.windowNumber() != window.windowNumber() {
            return false;
        }
        let flags = event.modifierFlags();
        if flags.contains(NSEventModifierFlags::Command)
            && !flags.intersects(
                NSEventModifierFlags::Control
                    | NSEventModifierFlags::Option
                    | NSEventModifierFlags::Shift,
            )
            && event
                .charactersIgnoringModifiers()
                .is_some_and(|key| key.to_string() == ",")
        {
            let settings = {
                let tags = self.ivars().popover.tags.borrow();
                tags.actions.iter().position(|action| {
                    matches!(action, Action::Command(command) if **command == TrayAction::EditConfig)
                })
                    .and_then(|index| tags.first().checked_add_unsigned(index))
            };
            if let Some(control) = settings.and_then(|tag| panel.control(tag)) {
                self.activate_control(&control);
                return true;
            }
        }
        if flags.intersects(
            NSEventModifierFlags::Control
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Command,
        ) {
            return false;
        }
        let ui = &self.ivars().popover;
        match event.keyCode() {
            53 => {
                if !event.isARepeat() {
                    let effect = ui.model.borrow_mut().escape();
                    let preferred = {
                        let anchors = ui.anchors.borrow();
                        anchors
                            .chooser
                            .as_ref()
                            .or(anchors.editor.as_ref())
                            .cloned()
                    };
                    self.apply_effect(effect, preferred);
                }
            }
            48 => self.tab(&panel, &window, flags.contains(NSEventModifierFlags::Shift)),
            36 | 49 | 76 => {
                if !event.isARepeat()
                    && let Some(control) = window
                        .firstResponder()
                        .and_then(|r| r.downcast::<NSControl>().ok())
                {
                    self.activate_control(&control);
                }
            }
            _ => return false,
        }
        true
    }

    fn tab(&self, panel: &Panel, window: &NSWindow, reverse: bool) {
        let tag = window
            .firstResponder()
            .and_then(|r| r.downcast::<NSControl>().ok())
            .map(|c| c.tag());
        let (first, len) = {
            let tags = self.ivars().popover.tags.borrow();
            (tags.first(), tags.actions.len())
        };
        let current = tag
            .and_then(|tag| usize::try_from(tag.checked_sub(first)?).ok())
            .filter(|i| *i < len);
        if let Some(index) = tab_index(current, len, reverse) {
            panel.focus(first.saturating_add_unsigned(index), true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_control_cannot_activate_a_replacement_at_the_same_position() {
        let mut tags = Tags::default();
        let first = tags.first();
        tags.install(vec!["one", "two"]);
        assert_eq!(tags.action(first + 1), Some(&"two"));
        tags.clear();
        assert_eq!(tags.action(first), None);
        let next = tags.first();
        tags.install(vec!["replacement"]);
        assert!(next > first + 1);
        assert_eq!(tags.action(first), None);
        assert_eq!(tags.action(-1), None);
        assert_eq!(tags.action(next), Some(&"replacement"));
    }

    #[test]
    fn escape_restores_destination_then_overflow_opener() {
        use aero_platform::backend::TrayApp;

        let mut state = super::super::initial_menu();
        state.read_only = false;
        state.mac.rule_revision = Some([7; 32]);
        state.mac.by_workspace.insert(
            "1".into(),
            (1..=5)
                .map(|token| TrayApp {
                    id: format!("org.example.{token}"),
                    name: format!("App {token}"),
                    pid: 34,
                    count: 1,
                    token,
                    floating: false,
                    workspace: None,
                })
                .collect(),
        );
        let mut model = Model::default();
        let rows = |model: &Model| model.rows(&state, None, false);
        let Some(overflow) = rows(&model).into_iter().find_map(|row| match row {
            Row::Workspace { overflow, .. } => overflow,
            _ => None,
        }) else {
            panic!("missing overflow")
        };
        assert_eq!(model.activate(overflow.clone(), &state), Effect::Render);
        assert_eq!(
            FocusAnchors::from_rows(&rows(&model)).chooser.as_ref(),
            Some(&overflow)
        );
        let Some(select) = rows(&model).into_iter().find_map(|row| match row {
            Row::Choices(mut items) => items.pop().map(|(_, _, action)| action),
            _ => None,
        }) else {
            panic!("missing overflow choices")
        };
        assert_eq!(model.activate(select, &state), Effect::Render);
        let Some(choose) = rows(&model).into_iter().find_map(|row| match row {
            Row::Editor { choose, .. } => choose,
            _ => None,
        }) else {
            panic!("missing editor")
        };
        assert_eq!(model.activate(choose.clone(), &state), Effect::Render);
        assert_eq!(FocusAnchors::from_rows(&rows(&model)).chooser, Some(choose));
        assert_eq!(model.escape(), Effect::Render);
        let anchors = FocusAnchors::from_rows(&rows(&model));
        assert_eq!(anchors.chooser, None);
        assert_eq!(model.escape(), Effect::Render);
        let collapsed = rows(&model);
        let next = FocusAnchors::from_rows(&collapsed);
        assert_eq!(next.editor, None);
        let actions = collapsed
            .into_iter()
            .find_map(|row| match row {
                Row::Workspace { apps, overflow, .. } => Some(
                    apps.into_iter()
                        .filter_map(|(_, _, action)| action)
                        .chain(overflow)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        let index = anchors.restore_index(anchors.editor.as_ref(), &next, &actions);
        assert_eq!(actions.get(index), Some(&overflow));
        assert_eq!(model.escape(), Effect::Close);
    }

    #[test]
    fn keyboard_wraps_in_both_directions_and_handles_no_controls() {
        assert_eq!(tab_index(None, 0, false), None);
        assert_eq!(tab_index(None, 3, false), Some(0));
        assert_eq!(tab_index(Some(0), 3, true), Some(2));
        assert_eq!(tab_index(Some(2), 3, false), Some(0));
    }
}
