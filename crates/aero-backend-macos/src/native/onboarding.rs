#![allow(unsafe_code)]
//! Interactive Accessibility preflight. No daemon resources exist yet.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezelStyle, NSButton, NSCellImagePosition, NSColor,
    NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource,
    NSEvent, NSEventMask, NSFloatingWindowLevel, NSFont, NSPanel, NSRunningApplication, NSScreen,
    NSTextField, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSBundle, NSDate, NSDefaultRunLoopMode, NSObjectProtocol, NSString, NSURL, ns_string,
};

use super::ax::{is_accessibility_trusted, settings_bounds};

const SLIDE: f64 = 0.46;
const LIMIT: Duration = Duration::from_secs(300);

struct DragState {
    url: Retained<NSURL>,
    active: Cell<bool>,
    session: RefCell<Option<Retained<NSDraggingSession>>>,
}

define_class!(
    // SAFETY: AppKit owns button dispatch on the main thread. All ivars are retained or owned.
    #[unsafe(super(NSButton))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DragState]
    #[name = "AeroGridBundleDragButton"]
    struct DragButton;

    // SAFETY: Inherited NSObject conformance, no additional requirements.
    unsafe impl NSObjectProtocol for DragButton {}

    // SAFETY: AppKit invokes these methods on the main thread with live session arguments.
    unsafe impl NSDraggingSource for DragButton {
        // SAFETY: No external calls or borrowed state cross the callback boundary.
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            catch_unwind(|| NSDragOperation::Copy).unwrap_or_else(|_| NSDragOperation::empty())
        }

        // SAFETY: The enclosing preflight retains this button until after dispatch returns.
        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _point: CGPoint, _operation: NSDragOperation) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                self.ivars().active.set(false);
                drop(self.ivars().session.take());
            }));
        }
    }

    impl DragButton {
        // SAFETY: No dereference of the optional event, even on inactive first click.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first(&self, _event: Option<&NSEvent>) -> bool {
            catch_unwind(|| true).unwrap_or(false)
        }

        // SAFETY: AppKit supplies a live mouse event on the main thread. Do not
        // enter NSButton's tracking loop, which would consume mouseDragged.
        #[unsafe(method(mouseDown:))]
        fn down(&self, _event: &NSEvent) {
            let _ = catch_unwind(|| ());
        }

        // SAFETY: The event is borrowed for this call only. Contain panics at the ObjC boundary.
        #[unsafe(method(mouseDragged:))]
        fn dragged(&self, event: &NSEvent) {
            let _ = catch_unwind(AssertUnwindSafe(|| self.start_drag(event)));
        }
    }
);

impl DragButton {
    fn new_row(mtm: MainThreadMarker, bundle: &NSBundle) -> Retained<Self> {
        let allocated = Self::alloc(mtm).set_ivars(DragState {
            url: bundle.bundleURL(),
            active: Cell::new(false),
            session: RefCell::new(None),
        });
        let frame = rect(16., 14., 360., 46.);
        // SAFETY: Main-thread NSButton designated initializer consumes the allocated
        // subclass once. The retained result owns its initialized ivars.
        let row: Retained<Self> = unsafe { msg_send![super(allocated), initWithFrame: frame] };
        let icon = NSWorkspace::sharedWorkspace().iconForFile(&bundle.bundlePath());
        icon.setSize(CGSize::new(30., 30.));
        row.setBezelStyle(NSBezelStyle::FlexiblePush);
        row.setImage(Some(&icon));
        row.setImagePosition(NSCellImagePosition::ImageLeft);
        row.setTitle(ns_string!("  AeroGrid"));
        row.setFont(Some(&NSFont::boldSystemFontOfSize(15.)));
        row
    }

