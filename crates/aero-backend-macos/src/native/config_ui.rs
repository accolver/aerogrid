#![allow(unsafe_code)]
//! `AppKit` dialogs for the isolated editor process. No daemon or AX startup.

use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSButton, NSControlStateValueOff,
    NSControlStateValueOn, NSFont, NSPopUpButton, NSScrollView, NSTextField, NSTextView, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::NSString;

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Preferences {
    pub layout: String,
    pub orientation: String,
    pub padding: String,
    pub login: bool,
    pub reload: bool,
}

#[derive(Debug)]
pub enum Choice {
    Save(Preferences),
    Source(Preferences),
    External,
    Cancel,
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

fn dialog(mtm: MainThreadMarker, title: &str, info: &str, buttons: &[&str]) -> Retained<NSAlert> {
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(info));
    for b in buttons {
        let _ = alert.addButtonWithTitle(&NSString::from_str(b));
    }
    alert
}

pub fn error(message: &str) {
    if let Some(mtm) = MainThreadMarker::new() {
        dialog(mtm, "AeroGrid configuration", message, &["OK"]).runModal();
    }
}

pub fn preferences(path: &str, p: &Preferences, original: &Preferences) -> Choice {
    let Some(mtm) = MainThreadMarker::new() else {
        return Choice::Cancel;
    };
    let alert = dialog(
        mtm,
        "AeroGrid settings",
        path,
        &["Save & Reload", "Cancel", "Edit TOML…", "Open in EDITOR"],
    );
    let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 392., 206.));
    let label = |title: &str, y| {
        let text = NSTextField::labelWithString(&NSString::from_str(title), mtm);
        text.setFrame(rect(0., y, 188., 22.));
        view.addSubview(&text);
    };
    let select = |title: &str, y, options: &[&str], value: &str| {
        label(title, y);
        let menu = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            rect(192., y - 2., 198., 28.),
            false,
        );
        for &option in options {
            menu.addItemWithTitle(&NSString::from_str(option));
        }
        menu.selectItemWithTitle(&NSString::from_str(value));
        view.addSubview(&menu);
        menu
    };
    let layout = select(
        "New workspace layout",
        175.,
        &["tiles", "accordion"],
        &p.layout,
    );
    let orientation = select(
        "Split direction",
        138.,
        &["auto", "horizontal", "vertical"],
        &p.orientation,
    );
    label("Accordion padding (pt)", 101.);
    let padding = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(192., 101., 92., 24.));
    padding.setStringValue(&NSString::from_str(&p.padding));
    view.addSubview(&padding);
    let check = |title: &str, y, on| {
        // SAFETY: Main thread, no target or action. The accessory view retains
        // the checkbox and we read its value only after the modal session ends.
        let button = unsafe {
            NSButton::checkboxWithTitle_target_action(&NSString::from_str(title), None, None, mtm)
        };
        button.setFrame(rect(0., y, 390., 24.));
        button.setState(if on {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        view.addSubview(&button);
        button
    };
    let login = check("Start AeroGrid at login", 54., p.login);
    let reload = check("Reload automatically when the file changes", 20., p.reload);
    alert.setAccessoryView(Some(&view));
    loop {
        let response = alert.runModal() - NSAlertFirstButtonReturn;
        let next = Preferences {
            layout: layout.title().to_string(),
            orientation: orientation.title().to_string(),
            padding: padding.stringValue().to_string(),
            login: login.state() == NSControlStateValueOn,
            reload: reload.state() == NSControlStateValueOn,
        };
        match response {
            0 => return Choice::Save(next),
            2 => return Choice::Source(next),
            3 if *original == next
                || dialog(
                    mtm,
                    "Discard form changes?",
                    "The external editor opens the saved file.",
                    &["Discard & Open", "Cancel"],
                )
                .runModal()
                    == NSAlertFirstButtonReturn =>
            {
                return Choice::External;
            }
            3 => (),
            _ => return Choice::Cancel,
        }
    }
}

pub fn source(path: &str, raw: &str) -> Option<String> {
    let mtm = MainThreadMarker::new()?;
    let alert = dialog(mtm, "Edit TOML", path, &["Save & Reload", "Cancel"]);
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0., 0., 570., 370.));
    scroll.setHasVerticalScroller(true);
    let text = NSTextView::initWithFrame(NSTextView::alloc(mtm), rect(0., 0., 550., 370.));
    text.setRichText(false);
    text.setAllowsUndo(true);
    text.setAutomaticQuoteSubstitutionEnabled(false);
    text.setAutomaticDashSubstitutionEnabled(false);
    text.setAutomaticTextReplacementEnabled(false);
    text.setFont(NSFont::userFixedPitchFontOfSize(12.).as_deref());
    text.setVerticallyResizable(true);
    text.setHorizontallyResizable(false);
    text.setMaxSize(CGSize::new(550., f64::MAX));
    text.setString(&NSString::from_str(raw));
    scroll.setDocumentView(Some(&text));
    alert.setAccessoryView(Some(&scroll));
    (alert.runModal() == NSAlertFirstButtonReturn).then(|| text.string().to_string())
}
