#![allow(unsafe_code)]

//! Non-activating macOS `NSPanel` HUDs for Volume OSD and Secure Input warning (`TDD.md §7.3.4`, `C1`).
//!
//! Hard invariants enforced here:
//! - Subclasses `NSPanel` via `define_class!` overriding `canBecomeKeyWindow -> false` and
//!   `canBecomeMainWindow -> false` (with `std::panic::catch_unwind` at every method boundary).
//! - Explicitly sets `hidesOnDeactivate(false)` (otherwise `LSUIElement = YES` apps immediately
//!   hide `NSPanel`s), `setReleasedWhenClosed(false)` (prevents `AppKit` over-release UAF),
//!   `ignoresMouseEvents(true)`, and `NSWindowStyleMask::Borderless | NonactivatingPanel`.
//! - Uses `CanJoinAllSpaces | Stationary | IgnoresCycle | FullScreenAuxiliary` (strictly omitting
//!   mutually exclusive `Transient`, which raises `NSInvalidArgumentException` in `AppKit`) and
//!   `orderFrontRegardless()` so HUDs appear over native fullscreen Spaces without stealing focus.
//! - Places HUDs strictly via `NSScreen::screens(mtm)` matching `focused_monitor_id` (falling back
//!   to the `origin == (0.0, 0.0)` primary display; NEVER `NSScreen::mainScreen`).
//! - Uses a monotonic `volume_hud_gen: u64` counter for 1.5s auto-dismissal so rapid key-repeat
//!   never dismisses a newer HUD prematurely.

use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchTime};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSFloatingWindowLevel, NSFont, NSPanel, NSStatusWindowLevel,
    NSTextAlignment, NSTextField, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior, NSWindowLevel,
    NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSNumber, NSString, ns_string};

use crate::audio_math::parse_macos_monitor_cg_id;
use crate::native::secure_input::SecureInputCulprit;

/// Duration the Volume OSD remains visible before auto-dismissing (`1.5 s`, `C1`).
const VOLUME_HUD_DURATION: Duration = Duration::from_millis(1500);

define_class!(
    // SAFETY: `NonActivatingHudPanel` subclasses `NSPanel` on the Main Thread with no custom ivars.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "AeroGridNonActivatingHudPanel"]
    struct NonActivatingHudPanel;

    impl NonActivatingHudPanel {
        // SAFETY: Overrides `NSWindow.canBecomeKeyWindow` (`BOOL`) on Main Thread; body catches panics.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            std::panic::catch_unwind(|| false).unwrap_or(false)
        }

        // SAFETY: Overrides `NSWindow.canBecomeMainWindow` (`BOOL`) on Main Thread; body catches panics.
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            std::panic::catch_unwind(|| false).unwrap_or(false)
        }
    }
);

impl NonActivatingHudPanel {
    fn new_hud(mtm: MainThreadMarker, frame: CGRect, level: NSWindowLevel) -> Retained<Self> {
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let alloc = Self::alloc(mtm);
        // SAFETY: Invokes `NSPanel`'s designated initializer `initWithContentRect:styleMask:backing:defer:`
        // on the Main Thread (`mtm`), returning an initialized retained subclass instance.
        let panel: Retained<Self> = unsafe {
            msg_send![
                alloc,
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        panel.setHidesOnDeactivate(false);
        // SAFETY: `NonActivatingHudPanel` is owned by Rust `Retained<Self>`; disabling AppKit's
        // release-on-close avoids over-release UAF when `orderOut` or teardown runs (`C1`).
        unsafe {
            panel.setReleasedWhenClosed(false);
        }
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setIgnoresMouseEvents(true);
        panel.setLevel(level);
        // AppKit enforces mutual exclusion among `Managed`, `Transient`, and `Stationary` (`NSWindow.h`);
        // combining `Stationary | Transient` raises `NSInvalidArgumentException` (`SIGABRT`).
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel
    }
}

struct HudWindow {
    panel: Retained<NonActivatingHudPanel>,
    label: Retained<NSTextField>,
    width: f64,
    height: f64,
}

impl HudWindow {
    fn create(mtm: MainThreadMarker, width: f64, height: f64, level: NSWindowLevel) -> Self {
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height));
        let panel = NonActivatingHudPanel::new_hud(mtm, rect, level);

        let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), rect);
        effect.setMaterial(NSVisualEffectMaterial::HUDWindow);
        effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        effect.setState(NSVisualEffectState::Active);
        effect.setWantsLayer(true);

        let label_rect = CGRect::new(
            CGPoint::new(12.0, (height - 26.0) * 0.5),
            CGSize::new((width - 24.0).max(40.0), 26.0),
        );
        let label = NSTextField::initWithFrame(NSTextField::alloc(mtm), label_rect);
        label.setBezeled(false);
        label.setDrawsBackground(false);
        label.setEditable(false);
        label.setSelectable(false);
        label.setAlignment(NSTextAlignment::Center);
        label.setTextColor(Some(&NSColor::whiteColor()));
        label.setFont(Some(&NSFont::boldSystemFontOfSize(14.0)));

        effect.addSubview(&label);
        panel.setContentView(Some(&effect));

        Self {
            panel,
            label,
            width,
            height,
        }
    }

    fn show_text(
        &self,
        mtm: MainThreadMarker,
        text: &str,
        focused_monitor_id: Option<&str>,
        top_banner: bool,
    ) {
        let ns_text = NSString::from_str(text);
        self.label.setStringValue(&ns_text);
        if let Some(screen_frame) = resolve_hud_screen_frame(mtm, focused_monitor_id) {
            let x = screen_frame.origin.x + (screen_frame.size.width - self.width) * 0.5;
            let y = if top_banner {
                screen_frame.origin.y + screen_frame.size.height - self.height - 64.0
            } else {
                screen_frame.origin.y + 110.0
            };
            let target = CGRect::new(CGPoint::new(x, y), CGSize::new(self.width, self.height));
            self.panel.setFrame_display(target, true);
        }
        self.panel.orderFrontRegardless();
    }

    fn hide(&self) {
        self.panel.orderOut(None::<&AnyObject>);
    }
}