    fn start_drag(&self, event: &NSEvent) {
        let state = self.ivars();
        if state.active.get() {
            return;
        }
        let Some(icon) = self.image() else { return };
        let item = NSDraggingItem::initWithPasteboardWriter(
            NSDraggingItem::alloc(),
            ProtocolObject::from_ref(&*state.url),
        );
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        // SAFETY: AppKit accepts a retained NSImage as the visual. The item owns
        // its contents and URL independently of the event on this main-thread call.
        unsafe {
            item.setDraggingFrame_contents(rect(p.x - 16., p.y - 16., 32., 32.), Some(&icon));
        };
        let items = NSArray::from_slice(&[&*item]);
        state.active.set(true);
        let session = self.beginDraggingSessionWithItems_event_source(
            &items,
            event,
            ProtocolObject::from_ref(self),
        );
        if state.active.get() {
            state.session.replace(Some(session));
        }
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

fn panel(mtm: MainThreadMarker, row: &DragButton) -> Option<Retained<NSPanel>> {
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        rect(0., 0., 392., 114.),
        NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: Main-thread Rust owner keeps the panel alive across close and any pending drag.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setHidesOnDeactivate(false);
    panel.setLevel(NSFloatingWindowLevel);
    panel.setTitle(ns_string!("AeroGrid  ·  Accessibility"));
    panel.setMovableByWindowBackground(true);
    let content = panel.contentView()?;
    let label = |text: &NSString, frame, size| {
        let field = NSTextField::labelWithString(text, mtm);
        field.setFrame(frame);
        field.setFont(Some(&NSFont::boldSystemFontOfSize(size)));
        content.addSubview(&field);
        field
    };
    label(ns_string!("↑"), rect(18., 68., 32., 41.), 30.)
        .setTextColor(Some(&NSColor::controlAccentColor()));
    label(
        ns_string!("Drag AeroGrid into the Accessibility list"),
        rect(52., 85., 330., 20.),
        14.,
    );
    let hint = label(
        ns_string!("Turn it on to let AeroGrid move and resize windows."),
        rect(52., 65., 338., 18.),
        12.,
    );
    hint.setFont(Some(&NSFont::systemFontOfSize(12.)));
    hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    content.addSubview(row);
    Some(panel)
}

fn placement(visible: CGRect, settings: Option<CGRect>, size: CGSize) -> CGPoint {
    let anchor = settings.unwrap_or(visible);
    // Prefer the area below the list. If the Dock is in the way, overlap
    // only the bottom edge and leave the sidebar and upper rows usable.
    let axis =
        |v: f64, min: f64, span: f64, extent: f64| v.clamp(min, min + (span - extent).max(0.));
    let x = anchor.origin.x + anchor.size.width - size.width - 16.;
    let y = if settings.is_some() {
        anchor.origin.y - size.height - 8.
    } else {
        visible.origin.y + 20.
    };
    CGPoint::new(
        axis(x, visible.origin.x, visible.size.width, size.width),
        axis(y, visible.origin.y, visible.size.height, size.height),
    )
}

fn slide(start: CGPoint, end: CGPoint, elapsed: f64, reduced: bool) -> CGPoint {
    if reduced || elapsed >= SLIDE {
        return end;
    }
    let t = (elapsed / SLIDE).clamp(0., 1.);
    let ease = t * t * (3. - 2. * t);
    CGPoint::new(
        start.x + (end.x - start.x) * ease,
        start.y + (end.y - start.y) * ease,
    )
}

fn pump(app: &NSApplication, seconds: f64) {
    autoreleasepool(|_| {
        let until = NSDate::dateWithTimeIntervalSinceNow(seconds);
        // SAFETY: Foundation owns this immutable process-lifetime run-loop mode.
        let mode = unsafe { NSDefaultRunLoopMode };
        if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            // SAST-ALLOW(macos-global-key-monitor): Only drains this NSApplication’s local event queue. No monitor is installed or events inspected.
            NSEventMask::Any, // nosemgrep: aerospace.rust.macos-global-key-monitor
            Some(&until),
            mode,
            true,
        ) {
            app.sendEvent(&event);
        }
        app.updateWindows();
    });
}

fn locate(app: &NSApplication) -> Option<CGRect> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(ns_string!(
            "com.apple.systempreferences"
        ));
        if let Some(bounds) = apps
            .firstObject()
            .and_then(|a| settings_bounds(a.processIdentifier()))
        {
            return Some(bounds);
        }
        let next = start.elapsed() + Duration::from_millis(125);
        while start.elapsed() < next {
            pump(app, 0.025);
        }
    }
    None
}

