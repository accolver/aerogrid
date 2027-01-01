//! Main-thread `AppKit` presentation. Frames below are in points, relative to the
//! top left of each row; only `frame` and the scroll boundary use `AppKit`'s Y axis.

mod layout;

use aero_platform::backend::TrayApp;
use objc2::{
    MainThreadMarker, MainThreadOnly, Message,
    rc::Retained,
    runtime::{AnyObject, Sel},
};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityCheckBoxRole, NSAccessibilitySwitchSubrole, NSApplication,
    NSBox, NSBoxType, NSButton, NSButtonType, NSColor, NSControl, NSControlStateValueOff,
    NSControlStateValueOn, NSFont, NSImage, NSImageScaling, NSImageView, NSLineBreakMode,
    NSRunningApplication, NSScrollView, NSTextAlignment, NSTextField, NSTitlePosition, NSView,
    NSWorkspace,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, ns_string};

use super::model::{Action, Row};
use layout::{ICON_SLOT, WIDTH, WORKSPACE, rect, workspace_regions};

const EDITOR: f64 = 184.;
const COMMAND: f64 = 35.;
const CHOICE: f64 = 30.;

fn message(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    let field = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    field.setFont(Some(&NSFont::systemFontOfSize(12.)));
    field.setTextColor(Some(&NSColor::labelColor()));
    field.setPreferredMaxLayoutWidth(WIDTH - 50.);
    field
}

fn height(mtm: MainThreadMarker, row: &Row) -> f64 {
    match row {
        Row::Header { .. } => 53.,
        Row::Divider => 11.,
        Row::Workspace { .. } => WORKSPACE,
        Row::Editor { .. } => EDITOR + 8.,
        Row::Command { .. } => COMMAND,
        Row::Message(text) => {
            message(mtm, text)
                .sizeThatFits(NSSize::new(WIDTH - 50., f64::MAX))
                .height
                .ceil()
                + 12.
        }
        Row::Choices(items) => items.iter().map(|_| CHOICE).sum(),
        Row::Grid(items) => items.chunks(5).map(|_| CHOICE).sum(),
    }
}

pub(super) fn render(
    mtm: MainThreadMarker,
    rows: &[Row],
    target: &AnyObject,
    selector: Sel,
    first_tag: isize,
    max_height: f64,
    scroll_request: (f64, Option<&Action>),
) -> (Retained<NSView>, Vec<Action>, f64) {
    let heights: Vec<_> = rows.iter().map(|row| height(mtm, row)).collect();
    let total = heights.iter().sum::<f64>() + 8.;
    let viewport = total.min(max_height.max(1.));
    let scroll =
        NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0., 0., WIDTH, viewport));
    scroll.setDrawsBackground(true);
    scroll.setBackgroundColor(&NSColor::windowBackgroundColor());
    scroll.setHasVerticalScroller(viewport < total);
    scroll.setAutohidesScrollers(true);
    let width = scroll.contentSize().width;
    let document = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., width, total));
    let workspace = NSWorkspace::sharedWorkspace();
    let contrast = workspace.accessibilityDisplayShouldIncreaseContrast();
    let mut panel = Panel {
        mtm,
        document: &document,
        target,
        selector,
        first_tag,
        actions: Vec::new(),
        previous: None,
        width,
        top: total,
        contrast,
        accent: NSColor::colorWithSRGBRed_green_blue_alpha(0.9, 0.31, 0.06, 1.),
        secondary: if contrast {
            NSColor::labelColor()
        } else {
            NSColor::secondaryLabelColor()
        },
    };
    if !contrast && !workspace.accessibilityDisplayShouldReduceTransparency() {
        panel.surface(
            rect(0., 0., width, total),
            0.,
            &NSColor::colorWithSRGBRed_green_blue_alpha(0.35, 0.15, 0., 0.055),
            None,
        );
    }
    let offset = layout::opening_offset(
        scroll_request.0,
        viewport,
        scroll_request.1,
        rows.iter().zip(heights.iter().copied()),
    );
    for (row, h) in rows.iter().zip(heights) {
        panel.row(row, h);
        panel.top -= h;
    }
    scroll.setDocumentView(Some(&document));
    (Retained::into_super(scroll), panel.actions, offset)
}