/// Resolves target screen's `AppKit` `visibleFrame` strictly via `NSScreen::screens(mtm)`
/// (NEVER `NSScreen::mainScreen`, `AGENTS.md §4`, `C1`).
fn resolve_hud_screen_frame(
    mtm: MainThreadMarker,
    focused_monitor_id: Option<&str>,
) -> Option<CGRect> {
    let screens = objc2_app_kit::NSScreen::screens(mtm);
    let count = screens.count();
    let key = ns_string!("NSScreenNumber");
    let want_cg_id: Option<u32> = focused_monitor_id.and_then(parse_macos_monitor_cg_id);

    let mut origin_primary: Option<CGRect> = None;
    let mut first_visible: Option<CGRect> = None;

    for idx in 0..count {
        let screen = screens.objectAtIndex(idx);
        let frame = screen.frame();
        let vis = screen.visibleFrame();
        if first_visible.is_none() {
            first_visible = Some(vis);
        }
        if frame.origin.x.abs() < 0.5 && frame.origin.y.abs() < 0.5 {
            origin_primary = Some(vis);
        }
        if let Some(target_id) = want_cg_id {
            let cg_id = screen
                .deviceDescription()
                .objectForKey(key)
                .and_then(|obj| obj.downcast::<NSNumber>().ok())
                .map(|n| n.unsignedIntValue());
            if cg_id == Some(target_id) {
                return Some(vis);
            }
        }
    }
    origin_primary.or(first_visible)
}

/// Main-Thread manager owning the non-activating Volume HUD and Secure Input HUD (`C1`).
pub(crate) struct MacOsHudManager {
    volume_hud: Option<HudWindow>,
    volume_hud_gen: u64,
    secure_input_hud: Option<HudWindow>,
}

impl std::fmt::Debug for MacOsHudManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsHudManager")
            .field("volume_hud_gen", &self.volume_hud_gen)
            .field("volume_hud_created", &self.volume_hud.is_some())
            .field("secure_input_hud_created", &self.secure_input_hud.is_some())
            .finish()
    }
}

impl MacOsHudManager {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            volume_hud: None,
            volume_hud_gen: 0,
            secure_input_hud: None,
        }
    }

    /// Shows the Volume OSD HUD on `focused_monitor_id` and returns the new monotonic generation
    /// for 1.5s auto-dismissal (`C1`).
    pub(crate) fn show_volume(
        &mut self,
        mtm: MainThreadMarker,
        percent: Option<u8>,
        muted: bool,
        focused_monitor_id: Option<&str>,
    ) -> u64 {
        let hud = self
            .volume_hud
            .get_or_insert_with(|| HudWindow::create(mtm, 220.0, 54.0, NSFloatingWindowLevel));
        let text = match (percent, muted) {
            (Some(pct), true) => format!("Volume: Muted ({pct}%)"),
            (Some(pct), false) => format!("Volume: {pct}%"),
            (None, true) => "Volume: Muted".to_owned(),
            (None, false) => "Volume: Unmuted".to_owned(),
        };
        hud.show_text(mtm, &text, focused_monitor_id, false);
        self.volume_hud_gen = self.volume_hud_gen.saturating_add(1);
        self.volume_hud_gen
    }

    /// Auto-dismisses the Volume OSD ONLY if `hud_gen` still matches the latest display generation.
    pub(crate) fn dismiss_volume_if_gen(&self, hud_gen: u64) {
        if self.volume_hud_gen == hud_gen {
            if let Some(ref hud) = self.volume_hud {
                hud.hide();
            }
        }
    }

    /// Schedules a 1.5s Main-Queue auto-dismiss check for `hud_gen`.
    pub(crate) fn schedule_volume_dismiss<F>(hud_gen: u64, on_dismiss: F)
    where
        F: FnOnce(u64) + Send + 'static,
    {
        let when = DispatchTime::NOW
            .time(i64::try_from(VOLUME_HUD_DURATION.as_nanos()).unwrap_or(1_500_000_000));
        let _ = DispatchQueue::main().after(when, move || {
            on_dismiss(hud_gen);
        });
    }

    /// Displays the non-activating Secure Input warning banner until Secure Input clears (`C1`, `C4`).
    pub(crate) fn show_secure_input(
        &mut self,
        mtm: MainThreadMarker,
        culprit: &SecureInputCulprit,
        focused_monitor_id: Option<&str>,
    ) {
        let hud = self
            .secure_input_hud
            .get_or_insert_with(|| HudWindow::create(mtm, 420.0, 48.0, NSStatusWindowLevel));
        let text = if culprit.exited {
            "Secure Input — App exited. Save work and log out.".to_owned()
        } else {
            format!(
                "Hotkeys paused — Secure Input active ({})",
                culprit.display_name
            )
        };
        hud.show_text(mtm, &text, focused_monitor_id, true);
    }

    /// Hides the Secure Input warning banner.
    pub(crate) fn hide_secure_input(&self) {
        if let Some(ref hud) = self.secure_input_hud {
            hud.hide();
        }
    }

    /// Orders out and drops all HUD panels cleanly during shutdown (`C1`, `H2`).
    pub(crate) fn teardown(&mut self) {
        if let Some(hud) = self.volume_hud.take() {
            hud.hide();
        }
        if let Some(hud) = self.secure_input_hud.take() {
            hud.hide();
        }
    }
}