/// A drag owns the source until `AppKit` sends its end callback. Never cache
/// an earlier trust result or infer authorization from the drop operation.
fn outcome(dragging: bool, visible: bool, elapsed: Duration, trusted: bool) -> Option<bool> {
    if dragging {
        None
    } else if !visible || elapsed >= LIMIT {
        Some(false)
    } else {
        trusted.then_some(true)
    }
}

fn show(mtm: MainThreadMarker, bundle: &NSBundle) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    let workspace = NSWorkspace::sharedWorkspace();
    let Some(url) = NSURL::URLWithString(ns_string!(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
    )) else {
        return false;
    };
    if !workspace.openURL(&url) {
        return is_accessibility_trusted(true);
    }
    let quartz = locate(&app);
    let screens = NSScreen::screens(mtm);
    let Some(primary) = screens.firstObject() else {
        return false;
    };
    let bounds = quartz.map(|mut r| {
        r.origin.y = primary.frame().size.height - r.origin.y - r.size.height;
        r
    });
    let screen = (0..screens.count())
        .map(|i| screens.objectAtIndex(i))
        .find(|s| {
            bounds.is_some_and(|r| {
                let f = s.frame();
                let x = r.origin.x + r.size.width / 2.;
                let y = r.origin.y + r.size.height / 2.;
                (f.origin.x..f.origin.x + f.size.width).contains(&x)
                    && (f.origin.y..f.origin.y + f.size.height).contains(&y)
            })
        })
        .unwrap_or(primary);
    let row = DragButton::new_row(mtm, bundle);
    let Some(panel) = panel(mtm, &row) else {
        return false;
    };
    let visible = screen.visibleFrame();
    let size = panel.frame().size;
    let end = placement(visible, bounds, size);
    let start = CGPoint::new(
        visible.origin.x + (visible.size.width - size.width) / 2.,
        visible.origin.y + (visible.size.height - size.height) * 0.65,
    );
    let reduced = workspace.accessibilityDisplayShouldReduceMotion();
    panel.setFrameOrigin(slide(start, end, 0., reduced));
    panel.orderFrontRegardless();
    let clock = Instant::now();
    let mut moving = !reduced;
    let mut poll = Duration::ZERO;
    let granted = loop {
        let elapsed = clock.elapsed();
        let dragging = row.ivars().active.get();
        let trusted = if !dragging && elapsed >= poll {
            poll = elapsed + Duration::from_millis(300);
            is_accessibility_trusted(false)
        } else {
            false
        };
        if let Some(result) = outcome(dragging, panel.isVisible(), elapsed, trusted) {
            break result;
        }
        if dragging {
            moving = false;
        } else if moving {
            panel.setFrameOrigin(slide(start, end, elapsed.as_secs_f64(), false));
            moving = elapsed.as_secs_f64() < SLIDE;
        }
        pump(&app, if moving { 1. / 60. } else { 0.1 });
    };
    panel.orderOut(None);
    granted
}

/// Returns `true` when the running process is launched from a macOS `.app` bundle.
#[must_use]
pub fn is_bundled_macos_app() -> bool {
    autoreleasepool(|_| {
        let bundle = NSBundle::mainBundle();
        std::path::Path::new(&bundle.bundlePath().to_string())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    })
}

/// Visual style for macOS `.app` startup alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsStartupAlertKind {
    Info,
    Warning,
    Critical,
}