/// Offsets are measured down from the document top, so appending rows does
/// not move the visible content when the controller replaces the document.
pub(super) fn scroll_offset(root: &NSView) -> f64 {
    let Some(scroll) = root.downcast_ref::<NSScrollView>() else {
        return 0.;
    };
    let bounds = scroll.contentView().bounds();
    scroll.documentView().map_or(0., |doc| {
        (doc.frame().size.height - bounds.size.height - bounds.origin.y).max(0.)
    })
}

pub(super) fn restore_scroll(root: &NSView, offset: f64) {
    let Some(scroll) = root.downcast_ref::<NSScrollView>() else {
        return;
    };
    let Some(doc) = scroll.documentView() else {
        return;
    };
    let clip = scroll.contentView();
    let viewport = clip.bounds().size.height;
    let total = doc.frame().size.height;
    let bottom = (total - viewport).max(0.);
    clip.scrollToPoint(NSPoint::new(0., bottom - offset.clamp(0., bottom)));
    scroll.reflectScrolledClipView(&clip);
}

struct Panel<'a> {
    mtm: MainThreadMarker,
    document: &'a NSView,
    target: &'a AnyObject,
    selector: Sel,
    first_tag: isize,
    actions: Vec<Action>,
    previous: Option<Retained<NSControl>>,
    width: f64,
    top: f64,
    contrast: bool,
    accent: Retained<NSColor>,
    secondary: Retained<NSColor>,
}

impl Panel<'_> {
    fn frame(&self, mut area: NSRect) -> NSRect {
        area.origin.y = self.top - area.origin.y - area.size.height;
        area
    }

    fn surface(&self, area: NSRect, radius: f64, fill: &NSColor, border: Option<(&NSColor, f64)>) {
        let background = NSBox::initWithFrame(NSBox::alloc(self.mtm), self.frame(area));
        background.setBoxType(NSBoxType::Custom);
        background.setTitlePosition(NSTitlePosition::NoTitle);
        background.setCornerRadius(radius);
        background.setFillColor(fill);
        background.setBorderWidth(border.map_or(0., |(_, width)| width));
        if let Some((color, _)) = border {
            background.setBorderColor(color);
        }
        background.setAccessibilityElement(false);
        self.document.addSubview(&background);
    }

    fn divider(&self, x: f64, y: f64) {
        self.surface(
            rect(x, y, self.width - 2. * x, 1.),
            0.,
            &NSColor::separatorColor(),
            None,
        );
    }

    fn text(&self, title: &str, area: NSRect, size: f64, color: &NSColor) -> Retained<NSTextField> {
        let label = NSTextField::labelWithString(&NSString::from_str(title), self.mtm);
        label.setFont(Some(&NSFont::systemFontOfSize(size)));
        label.setTextColor(Some(color));
        label.setUsesSingleLineMode(true);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setFrame(self.frame(area));
        label.setAccessibilityElement(false);
        self.document.addSubview(&label);
        label
    }

    fn image(&self, image: &NSImage, area: NSRect, tint: Option<&NSColor>) {
        let view = NSImageView::initWithFrame(NSImageView::alloc(self.mtm), self.frame(area));
        view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        view.setImage(Some(image));
        view.setContentTintColor(tint);
        view.setAccessibilityElement(false);
        self.document.addSubview(&view);
    }

    fn symbol(&self, name: &str, area: NSRect, color: &NSColor) {
        if let Some(symbol) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(name),
            None,
        ) {
            self.image(&symbol, area, Some(color));
        }
    }

    fn app_icon(&self, app: &TrayApp, area: NSRect) {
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
        if let Some(image) = icon {
            self.image(&image, area, None);
        } else {
            self.symbol("app.dashed", area, &self.secondary);
        }
    }

    fn control(&mut self, control: &NSControl, label: &str, action: Option<&Action>) {
        let label = NSString::from_str(label);
        control.setAccessibilityLabel(Some(&label));
        control.setToolTip(Some(&label));
        self.document.addSubview(control);
        let Some((action, tag)) =
            action.zip(self.first_tag.checked_add_unsigned(self.actions.len()))
        else {
            control.setEnabled(false);
            return;
        };
        control.setTag(tag);
        // SAFETY: The main-thread controller retains the target until this
        // document detaches. The selector takes one NSControl sender. AppKit
        // retains sibling controls together; setup sends no action or callback.
        unsafe {
            control.setTarget(Some(self.target));
            control.setAction(Some(self.selector));
            if let Some(previous) = &self.previous {
                previous.setNextKeyView(Some(control));
            }
        }
        self.previous = Some(control.retain());
        self.actions.push(action.clone());
    }

    /// Install the hit surface last, above its decorative labels and images.
    fn button(&mut self, area: NSRect, label: &str, action: Option<&Action>) {
        let button = NSButton::initWithFrame(NSButton::alloc(self.mtm), self.frame(area));
        button.setBordered(false);
        button.setTitle(ns_string!(""));
        self.control(&button, label, action);
    }
}