/// Displays a modal startup alert on the macOS Main Thread (used strictly when launched as a
/// `.app` bundle after all daemon locks and resources have been released).
pub fn show_macos_startup_alert(kind: MacOsStartupAlertKind, title: &str, message: &str) {
    use objc2_app_kit::{NSAlert, NSAlertStyle, NSApplicationActivationPolicy};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let alert = NSAlert::new(mtm);
        let style = match kind {
            MacOsStartupAlertKind::Info => NSAlertStyle::Informational,
            MacOsStartupAlertKind::Warning => NSAlertStyle::Warning,
            MacOsStartupAlertKind::Critical => NSAlertStyle::Critical,
        };
        alert.setAlertStyle(style);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(message));
        let _ = alert.addButtonWithTitle(&NSString::from_str("OK"));
        let _ = alert.runModal();
    });
}

/// Prompts the user on incomplete or corrupt startup WAL recovery.
///
/// `"Quit"` is the safe default (Return-key) button; `"Archive & Start"` is the second button and
/// returns `true` only when explicitly selected.
#[must_use]
pub fn confirm_macos_recovery_archive(title: &str, message: &str) -> bool {
    use objc2_app_kit::{
        NSAlert, NSAlertSecondButtonReturn, NSAlertStyle, NSApplicationActivationPolicy,
    };

    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let alert = NSAlert::new(mtm);
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(message));
        let _ = alert.addButtonWithTitle(&NSString::from_str("Quit"));
        let _ = alert.addButtonWithTitle(&NSString::from_str("Archive & Start"));
        alert.runModal() == NSAlertSecondButtonReturn
    })
}

/// Gate only the normal daemon entry point. Recovery has its own noninteractive policy.
#[must_use]
pub fn request_startup_access(interactive: bool) -> bool {
    let trusted = is_accessibility_trusted(false);
    if trusted || !interactive {
        return trusted;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    autoreleasepool(|_| {
        let bundle = NSBundle::mainBundle();
        if !std::path::Path::new(&bundle.bundlePath().to_string())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return is_accessibility_trusted(true);
        }
        show(mtm, &bundle)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_defers_close_and_timeout_until_appkit_releases_the_source() {
        for (visible, elapsed) in [(false, Duration::ZERO), (true, LIMIT)] {
            assert_eq!(outcome(true, visible, elapsed, true), None);
            assert_eq!(outcome(false, visible, elapsed, true), Some(false));
        }
    }

    #[test]
    fn dropped_or_cancelled_drag_requires_a_fresh_grant() {
        let now = Duration::from_secs(2);
        assert_eq!(outcome(true, true, now, true), None);
        assert_eq!(outcome(false, true, now, false), None);
        assert_eq!(outcome(true, true, now, false), None);
        assert_eq!(outcome(false, true, now, true), Some(true));
    }

    #[test]
    fn panel_lands_below_settings_or_stays_above_dock_on_left_display() {
        let visible = rect(-1440., 50., 1440., 820.);
        let size = CGSize::new(392., 140.);
        assert_eq!(
            placement(visible, Some(rect(-1100., 300., 760., 500.)), size),
            CGPoint::new(-748., 152.)
        );
        assert_eq!(
            placement(visible, Some(rect(-650., 60., 760., 500.)), size),
            CGPoint::new(-392., 50.)
        );
        assert_eq!(placement(visible, None, size), CGPoint::new(-408., 70.));
    }

    #[test]
    fn slide_is_monotone_and_reduce_motion_skips_it() {
        let start = CGPoint::new(20., 500.);
        let end = CGPoint::new(300., 40.);
        assert_eq!(slide(start, end, 0., true), end);
        assert_eq!(slide(start, end, 0., false), start);
        let mut prev = start;
        for i in 1..=60 {
            let p = slide(start, end, f64::from(i) / 60., false);
            assert!(p.x >= prev.x && p.x <= end.x && p.y <= prev.y && p.y >= end.y);
            prev = p;
        }
        assert_eq!(prev, end);
    }
}