impl Panel<'_> {
    fn row(&mut self, row: &Row, height: f64) {
        match row {
            Row::Header { enabled } => self.header(*enabled),
            Row::Divider => self.divider(15., 5.),
            Row::Message(text) => {
                let field = message(self.mtm, text);
                field.setFrame(self.frame(rect(20., 6., self.width - 40., height - 12.)));
                self.document.addSubview(&field);
            }
            Row::Workspace {
                label,
                active,
                switch,
                apps,
                overflow,
            } => {
                self.workspace(label, *active, switch.as_ref(), apps, overflow.as_ref());
            }
            Row::Editor { .. } => self.editor(row),
            Row::Choices(items) => {
                let mut y = 0.;
                for (label, selected, action) in items {
                    if *selected {
                        self.symbol("checkmark", rect(24., y + 8., 14., 14.), &self.accent);
                    }
                    self.text(
                        label,
                        rect(45., y + 6., self.width - 65., 19.),
                        13.,
                        &NSColor::labelColor(),
                    );
                    let name = if *selected {
                        format!("{label}, selected")
                    } else {
                        label.clone()
                    };
                    self.button(rect(7., y, self.width - 14., CHOICE), &name, Some(action));
                    y += CHOICE;
                }
            }
            Row::Grid(items) => {
                let cell = (self.width - 30.) / 5.;
                let mut y = 0.;
                for line in items.chunks(5) {
                    let mut x = 15.;
                    for (label, action) in line {
                        let color = text_color(action.as_ref());
                        let title =
                            self.text(label, rect(x + 2., y + 6., cell - 4., 19.), 13., &color);
                        title.setAlignment(NSTextAlignment::Center);
                        title.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
                        self.button(
                            rect(x, y, cell, CHOICE),
                            &format!("Workspace {label}"),
                            action.as_ref(),
                        );
                        x += cell;
                    }
                    y += CHOICE;
                }
            }
            Row::Command {
                title,
                symbol,
                shortcut,
                action,
                expanded,
            } => {
                self.command(
                    title,
                    symbol,
                    shortcut.as_deref(),
                    action.as_ref(),
                    *expanded,
                );
            }
        }
    }

    fn header(&self, enabled: bool) {
        if let Some(icon) = NSApplication::sharedApplication(self.mtm).applicationIconImage() {
            self.image(&icon, rect(13., 9., 33., 33.), None);
        }
        let name = self.text(
            "AeroGrid",
            rect(53., 15., 120., 21.),
            15.,
            &NSColor::labelColor(),
        );
        name.setFont(Some(&NSFont::boldSystemFontOfSize(15.)));
        name.setAccessibilityElement(true);
        let (status, color) = if enabled {
            ("Enabled", NSColor::systemGreenColor())
        } else {
            ("Paused", NSColor::systemOrangeColor())
        };
        self.surface(rect(self.width - 75., 22., 7., 7.), 3.5, &color, None);
        self.text(
            status,
            rect(self.width - 62., 17., 53., 18.),
            12.5,
            &self.secondary,
        )
        .setAccessibilityElement(true);
        self.divider(15., 49.);
    }

    fn workspace(
        &mut self,
        label: &str,
        active: bool,
        switch: Option<&Action>,
        apps: &[(TrayApp, bool, Option<Action>)],
        overflow: Option<&Action>,
    ) {
        let areas = workspace_regions(self.width, apps.len() + usize::from(overflow.is_some()));
        if active {
            self.surface(
                rect(7., 0., self.width - 14., WORKSPACE),
                7.,
                &self
                    .accent
                    .colorWithAlphaComponent(if self.contrast { 0.18 } else { 0.09 }),
                None,
            );
            self.symbol("checkmark", rect(16., 13.5, 16., 16.), &self.accent);
        }
        self.text(
            label,
            rect(40., 12., areas[0].size.width - 44., 20.),
            14.,
            &text_color(switch),
        );
        let current = if active { ", active" } else { "" };
        self.button(areas[0], &format!("Workspace {label}{current}"), switch);
        for ((app, selected, action), area) in apps.iter().zip(&areas[1..]) {
            let center = area.origin.x + ICON_SLOT / 2.;
            if *selected {
                self.surface(
                    rect(center - 19., 2.5, 38., 38.),
                    9.,
                    &NSColor::controlBackgroundColor(),
                    Some((&self.accent, if self.contrast { 2.5 } else { 1.5 })),
                );
            }
            self.app_icon(app, rect(center - 15.5, 6., 31., 31.));
            if app.count > 1 {
                self.badge(center + 19., app.count);
            }
            let noun = if app.count == 1 { "window" } else { "windows" };
            let selected = if *selected { ", selected" } else { "" };
            self.button(
                *area,
                &format!("{}, {} {noun}{selected}", app_name(app), app.count),
                action.as_ref(),
            );
        }
        if let Some(more) = overflow {
            let area = areas[apps.len() + 1];
            self.symbol(
                "ellipsis.circle",
                rect(area.origin.x + 9., 11., 21., 21.),
                &self.secondary,
            );
            self.button(area, &format!("More apps in {label}"), Some(more));
        }
    }

    fn badge(&self, right: f64, count: usize) {
        let value = if count > 99 {
            "99+".into()
        } else {
            count.to_string()
        };
        let width = match count {
            0..=9 => 16.,
            10..=99 => 19.,
            _ => 23.,
        };
        let background = NSColor::colorWithSRGBRed_green_blue_alpha(0.28, 0.28, 0.33, 1.);
        self.surface(
            rect(right - width, 24., width, 16.),
            8.,
            &background,
            Some((&NSColor::windowBackgroundColor(), 1.)),
        );
        let label = self.text(
            &value,
            rect(right - width, 25., width, 14.),
            10.,
            &NSColor::whiteColor(),
        );
        label.setAlignment(NSTextAlignment::Center);
        label.setFont(Some(&NSFont::boldSystemFontOfSize(10.)));
    }

    fn editor_header(&mut self, app: &TrayApp, close: &Action) {
        let width = self.width;
        let border = if self.contrast {
            NSColor::labelColor()
        } else {
            NSColor::separatorColor()
        };
        self.surface(
            rect(7., 0., width - 14., EDITOR),
            10.,
            &NSColor::whiteColor().colorWithAlphaComponent(0.06),
            Some((&border, 1.)),
        );
        self.app_icon(app, rect(17., 8., 41., 41.));
        let title = self.text(
            app_name(app),
            rect(64., 10., width - 114., 20.),
            14.,
            &NSColor::labelColor(),
        );
        title.setFont(Some(&NSFont::boldSystemFontOfSize(14.)));
        title.setAccessibilityElement(true);
        self.text(
            "New windows only",
            rect(64., 32., width - 114., 18.),
            12.,
            &self.secondary,
        )
        .setAccessibilityElement(true);
        self.symbol("xmark", rect(width - 39., 22., 12., 12.), &self.secondary);
        self.button(
            rect(width - 51., 10., 36., 36.),
            "Close app editor",
            Some(close),
        );
        self.divider(20., 57.);
    }

    /// A full-row native toggle with a compact orange track. The thumb position
    /// carries the state independently of color, including in increased contrast.
    fn float_switch(&mut self, on: bool, action: Option<&Action>) {
        let x = self.width - 57.;
        let color = if action.is_none() {
            NSColor::disabledControlTextColor()
        } else if on {
            self.accent.clone()
        } else {
            NSColor::secondaryLabelColor()
        };
        self.surface(rect(x, 71., 34., 20.), 10., &color, None);
        self.surface(
            rect(x + if on { 16. } else { 2. }, 73., 16., 16.),
            8.,
            &NSColor::whiteColor(),
            None,
        );
        let frame = self.frame(rect(10., 59., self.width - 20., 39.));
        let button = NSButton::initWithFrame(NSButton::alloc(self.mtm), frame);
        button.setButtonType(NSButtonType::OnOff);
        button.setBordered(false);
        button.setTitle(ns_string!(""));
        button.setState(if on {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        // SAFETY: Main thread, process-lifetime AppKit role constants. The live
        // button copies these strings; neither setter dispatches an action.
        unsafe {
            button.setAccessibilityRole(Some(NSAccessibilityCheckBoxRole));
            button.setAccessibilitySubrole(Some(NSAccessibilitySwitchSubrole));
        }
        self.control(&button, "Always float", action);
    }

    fn editor(&mut self, row: &Row) {
        let Row::Editor {
            app,
            close,
            toggle,
            destination,
            choose,
            manage,
        } = row
        else {
            return;
        };
        self.top -= 4.;
        let width = self.width;
        self.editor_header(app, close);

        self.symbol(
            "rectangle.on.rectangle",
            rect(23., 72., 17., 17.),
            &self.secondary,
        );
        self.text(
            "Always float",
            rect(51., 71., width - 120., 20.),
            14.,
            &text_color(toggle.as_ref()),
        );
        self.float_switch(app.floating, toggle.as_ref());

        self.symbol(
            "square.grid.2x2",
            rect(23., 107., 17., 17.),
            &self.secondary,
        );
        self.text(
            "Open on",
            rect(51., 106., 76., 20.),
            14.,
            &text_color(choose.as_ref()),
        );
        self.text(
            destination,
            rect(130., 107., width - 171., 19.),
            13.,
            &self.secondary,
        )
        .setAlignment(NSTextAlignment::Right);
        self.symbol(
            "chevron.right",
            rect(width - 36., 109., 12., 13.),
            &self.secondary,
        );
        self.button(
            rect(10., 98., width - 20., 36.),
            &format!("Open on {destination}"),
            choose.as_ref(),
        );
        self.divider(20., 138.);
        self.text(
            "Manage app rules…",
            rect(23., 152., width - 65., 20.),
            13.,
            &self.secondary,
        );
        self.symbol(
            "arrow.up.right",
            rect(width - 37., 154., 13., 14.),
            &self.secondary,
        );
        self.button(
            rect(10., 139., width - 20., 43.),
            "Manage app rules…",
            manage.as_ref(),
        );
        self.top += 4.;
    }

    fn command(
        &mut self,
        title: &str,
        symbol: &str,
        shortcut: Option<&str>,
        action: Option<&Action>,
        expanded: Option<bool>,
    ) {
        self.symbol(symbol, rect(17., 9., 17., 17.), &self.secondary);
        let trailing = if expanded.is_some() || shortcut.is_some() {
            45.
        } else {
            14.
        };
        self.text(
            title,
            rect(45., 8., self.width - 45. - trailing, 21.),
            14.,
            &text_color(action),
        );
        if let Some(keys) = shortcut {
            self.text(
                keys,
                rect(self.width - 51., 8., 33., 20.),
                14.,
                &self.secondary,
            )
            .setAlignment(NSTextAlignment::Right);
        }
        let mut name = title.to_owned();
        if let Some(open) = expanded {
            self.symbol(
                if open { "chevron.up" } else { "chevron.down" },
                rect(self.width - 33., 11., 14., 13.),
                &self.secondary,
            );
            name.push_str(if open { ", expanded" } else { ", collapsed" });
        }
        self.button(rect(7., 0., self.width - 14., COMMAND), &name, action);
    }
}

fn app_name(app: &TrayApp) -> &str {
    if !app.name.is_empty() {
        &app.name
    } else if !app.id.is_empty() {
        &app.id
    } else {
        "Unknown app"
    }
}

fn text_color(action: Option<&Action>) -> Retained<NSColor> {
    if action.is_some() {
        NSColor::labelColor()
    } else {
        NSColor::disabledControlTextColor()
    }
}
