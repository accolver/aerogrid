//! Pure, zero-FFI 5-stage macOS Accessibility (`AXUIElement`) window classifier (`TDD.md §7.3`).
//!
//! Mirrors upstream `nikitabobko/AeroSpace` (`a35cf19`: `AxUiElementWindowType.swift`,
//! `KnownBundleId.swift`, `windowLevelCache.swift`, `MacApp.swift`, `normalizeLayoutReason.swift`)
//! with exact tri-state attribute / timeout short-circuiting so the full 137-fixture
//! `fixtures/ax-dumps/` corpus executes identically on Linux, macOS, and Windows CI.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::WindowDecision;

/// macOS lock screen bundle identifier excluded at Stage 1 to prevent false-positive GC storms.
pub const LOCK_SCREEN_BUNDLE_ID: &str = "com.apple.loginwindow";

/// Canonical Accessibility subrole constants (`AXSubrole`).
pub const AX_STANDARD_WINDOW_SUBROLE: &str = "AXStandardWindow";
pub const AX_DIALOG_SUBROLE: &str = "AXDialog";
pub const AX_FLOATING_WINDOW_SUBROLE: &str = "AXFloatingWindow";

/// Ghostty Quick Terminal `AXIdentifier` excluded as a self-managed popup.
pub const GHOSTTY_QUICK_TERMINAL_IDENTIFIER: &str = "com.mitchellh.ghostty.quickTerminal";

/// Xcode Open Quickly `AXIdentifier` excluded as a transient popup.
pub const XCODE_OPEN_QUICKLY_IDENTIFIER: &str = "open_quickly";

/// macOS `NSApplication.ActivationPolicy` values relevant to Stage 3–4 classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MacosActivationPolicy {
    Regular,
    Accessory,
    Prohibited,
}

/// CoreGraphics `kCGWindowLayer` classification (`windowLevelCache.swift`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacosWindowLevel {
    /// `kCGWindowLayer == 0` (`kCGNormalWindowLevel`).
    NormalWindow,
    /// `kCGWindowLayer == 3` (`kCGFloatingWindowLevel` / always-on-top PiP/overlays).
    AlwaysOnTopWindow,
    /// Any other CoreGraphics window layer value.
    Other(i32),
}

impl MacosWindowLevel {
    /// Maps a raw `kCGWindowLayer` integer to [`MacosWindowLevel`].
    #[must_use]
    pub const fn from_cg_layer(layer: i32) -> Self {
        match layer {
            0 => Self::NormalWindow,
            3 => Self::AlwaysOnTopWindow,
            other => Self::Other(other),
        }
    }

    /// Returns `true` iff this level represents the normal desktop window layer (`0`),
    /// including a non-canonical `Other(0)` constructed via deserialization or direct literals.
    #[must_use]
    pub const fn is_normal(self) -> bool {
        matches!(self, Self::NormalWindow | Self::Other(0))
    }
}

/// Known macOS application bundle IDs with explicit upstream heuristics (`KnownBundleId.swift`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KnownBundleId {
    OnePassword,
    ActivityMonitor,
    Alacritty,
    BraveBrowser,
    Chrome,
    CleanShotX,
    Codex,
    Emacs,
    Finder,
    Ghostty,
    Gimp,
    IphoneSimulator,
    ITerm2,
    Kitty,
    Outlook,
    PhotoBooth,
    Qutebrowser,
    Rex,
    ScreenStudio,
    Slack,
    Steam,
    WezTerm,
    WisprFlow,
    Xcode,
    ZenBrowser,
    Zoom,
    MozillaFirefox,
    MozillaFirefoxDeveloperEdition,
    MozillaFirefoxNightly,
    VsCode,
    VsCodium,
}

impl KnownBundleId {
    /// Parses a macOS bundle identifier into [`KnownBundleId`] when it matches an upstream entry.
    #[must_use]
    pub fn from_bundle_id(bundle_id: &str) -> Option<Self> {
        match bundle_id {
            "com.1password.1password" => Some(Self::OnePassword),
            "com.apple.ActivityMonitor" => Some(Self::ActivityMonitor),
            "org.alacritty" => Some(Self::Alacritty),
            "com.brave.Browser" => Some(Self::BraveBrowser),
            "com.google.Chrome" => Some(Self::Chrome),
            "pl.maketheweb.cleanshotx" => Some(Self::CleanShotX),
            "com.openai.codex" => Some(Self::Codex),
            "org.gnu.Emacs" => Some(Self::Emacs),
            "com.apple.finder" => Some(Self::Finder),
            "com.mitchellh.ghostty" => Some(Self::Ghostty),
            "org.gimp.gimp-2.10" => Some(Self::Gimp),
            "com.apple.iphonesimulator" => Some(Self::IphoneSimulator),
            "com.googlecode.iterm2" => Some(Self::ITerm2),
            "net.kovidgoyal.kitty" => Some(Self::Kitty),
            "com.microsoft.Outlook" => Some(Self::Outlook),
            "com.apple.PhotoBooth" => Some(Self::PhotoBooth),
            "org.qutebrowser.qutebrowser" => Some(Self::Qutebrowser),
            "com.superlogical.rex" => Some(Self::Rex),
            "com.timpler.screenstudio" => Some(Self::ScreenStudio),
            "com.tinyspeck.slackmacgap" => Some(Self::Slack),
            "com.valvesoftware.steam.helper" => Some(Self::Steam),
            "com.github.wez.wezterm" => Some(Self::WezTerm),
            "com.electron.wispr-flow" => Some(Self::WisprFlow),
            "com.apple.dt.Xcode" => Some(Self::Xcode),
            "app.zen-browser.zen" => Some(Self::ZenBrowser),
            "us.zoom.xos" => Some(Self::Zoom),
            "org.mozilla.firefox" => Some(Self::MozillaFirefox),
            "org.mozilla.firefoxdeveloperedition" => Some(Self::MozillaFirefoxDeveloperEdition),
            "org.mozilla.nightly" => Some(Self::MozillaFirefoxNightly),
            "com.microsoft.VSCode" => Some(Self::VsCode),
            "com.vscodium" => Some(Self::VsCodium),
            _ => None,
        }
    }

    /// Returns the canonical reverse-DNS bundle identifier string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnePassword => "com.1password.1password",
            Self::ActivityMonitor => "com.apple.ActivityMonitor",
            Self::Alacritty => "org.alacritty",
            Self::BraveBrowser => "com.brave.Browser",
            Self::Chrome => "com.google.Chrome",
            Self::CleanShotX => "pl.maketheweb.cleanshotx",
            Self::Codex => "com.openai.codex",
            Self::Emacs => "org.gnu.Emacs",
            Self::Finder => "com.apple.finder",
            Self::Ghostty => "com.mitchellh.ghostty",
            Self::Gimp => "org.gimp.gimp-2.10",
            Self::IphoneSimulator => "com.apple.iphonesimulator",
            Self::ITerm2 => "com.googlecode.iterm2",
            Self::Kitty => "net.kovidgoyal.kitty",
            Self::Outlook => "com.microsoft.Outlook",
            Self::PhotoBooth => "com.apple.PhotoBooth",
            Self::Qutebrowser => "org.qutebrowser.qutebrowser",
            Self::Rex => "com.superlogical.rex",
            Self::ScreenStudio => "com.timpler.screenstudio",
            Self::Slack => "com.tinyspeck.slackmacgap",
            Self::Steam => "com.valvesoftware.steam.helper",
            Self::WezTerm => "com.github.wez.wezterm",
            Self::WisprFlow => "com.electron.wispr-flow",
            Self::Xcode => "com.apple.dt.Xcode",
            Self::ZenBrowser => "app.zen-browser.zen",
            Self::Zoom => "us.zoom.xos",
            Self::MozillaFirefox => "org.mozilla.firefox",
            Self::MozillaFirefoxDeveloperEdition => "org.mozilla.firefoxdeveloperedition",
            Self::MozillaFirefoxNightly => "org.mozilla.nightly",
            Self::VsCode => "com.microsoft.VSCode",
            Self::VsCodium => "com.vscodium",
        }
    }

    /// Returns `true` for Firefox, Firefox Developer Edition, Firefox Nightly, and Zen Browser.
    #[must_use]
    pub const fn is_firefox(self) -> bool {
        matches!(
            self,
            Self::MozillaFirefox
                | Self::MozillaFirefoxDeveloperEdition
                | Self::MozillaFirefoxNightly
                | Self::ZenBrowser
        )
    }

    /// Returns `true` for VS Code and `VSCodium`.
    #[must_use]
    pub const fn is_vscode(self) -> bool {
        matches!(self, Self::VsCode | Self::VsCodium)
    }

    /// Returns `true` for Zoom (`us.zoom.xos`, zero-pixel corner-park sliver quirk `#527`).
    #[must_use]
    pub const fn is_zoom(self) -> bool {
        matches!(self, Self::Zoom)
    }

    /// Returns `true` if upstream applies the non-normal `windowLevel` popup filter to this app.
    #[must_use]
    pub const fn uses_window_level_popup_filter(self) -> bool {
        self.is_firefox()
            || matches!(
                self,
                Self::Slack
                    | Self::Chrome
                    | Self::BraveBrowser
                    | Self::ScreenStudio
                    | Self::CleanShotX
                    | Self::ITerm2
                    | Self::Outlook
                    | Self::Codex
                    | Self::WisprFlow
                    | Self::Finder
            )
    }

    /// Returns `true` if upstream exempts this app from the missing/disabled fullscreen-button
    /// dialog heuristic (e.g., buttonless terminals, GIMP, Chrome drag-out race, VS Code).
    #[must_use]
    pub const fn is_exempt_from_fullscreen_button_dialog_heuristic(self) -> bool {
        self.is_vscode()
            || matches!(
                self,
                Self::Gimp
                    | Self::Chrome
                    | Self::ActivityMonitor
                    | Self::Alacritty
                    | Self::Kitty
                    | Self::WezTerm
                    | Self::Qutebrowser
                    | Self::ITerm2
                    | Self::Emacs
                    | Self::Steam
            )
    }
}

/// Classification failure returned when an AX attribute lookup timed out (`kAXErrorCannotComplete`).
///
/// Matches upstream `ResOrTimeout.timeout`: callers MUST abort classification without guessing or
/// garbage-collecting the window so hung apps are never misclassified as popups or dialogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacosClassifyError {
    TimedOut,
}

impl fmt::Display for MacosClassifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("macOS Accessibility attribute read timed out"),
        }
    }
}

impl core::error::Error for MacosClassifyError {}

/// Tri-state Accessibility attribute fetch result matching upstream `AxResult<T>.asResOrTimeout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AxAttr<T> {
    /// Attribute succeeded with value `T`.
    Present(T),
    /// Attribute failed with a non-timeout AX error or `null` (Swift `.fail` -> `.succ(nil)`).
    #[default]
    Missing,
    /// Attribute timed out (`kAXErrorCannotComplete` -> Swift `.timeout`).
    TimedOut,
}

impl<T> AxAttr<T> {
    /// Converts an `Option<T>` into [`AxAttr::Present`] or [`AxAttr::Missing`].
    #[must_use]
    pub fn from_option(opt: Option<T>) -> Self {
        match opt {
            Some(v) => Self::Present(v),
            None => Self::Missing,
        }
    }

    /// Extracts `Option<&T>`, propagating [`MacosClassifyError::TimedOut`] if timed out.
    ///
    /// # Errors
    /// Returns [`MacosClassifyError::TimedOut`] when the attribute read timed out.
    pub const fn resolve(&self) -> Result<Option<&T>, MacosClassifyError> {
        match self {
            Self::Present(v) => Ok(Some(v)),
            Self::Missing => Ok(None),
            Self::TimedOut => Err(MacosClassifyError::TimedOut),
        }
    }
}

/// Tri-state Accessibility button attribute (`AXCloseButton`, `AXFullScreenButton`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AxButtonState {
    /// Button attribute is absent / `null`.
    #[default]
    Missing,
    /// Button element exists with the given `AXEnabled` attribute state.
    Present { enabled: AxAttr<bool> },
    /// Fetching the button element itself timed out.
    TimedOut,
}

impl AxButtonState {
    /// Constructs a present button whose `AXEnabled` attribute is `Present(enabled)`.
    #[must_use]
    pub const fn present(enabled: bool) -> Self {
        Self::Present {
            enabled: AxAttr::Present(enabled),
        }
    }

    /// Constructs a button from an optional `AXEnabled` presence (`None` button -> `Missing`).
    #[must_use]
    pub const fn from_optional_enabled(button_present: bool, enabled: Option<bool>) -> Self {
        if !button_present {
            return Self::Missing;
        }
        Self::Present {
            enabled: match enabled {
                Some(v) => AxAttr::Present(v),
                None => AxAttr::Missing,
            },
        }
    }

    /// Returns `Ok(true)` if the button element is present (regardless of `AXEnabled`).
    ///
    /// # Errors
    /// Returns [`MacosClassifyError::TimedOut`] if fetching the button element timed out.
    pub const fn is_present(self) -> Result<bool, MacosClassifyError> {
        match self {
            Self::Present { .. } => Ok(true),
            Self::Missing => Ok(false),
            Self::TimedOut => Err(MacosClassifyError::TimedOut),
        }
    }

    /// Upstream `isButtonEnabled`: `button?.getIndividual(Ax.enabledAttr) == true ?? false`.
    ///
    /// # Errors
    /// Returns [`MacosClassifyError::TimedOut`] if either the button or its `AXEnabled` timed out.
    pub const fn is_enabled(self) -> Result<bool, MacosClassifyError> {
        match self {
            Self::Missing => Ok(false),
            Self::TimedOut => Err(MacosClassifyError::TimedOut),
            Self::Present { enabled } => match enabled {
                AxAttr::Present(v) => Ok(v),
                AxAttr::Missing => Ok(false),
                AxAttr::TimedOut => Err(MacosClassifyError::TimedOut),
            },
        }
    }
}

/// Reason a candidate macOS window or app is ignored at Stage 1 before AX inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacosIgnoreReason {
    /// `com.apple.loginwindow` — lock screen windows must never enter `WorldState`.
    LockScreen,
    /// `pid == self_pid` — sending AX IPC to our own process deadlocks/crashes.
    SelfPid,
    /// `_AXUIElementGetWindow` returned `0` / error (Finder desktop or phantom AX element).
    ZeroWindowId,
}

/// Stage 0 & Stage 1 pre-classification registration gate outcome (`TDD.md §7.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacosRegistrationGate {
    /// Safe to proceed into Stages 2–5 (`classify_macos_window_full`).
    Proceed,
    /// Stage 0: primary mouse button is currently down (`CGEventSourceButtonState`) on an
    /// unregistered window; defer registration until mouse-up so browser/editor tab drag-out
    /// (`#1001`) settles cleanly.
    DeferMouseDown,
    /// Stage 1: permanently exclude this process or phantom AX element.
    Ignore(MacosIgnoreReason),
}

/// Inputs to the Stage 0 & Stage 1 macOS window registration gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacosRegistrationContext<'a> {
    pub bundle_id: Option<&'a str>,
    pub pid: u32,
    pub self_pid: u32,
    pub cg_window_id: u32,
    /// Whether this `cg_window_id` is already registered in the Per-PID worker map.
    /// Upstream (`MacApp.swift:513-517`) only defers on mouse-down for brand-new windows.
    pub already_registered: bool,
    pub left_mouse_button_down: bool,
}

/// Evaluates Stage 1 permanent exclusions (`loginwindow`, `self_pid`, `cg_window_id == 0`)
/// strictly BEFORE Stage 0 drag-out mouse-down deferral (applied only to unregistered windows),
/// matching upstream `accessibility.swift:274` + `MacApp.swift:513-517`.
#[must_use]
pub fn evaluate_registration_gate(ctx: &MacosRegistrationContext<'_>) -> MacosRegistrationGate {
    if ctx.bundle_id == Some(LOCK_SCREEN_BUNDLE_ID) {
        return MacosRegistrationGate::Ignore(MacosIgnoreReason::LockScreen);
    }
    if ctx.pid == ctx.self_pid {
        return MacosRegistrationGate::Ignore(MacosIgnoreReason::SelfPid);
    }
    if ctx.cg_window_id == 0 {
        return MacosRegistrationGate::Ignore(MacosIgnoreReason::ZeroWindowId);
    }
    if !ctx.already_registered && ctx.left_mouse_button_down {
        return MacosRegistrationGate::DeferMouseDown;
    }
    MacosRegistrationGate::Proceed
}

/// Upstream 3-way `AxUiElementWindowType` classification (`window | dialog | popup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MacosAxWindowType {
    Window,
    Dialog,
    Popup,
}

/// Unconventional macOS native window state routed into shim containers (`normalizeLayoutReason.swift`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacosNativeWindowState {
    Normal,
    NativeFullscreen,
    NativeMinimized,
    HiddenApp,
}

/// Policy corresponding to `automatically-unhide-macos-hidden-apps` in `aerospace.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacosHiddenAppPolicy {
    /// Park windows of hidden macOS apps in the hidden-apps shim container (`false`).
    ParkHiddenApps,
    /// Unhide hidden apps automatically rather than parking (`true`).
    AutomaticallyUnhide,
}

impl MacosHiddenAppPolicy {
    #[must_use]
    pub const fn from_config_flag(automatically_unhide_macos_hidden_apps: bool) -> Self {
        if automatically_unhide_macos_hidden_apps {
            Self::AutomaticallyUnhide
        } else {
            Self::ParkHiddenApps
        }
    }
}

/// Orthogonal classification output preserving BOTH the underlying base layout decision
/// (`Tile` / `Float` / `Popup` / `Ignore`, used for `restore_to` upon exiting native fullscreen
/// or unminimizing) AND the current macOS unconventional native state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MacosWindowClassification {
    /// Underlying window kind (`Tile`, `Float`, `Popup`, or `Ignore`). Never collapses `Float`
    /// into `Fullscreen`, so exiting native fullscreen restores dialogs/floating apps faithfully.
    pub base_decision: WindowDecision,
    /// Current unconventional native state (`Normal`, `NativeFullscreen`, `NativeMinimized`, `HiddenApp`).
    pub native_state: MacosNativeWindowState,
}

impl MacosWindowClassification {
    /// Projects this orthogonal classification into a single canonical [`WindowDecision`],
    /// surfacing [`WindowDecision::Fullscreen`] for managed non-popup windows currently in macOS
    /// native fullscreen.
    #[must_use]
    pub const fn effective_decision(self) -> WindowDecision {
        match self.base_decision {
            WindowDecision::Ignore => WindowDecision::Ignore,
            WindowDecision::Popup => WindowDecision::Popup,
            WindowDecision::Tile | WindowDecision::Float | WindowDecision::Fullscreen => {
                if matches!(self.native_state, MacosNativeWindowState::NativeFullscreen) {
                    WindowDecision::Fullscreen
                } else {
                    self.base_decision
                }
            }
        }
    }
}

/// Complete pure-data snapshot of a macOS window's AX, `NSRunningApplication`, and `CGWindowLayer`
/// properties required by Stages 2–5 (`TDD.md §7.3`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosAxSnapshot {
    /// Raw bundle identifier (`NSRunningApplication.bundleIdentifier`).
    pub bundle_id: Option<String>,
    /// `NSRunningApplication.activationPolicy`.
    pub activation_policy: MacosActivationPolicy,
    /// Cached `kCGWindowLayer` from `CGWindowListCopyWindowInfo`, if known.
    pub window_level: Option<MacosWindowLevel>,
    /// Native `CGWindowID` from `_AXUIElementGetWindow`. `0` is ignored at Stage 1.
    pub cg_window_id: u32,
    /// `AXFocusedWindow`'s `CGWindowID` on the owning `AXApplication`, if readable.
    pub app_focused_window_id: AxAttr<u32>,
    /// `AXSubrole` of the window element.
    pub subrole: AxAttr<String>,
    /// `AXIdentifier` of the window element.
    pub identifier: AxAttr<String>,
    /// `AXTitle` of the window element.
    pub title: AxAttr<String>,
    /// `AXFocused` boolean attribute on the window element.
    pub is_focused: AxAttr<bool>,
    /// `AXMain` boolean attribute on the window element.
    pub is_main: AxAttr<bool>,
    /// `AXFullScreen` boolean attribute on the window element.
    pub is_fullscreen: AxAttr<bool>,
    /// `AXMinimized` boolean attribute on the window element.
    pub is_minimized: AxAttr<bool>,
    /// `AXCloseButton` element state.
    pub close_button: AxButtonState,
    /// `AXFullScreenButton` element state.
    pub fullscreen_button: AxButtonState,
    /// `AXZoomButton` element state.
    pub zoom_button: AxButtonState,
    /// `AXMinimizeButton` element state.
    pub minimize_button: AxButtonState,
}

impl Default for MacosAxSnapshot {
    fn default() -> Self {
        Self {
            bundle_id: None,
            activation_policy: MacosActivationPolicy::Regular,
            window_level: Some(MacosWindowLevel::NormalWindow),
            cg_window_id: 1,
            app_focused_window_id: AxAttr::Missing,
            subrole: AxAttr::Missing,
            identifier: AxAttr::Missing,
            title: AxAttr::Missing,
            is_focused: AxAttr::Missing,
            is_main: AxAttr::Missing,
            is_fullscreen: AxAttr::Missing,
            is_minimized: AxAttr::Missing,
            close_button: AxButtonState::Missing,
            fullscreen_button: AxButtonState::Missing,
            zoom_button: AxButtonState::Missing,
            minimize_button: AxButtonState::Missing,
        }
    }
}

impl MacosAxSnapshot {
    /// Resolves `self.bundle_id` into [`KnownBundleId`], if recognized by upstream heuristics.
    #[must_use]
    pub fn known_bundle_id(&self) -> Option<KnownBundleId> {
        self.bundle_id
            .as_deref()
            .and_then(KnownBundleId::from_bundle_id)
    }

    /// Evaluates unconventional macOS native window state directly from tri-state `is_fullscreen`
    /// and `is_minimized` attributes (`normalizeLayoutReason.swift`).
    ///
    /// Propagates [`MacosClassifyError::TimedOut`] whenever a consulted native-state attribute
    /// timed out so `normalizeLayoutReason` NEVER falsely ejects a hung fullscreen or minimized
    /// window back into `Normal`.
    ///
    /// # Errors
    /// Returns [`MacosClassifyError::TimedOut`] if `is_fullscreen` (or `is_minimized` when not
    /// fullscreen) timed out.
    pub const fn native_window_state(
        &self,
        app_is_hidden: bool,
        hidden_app_policy: MacosHiddenAppPolicy,
    ) -> Result<MacosNativeWindowState, MacosClassifyError> {
        match self.is_fullscreen {
            AxAttr::Present(true) => return Ok(MacosNativeWindowState::NativeFullscreen),
            AxAttr::TimedOut => return Err(MacosClassifyError::TimedOut),
            AxAttr::Present(false) | AxAttr::Missing => {}
        }
        match self.is_minimized {
            AxAttr::Present(true) => return Ok(MacosNativeWindowState::NativeMinimized),
            AxAttr::TimedOut => return Err(MacosClassifyError::TimedOut),
            AxAttr::Present(false) | AxAttr::Missing => {}
        }
        Ok(classify_native_window_state(
            false,
            false,
            app_is_hidden,
            hidden_app_policy,
        ))
    }

    /// Computes the `AxNativeTabGroupFingerprint` used to detect atomic native-tab handle remaps
    /// (`TDD.md §7.3.2`, upstream `MacApp.swift:455-494`).
    ///
    /// # Errors
    /// Returns [`MacosClassifyError::TimedOut`] if any of the 4 fingerprinted attributes timed out.
    pub fn native_tab_fingerprint(
        &self,
    ) -> Result<AxNativeTabGroupFingerprint, MacosClassifyError> {
        let subrole = self.subrole.resolve()?.cloned().unwrap_or_default();
        let has_close_button = self.close_button.is_present()?;
        let has_fullscreen_button = self.fullscreen_button.is_present()?;
        let has_minimize_button = self.minimize_button.is_present()?;
        Ok(AxNativeTabGroupFingerprint {
            ax_subrole: subrole,
            has_close_button,
            has_fullscreen_button,
            has_minimize_button,
        })
    }
}

/// Exact port of upstream `AxUiElementMock.isWindowHeuristic` (`AxUiElementWindowType.swift:117`).
///
/// Returns `Ok(true)` for real windows (tileable or floating dialogs) and `Ok(false)` for popups.
///
/// # Errors
/// Returns [`MacosClassifyError::TimedOut`] when a consulted AX attribute timed out.
pub fn is_window_heuristic(snapshot: &MacosAxSnapshot) -> Result<bool, MacosClassifyError> {
    let known = snapshot.known_bundle_id();

    if !snapshot
        .window_level
        .is_some_and(MacosWindowLevel::is_normal)
        && known.is_some_and(KnownBundleId::uses_window_level_popup_filter)
    {
        return Ok(false);
    }

    if known == Some(KnownBundleId::Ghostty)
        && snapshot.identifier.resolve()?.map(String::as_str)
            == Some(GHOSTTY_QUICK_TERMINAL_IDENTIFIER)
    {
        return Ok(false);
    }

    if known == Some(KnownBundleId::Xcode)
        && snapshot.identifier.resolve()?.map(String::as_str) == Some(XCODE_OPEN_QUICKLY_IDENTIFIER)
    {
        return Ok(false);
    }

    if known == Some(KnownBundleId::ITerm2) && !snapshot.fullscreen_button.is_present()? {
        return Ok(false);
    }

    if snapshot.activation_policy == MacosActivationPolicy::Accessory
        && !snapshot.close_button.is_present()?
        && known != Some(KnownBundleId::Steam)
    {
        return Ok(false);
    }

    if known == Some(KnownBundleId::Emacs)
        && snapshot.subrole.resolve()?.map(String::as_str) == Some(AX_FLOATING_WINDOW_SUBROLE)
    {
        return Ok(false);
    }

    if !known.is_some_and(KnownBundleId::is_firefox) {
        return is_window_heuristic_non_firefox(snapshot);
    }

    is_window_heuristic_firefox(snapshot)
}

fn is_window_heuristic_firefox(snapshot: &MacosAxSnapshot) -> Result<bool, MacosClassifyError> {
    if snapshot.close_button.is_present()?
        || snapshot.fullscreen_button.is_present()?
        || snapshot.zoom_button.is_present()?
        || snapshot.minimize_button.is_present()?
        || snapshot.is_focused.resolve()?.copied() == Some(true)
        || snapshot.is_main.resolve()?.copied() == Some(true)
        || is_focused_window_of_app(snapshot)?
        || snapshot.subrole.resolve()?.map(String::as_str) == Some(AX_STANDARD_WINDOW_SUBROLE)
    {
        Ok(true)
    } else {
        Ok(false)
    }
}

fn is_window_heuristic_non_firefox(snapshot: &MacosAxSnapshot) -> Result<bool, MacosClassifyError> {
    // Upstream `isWindowHeuristicOld` (0.18.3 hotfix, AxUiElementWindowType.swift:199-228):
    // Note that `is_focused == Some(false)` is strictly `false` when `is_focused` is `Missing`
    // (Swift `Optional<Bool>.none == false` evaluates to `false`).
    let is_weird_popup = !snapshot.close_button.is_present()?
        && !snapshot.fullscreen_button.is_present()?
        && !snapshot.zoom_button.is_present()?
        && !snapshot.minimize_button.is_present()?
        && snapshot.is_focused.resolve()?.copied() == Some(false)
        && snapshot.is_main.resolve()?.copied() == Some(false)
        && !is_focused_window_of_app(snapshot)?
        && snapshot.subrole.resolve()?.map(String::as_str) != Some(AX_STANDARD_WINDOW_SUBROLE)
        && is_empty_or_generic_window_title(snapshot)?;

    if is_weird_popup {
        return Ok(false);
    }

    Ok(matches!(
        snapshot.subrole.resolve()?.map(String::as_str),
        Some(AX_STANDARD_WINDOW_SUBROLE | AX_DIALOG_SUBROLE | AX_FLOATING_WINDOW_SUBROLE)
    ))
}

fn is_focused_window_of_app(snapshot: &MacosAxSnapshot) -> Result<bool, MacosClassifyError> {
    let focused_id = snapshot.app_focused_window_id.resolve()?.copied();
    // Upstream `windowOrNil` discards `kCGNullWindowID (0)`, so `0` can never match as focused.
    Ok(snapshot.cg_window_id != 0 && focused_id == Some(snapshot.cg_window_id))
}

fn is_empty_or_generic_window_title(
    snapshot: &MacosAxSnapshot,
) -> Result<bool, MacosClassifyError> {
    let title = snapshot.title.resolve()?.map_or("", String::as_str);
    Ok(title.is_empty() || title == "Window")
}

/// Exact port of upstream `AxUiElementMock.isDialogHeuristic` (`AxUiElementWindowType.swift:21`).
///
/// Returns `Ok(true)` if the window should default to floating (dialog/utility/PiP) rather than
/// tiling.
///
/// # Errors
/// Returns [`MacosClassifyError::TimedOut`] when a consulted AX attribute timed out.
pub fn is_dialog_heuristic(snapshot: &MacosAxSnapshot) -> Result<bool, MacosClassifyError> {
    let known = snapshot.known_bundle_id();

    if known == Some(KnownBundleId::OnePassword)
        && !snapshot
            .window_level
            .is_some_and(MacosWindowLevel::is_normal)
    {
        return Ok(true);
    }

    if known == Some(KnownBundleId::IphoneSimulator) {
        return Ok(true);
    }

    let subrole = snapshot.subrole.resolve()?.map(String::as_str);
    if subrole != Some(AX_STANDARD_WINDOW_SUBROLE) && known != Some(KnownBundleId::Qutebrowser) {
        return Ok(true);
    }

    if known.is_some_and(KnownBundleId::is_firefox) && !snapshot.minimize_button.is_enabled()? {
        return Ok(true);
    }

    if known == Some(KnownBundleId::PhotoBooth) {
        return Ok(true);
    }

    if known == Some(KnownBundleId::Ghostty) {
        return Ok(!snapshot.fullscreen_button.is_enabled()? && snapshot.close_button.is_enabled()?);
    }

    if known == Some(KnownBundleId::Rex) {
        return match snapshot.fullscreen_button {
            AxButtonState::TimedOut => Err(MacosClassifyError::TimedOut),
            AxButtonState::Missing => Ok(true),
            AxButtonState::Present { enabled } => {
                let not_enabled = enabled.resolve()?.copied() != Some(true);
                Ok(not_enabled && snapshot.close_button.is_enabled()?)
            }
        };
    }

    if !snapshot.fullscreen_button.is_enabled()?
        && !known.is_some_and(KnownBundleId::is_exempt_from_fullscreen_button_dialog_heuristic)
    {
        return Ok(true);
    }

    Ok(false)
}

/// Computes upstream's 3-way [`MacosAxWindowType`] (`window | dialog | popup`).
///
/// # Errors
/// Returns [`MacosClassifyError::TimedOut`] if any consulted AX attribute timed out.
pub fn ax_window_type(snapshot: &MacosAxSnapshot) -> Result<MacosAxWindowType, MacosClassifyError> {
    if !is_window_heuristic(snapshot)? {
        return Ok(MacosAxWindowType::Popup);
    }
    if is_dialog_heuristic(snapshot)? {
        Ok(MacosAxWindowType::Dialog)
    } else {
        Ok(MacosAxWindowType::Window)
    }
}

/// Full orthogonal macOS window classification (`base_decision` + `native_state`) for
/// `aero-backend-macos` (`TDD.md §7.3`).
///
/// Preserves `base_decision` (`Tile` vs `Float`) even when `native_state` is `NativeFullscreen`
/// or `NativeMinimized` so exiting fullscreen/unminimizing restores the window's true layout.
///
/// Unlike [`classify_macos_window`], this strictly propagates [`MacosClassifyError::TimedOut`] on
/// `is_fullscreen` / `is_minimized` so callers performing `normalizeLayoutReason` ticks never
/// falsely transition a hung fullscreen/minimized window back to `Normal`.
///
/// # Errors
/// Returns [`MacosClassifyError::TimedOut`] if any consulted AX attribute timed out.
pub fn classify_macos_window_full(
    snapshot: &MacosAxSnapshot,
    app_is_hidden: bool,
    hidden_app_policy: MacosHiddenAppPolicy,
) -> Result<MacosWindowClassification, MacosClassifyError> {
    if snapshot.bundle_id.as_deref() == Some(LOCK_SCREEN_BUNDLE_ID) || snapshot.cg_window_id == 0 {
        return Ok(MacosWindowClassification {
            base_decision: WindowDecision::Ignore,
            native_state: MacosNativeWindowState::Normal,
        });
    }

    if !is_window_heuristic(snapshot)? {
        return Ok(MacosWindowClassification {
            base_decision: WindowDecision::Popup,
            native_state: MacosNativeWindowState::Normal,
        });
    }

    let base_decision = if is_dialog_heuristic(snapshot)? {
        WindowDecision::Float
    } else {
        WindowDecision::Tile
    };
    let native_state = snapshot.native_window_state(app_is_hidden, hidden_app_policy)?;

    Ok(MacosWindowClassification {
        base_decision,
        native_state,
    })
}

/// Convenience projection into a single canonical [`WindowDecision`].
///
/// Applies Stage 1 (`com.apple.loginwindow` / `cg_window_id == 0` -> [`WindowDecision::Ignore`]),
/// Stages 2–4 (`is_window_heuristic` -> [`WindowDecision::Popup`]), Stage 5 (`is_dialog_heuristic`
/// -> [`WindowDecision::Float`] vs [`WindowDecision::Tile`]), and degrades non-SDK `"AXFullScreen"`
/// timeouts/misses gracefully (`Present(true)` -> [`WindowDecision::Fullscreen`], matching upstream
/// `MacApp.swift:284` `isFullscreen.valueOrNil == true`).
///
/// Backend registration code that needs to preserve `restore_to` (`Tile` vs `Float`) across native
/// fullscreen transitions SHOULD call [`classify_macos_window_full`] directly.
///
/// # Errors
/// Returns [`MacosClassifyError::TimedOut`] if an AX attribute consulted by `is_window_heuristic`
/// or `is_dialog_heuristic` timed out.
pub fn classify_macos_window(
    snapshot: &MacosAxSnapshot,
) -> Result<WindowDecision, MacosClassifyError> {
    if snapshot.bundle_id.as_deref() == Some(LOCK_SCREEN_BUNDLE_ID) || snapshot.cg_window_id == 0 {
        return Ok(WindowDecision::Ignore);
    }

    if !is_window_heuristic(snapshot)? {
        return Ok(WindowDecision::Popup);
    }

    let base = if is_dialog_heuristic(snapshot)? {
        WindowDecision::Float
    } else {
        WindowDecision::Tile
    };

    if matches!(snapshot.is_fullscreen, AxAttr::Present(true)) {
        Ok(WindowDecision::Fullscreen)
    } else {
        Ok(base)
    }
}

/// Classifies a managed macOS window's native unconventional state with exact upstream precedence:
/// `NativeFullscreen > NativeMinimized > HiddenApp (when ParkHiddenApps) > Normal`.
#[must_use]
pub const fn classify_native_window_state(
    is_fullscreen: bool,
    is_minimized: bool,
    app_is_hidden: bool,
    hidden_app_policy: MacosHiddenAppPolicy,
) -> MacosNativeWindowState {
    if is_fullscreen {
        MacosNativeWindowState::NativeFullscreen
    } else if is_minimized {
        MacosNativeWindowState::NativeMinimized
    } else if matches!(hidden_app_policy, MacosHiddenAppPolicy::ParkHiddenApps) && app_is_hidden {
        MacosNativeWindowState::HiddenApp
    } else {
        MacosNativeWindowState::Normal
    }
}

/// Structural fingerprint of a macOS native tab group (`MacApp.swift:455`, `TDD.md §7.3.2`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AxNativeTabGroupFingerprint {
    pub ax_subrole: String,
    pub has_close_button: bool,
    pub has_fullscreen_button: bool,
    pub has_minimize_button: bool,
}

fn dedup_valid_window_fingerprints(
    windows: &[(u32, AxNativeTabGroupFingerprint)],
) -> Option<BTreeMap<u32, &AxNativeTabGroupFingerprint>> {
    let mut map: BTreeMap<u32, &AxNativeTabGroupFingerprint> = BTreeMap::new();
    for (wid, fp) in windows {
        // Ignore phantom `kCGNullWindowID (0)` entries (matching upstream `windowOrNil`).
        if *wid == 0 {
            continue;
        }
        if let Some(existing) = map.insert(*wid, fp) {
            // Same window ID reported twice with conflicting structural fingerprints -> ambiguous!
            if existing != fp {
                return None;
            }
        }
    }
    Some(map)
}

/// Detects an atomic macOS native-tab switch (1 disappeared `CGWindowID` + 1 appeared `CGWindowID`
/// with identical [`AxNativeTabGroupFingerprint`]) inside a single app's `AXWindows` diff
/// (`TDD.md §7.3.2`, upstream `MacApp.swift:364-421`).
///
/// Deduplicates repeated `CGWindowID` entries reported by `kAXWindowsAttribute` during animations,
/// ignores `kCGNullWindowID (0)` phantom elements, and returns `None` on conflicting duplicate
/// fingerprints, pure open/close events, or multi-window bursts.
#[must_use]
pub fn match_native_tab_remap(
    prev_windows: &[(u32, AxNativeTabGroupFingerprint)],
    curr_windows: &[(u32, AxNativeTabGroupFingerprint)],
) -> Option<(u32, u32)> {
    let prev_map = dedup_valid_window_fingerprints(prev_windows)?;
    let curr_map = dedup_valid_window_fingerprints(curr_windows)?;

    let mut removed: Option<(u32, &AxNativeTabGroupFingerprint)> = None;
    for (&wid, &fp) in &prev_map {
        if !curr_map.contains_key(&wid) {
            if removed.is_some() {
                return None;
            }
            removed = Some((wid, fp));
        }
    }

    let mut added: Option<(u32, &AxNativeTabGroupFingerprint)> = None;
    for (&wid, &fp) in &curr_map {
        if !prev_map.contains_key(&wid) {
            if added.is_some() {
                return None;
            }
            added = Some((wid, fp));
        }
    }

    let (old_wid, old_fp) = removed?;
    let (new_wid, new_fp) = added?;
    if old_fp == new_fp {
        Some((old_wid, new_wid))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard_tileable_snapshot() -> MacosAxSnapshot {
        MacosAxSnapshot {
            bundle_id: Some("com.apple.Terminal".to_owned()),
            activation_policy: MacosActivationPolicy::Regular,
            window_level: Some(MacosWindowLevel::NormalWindow),
            cg_window_id: 42,
            app_focused_window_id: AxAttr::Present(42),
            subrole: AxAttr::Present(AX_STANDARD_WINDOW_SUBROLE.to_owned()),
            identifier: AxAttr::Missing,
            title: AxAttr::Present("<redacted>".to_owned()),
            is_focused: AxAttr::Present(true),
            is_main: AxAttr::Present(true),
            is_fullscreen: AxAttr::Present(false),
            is_minimized: AxAttr::Present(false),
            close_button: AxButtonState::present(true),
            fullscreen_button: AxButtonState::present(true),
            zoom_button: AxButtonState::present(true),
            minimize_button: AxButtonState::present(true),
        }
    }

    #[test]
    fn stage0_and_stage1_registration_gates_enforce_precedence() {
        let base = MacosRegistrationContext {
            bundle_id: Some("com.apple.Terminal"),
            pid: 500,
            self_pid: 100,
            cg_window_id: 77,
            already_registered: false,
            left_mouse_button_down: false,
        };
        assert_eq!(
            evaluate_registration_gate(&base),
            MacosRegistrationGate::Proceed
        );
        // Stage 1 exclusions MUST win even when `left_mouse_button_down == true` (M1)!
        assert_eq!(
            evaluate_registration_gate(&MacosRegistrationContext {
                bundle_id: Some(LOCK_SCREEN_BUNDLE_ID),
                left_mouse_button_down: true,
                ..base
            }),
            MacosRegistrationGate::Ignore(MacosIgnoreReason::LockScreen)
        );
        assert_eq!(
            evaluate_registration_gate(&MacosRegistrationContext {
                pid: 100,
                left_mouse_button_down: true,
                ..base
            }),
            MacosRegistrationGate::Ignore(MacosIgnoreReason::SelfPid)
        );
        assert_eq!(
            evaluate_registration_gate(&MacosRegistrationContext {
                cg_window_id: 0,
                left_mouse_button_down: true,
                ..base
            }),
            MacosRegistrationGate::Ignore(MacosIgnoreReason::ZeroWindowId)
        );
        // Stage 0 defers ONLY unregistered windows while mouse button is down.
        assert_eq!(
            evaluate_registration_gate(&MacosRegistrationContext {
                left_mouse_button_down: true,
                ..base
            }),
            MacosRegistrationGate::DeferMouseDown
        );
        assert_eq!(
            evaluate_registration_gate(&MacosRegistrationContext {
                already_registered: true,
                left_mouse_button_down: true,
                ..base
            }),
            MacosRegistrationGate::Proceed
        );
    }

    #[test]
    fn known_bundle_heuristics_have_full_mutation_coverage() {
        // PhotoBooth always floats as Dialog even with enabled fullscreen button.
        let mut pb = standard_tileable_snapshot();
        pb.bundle_id = Some("com.apple.PhotoBooth".to_owned());
        assert_eq!(ax_window_type(&pb), Ok(MacosAxWindowType::Dialog));

        // Every app in `uses_window_level_popup_filter` turns Popup on non-normal level,
        // and stays Tile on both `NormalWindow` and non-canonical `Other(0)` (M3)!
        for bundle in [
            "com.tinyspeck.slackmacgap",
            "com.google.Chrome",
            "com.brave.Browser",
            "com.timpler.screenstudio",
            "pl.maketheweb.cleanshotx",
            "com.googlecode.iterm2",
            "com.microsoft.Outlook",
            "com.openai.codex",
            "com.electron.wispr-flow",
            "com.apple.finder",
            "org.mozilla.firefox",
            "org.mozilla.firefoxdeveloperedition",
            "org.mozilla.nightly",
            "app.zen-browser.zen",
        ] {
            let mut s = standard_tileable_snapshot();
            s.bundle_id = Some(bundle.to_owned());
            s.window_level = Some(MacosWindowLevel::AlwaysOnTopWindow);
            assert_eq!(ax_window_type(&s), Ok(MacosAxWindowType::Popup), "{bundle}");
            s.window_level = Some(MacosWindowLevel::Other(0));
            assert_eq!(
                ax_window_type(&s),
                Ok(MacosAxWindowType::Window),
                "{bundle}"
            );
        }

        // 1Password treats `Other(0)` as normal (Tile) and `AlwaysOnTopWindow` as Dialog.
        let mut op = standard_tileable_snapshot();
        op.bundle_id = Some("com.1password.1password".to_owned());
        op.window_level = Some(MacosWindowLevel::Other(0));
        assert_eq!(is_dialog_heuristic(&op), Ok(false));
        op.window_level = Some(MacosWindowLevel::AlwaysOnTopWindow);
        assert_eq!(is_dialog_heuristic(&op), Ok(true));

        // Every app in `is_exempt_from_fullscreen_button_dialog_heuristic` still tiles when
        // `AXFullScreenButton` is missing or disabled (e.g., buttonless terminals/GIMP/Emacs).
        for bundle in [
            "org.gimp.gimp-2.10",
            "com.google.Chrome",
            "com.apple.ActivityMonitor",
            "org.alacritty",
            "net.kovidgoyal.kitty",
            "com.github.wez.wezterm",
            "org.qutebrowser.qutebrowser",
            "com.googlecode.iterm2",
            "org.gnu.Emacs",
            "com.microsoft.VSCode",
            "com.vscodium",
            "com.valvesoftware.steam.helper",
        ] {
            let mut s = standard_tileable_snapshot();
            s.bundle_id = Some(bundle.to_owned());
            s.fullscreen_button = AxButtonState::present(false);
            assert_eq!(is_dialog_heuristic(&s), Ok(false), "{bundle}");
        }
    }

    #[test]
    fn timeout_short_circuiting_in_is_window_heuristic() {
        // Ghostty / Xcode identifier timeout.
        for bundle in ["com.mitchellh.ghostty", "com.apple.dt.Xcode"] {
            let mut s = standard_tileable_snapshot();
            s.bundle_id = Some(bundle.to_owned());
            s.identifier = AxAttr::TimedOut;
            assert_eq!(is_window_heuristic(&s), Err(MacosClassifyError::TimedOut));
        }

        // iTerm2 checks fullscreen_button presence ONLY: `Present { enabled: TimedOut }` succeeds!
        let mut iterm = standard_tileable_snapshot();
        iterm.bundle_id = Some("com.googlecode.iterm2".to_owned());
        iterm.fullscreen_button = AxButtonState::Present {
            enabled: AxAttr::TimedOut,
        };
        assert_eq!(is_window_heuristic(&iterm), Ok(true));
        iterm.fullscreen_button = AxButtonState::TimedOut;
        assert_eq!(
            is_window_heuristic(&iterm),
            Err(MacosClassifyError::TimedOut)
        );

        // Accessory app close_button timeout (non-Steam times out; Steam is exempt).
        let mut acc = standard_tileable_snapshot();
        acc.activation_policy = MacosActivationPolicy::Accessory;
        acc.close_button = AxButtonState::TimedOut;
        assert_eq!(is_window_heuristic(&acc), Err(MacosClassifyError::TimedOut));

        // Emacs subrole timeout.
        let mut emacs = standard_tileable_snapshot();
        emacs.bundle_id = Some("org.gnu.Emacs".to_owned());
        emacs.subrole = AxAttr::TimedOut;
        assert_eq!(
            is_window_heuristic(&emacs),
            Err(MacosClassifyError::TimedOut)
        );

        // Firefox 8-clause OR chain: first true short-circuits; all false then timeout -> TimedOut.
        let mut ff = MacosAxSnapshot {
            bundle_id: Some("org.mozilla.firefox".to_owned()),
            is_focused: AxAttr::Present(false),
            is_main: AxAttr::Present(false),
            app_focused_window_id: AxAttr::Present(999),
            subrole: AxAttr::TimedOut,
            ..MacosAxSnapshot::default()
        };
        assert_eq!(is_window_heuristic(&ff), Err(MacosClassifyError::TimedOut));
        ff.close_button = AxButtonState::Present {
            enabled: AxAttr::TimedOut,
        };
        assert_eq!(is_window_heuristic(&ff), Ok(true));

        // Non-Firefox 9-clause weird-popup AND chain: buttonless unfocused reaching title timeout.
        let mut weird = MacosAxSnapshot {
            is_focused: AxAttr::Present(false),
            is_main: AxAttr::Present(false),
            app_focused_window_id: AxAttr::Present(999),
            subrole: AxAttr::Present(AX_DIALOG_SUBROLE.to_owned()),
            title: AxAttr::TimedOut,
            ..MacosAxSnapshot::default()
        };
        assert_eq!(
            is_window_heuristic(&weird),
            Err(MacosClassifyError::TimedOut)
        );
        // Zero `cg_window_id` MUST NOT match `app_focused_window_id == Present(0)` (M2)!
        weird.title = AxAttr::Present(String::new());
        weird.cg_window_id = 0;
        weird.app_focused_window_id = AxAttr::Present(0);
        assert_eq!(is_window_heuristic(&weird), Ok(false));
    }

    #[test]
    fn timeout_short_circuiting_in_is_dialog_heuristic_and_error_trait() {
        // Error implements Display + core::error::Error (L2).
        let err: &dyn core::error::Error = &MacosClassifyError::TimedOut;
        assert!(err.to_string().contains("timed out"));

        // Firefox minimize_button timeout.
        let mut ff = standard_tileable_snapshot();
        ff.bundle_id = Some("org.mozilla.firefox".to_owned());
        ff.minimize_button = AxButtonState::TimedOut;
        assert_eq!(is_dialog_heuristic(&ff), Err(MacosClassifyError::TimedOut));

        // Ghostty: fullscreen enabled == true short-circuits before close_button timeout;
        // disabled + close timeout propagates TimedOut.
        let mut ghostty = standard_tileable_snapshot();
        ghostty.bundle_id = Some("com.mitchellh.ghostty".to_owned());
        ghostty.close_button = AxButtonState::TimedOut;
        assert_eq!(is_dialog_heuristic(&ghostty), Ok(false));
        ghostty.fullscreen_button = AxButtonState::present(false);
        assert_eq!(
            is_dialog_heuristic(&ghostty),
            Err(MacosClassifyError::TimedOut)
        );

        // Rex: all 4 branches (Missing, TimedOut, Present{enabled:TimedOut}, Present{enabled:true}).
        let mut rex = standard_tileable_snapshot();
        rex.bundle_id = Some("com.superlogical.rex".to_owned());
        rex.close_button = AxButtonState::TimedOut;
        rex.fullscreen_button = AxButtonState::Missing;
        assert_eq!(is_dialog_heuristic(&rex), Ok(true));
        rex.fullscreen_button = AxButtonState::TimedOut;
        assert_eq!(is_dialog_heuristic(&rex), Err(MacosClassifyError::TimedOut));
        rex.fullscreen_button = AxButtonState::Present {
            enabled: AxAttr::TimedOut,
        };
        assert_eq!(is_dialog_heuristic(&rex), Err(MacosClassifyError::TimedOut));
        rex.fullscreen_button = AxButtonState::present(true);
        assert_eq!(is_dialog_heuristic(&rex), Ok(false));

        // Even exempt apps propagate TimedOut on fullscreen_button (matching Swift line 79).
        let mut alacritty = standard_tileable_snapshot();
        alacritty.bundle_id = Some("org.alacritty".to_owned());
        alacritty.fullscreen_button = AxButtonState::TimedOut;
        assert_eq!(
            is_dialog_heuristic(&alacritty),
            Err(MacosClassifyError::TimedOut)
        );
    }

    #[test]
    fn full_classification_preserves_restore_to_and_handles_timeouts_and_minimized() {
        // Floating dialog (PhotoBooth) discovered in native fullscreen MUST preserve
        // `base_decision == Float` alongside `native_state == NativeFullscreen` (H2)!
        let mut pb_fs = standard_tileable_snapshot();
        pb_fs.bundle_id = Some("com.apple.PhotoBooth".to_owned());
        pb_fs.is_fullscreen = AxAttr::Present(true);
        let full = classify_macos_window_full(&pb_fs, false, MacosHiddenAppPolicy::ParkHiddenApps);
        assert_eq!(
            full,
            Ok(MacosWindowClassification {
                base_decision: WindowDecision::Float,
                native_state: MacosNativeWindowState::NativeFullscreen,
            })
        );
        assert_eq!(
            full.map(MacosWindowClassification::effective_decision),
            Ok(WindowDecision::Fullscreen)
        );

        // Strict `classify_macos_window_full` propagates timeout on `is_fullscreen` / `is_minimized`,
        // while `classify_macos_window` degrades non-SDK `"AXFullScreen"` timeouts to base decision.
        let mut fs_to = standard_tileable_snapshot();
        fs_to.is_fullscreen = AxAttr::TimedOut;
        assert_eq!(
            classify_macos_window_full(&fs_to, false, MacosHiddenAppPolicy::ParkHiddenApps),
            Err(MacosClassifyError::TimedOut)
        );
        assert_eq!(classify_macos_window(&fs_to), Ok(WindowDecision::Tile));

        let mut min_to = standard_tileable_snapshot();
        min_to.is_minimized = AxAttr::TimedOut;
        assert_eq!(
            min_to.native_window_state(false, MacosHiddenAppPolicy::ParkHiddenApps),
            Err(MacosClassifyError::TimedOut)
        );
        min_to.is_minimized = AxAttr::Present(true);
        assert_eq!(
            min_to.native_window_state(true, MacosHiddenAppPolicy::ParkHiddenApps),
            Ok(MacosNativeWindowState::NativeMinimized)
        );

        // Stage 1 guards and missing-focus dialog vs weird-popup boundary.
        let mut lock = standard_tileable_snapshot();
        lock.bundle_id = Some(LOCK_SCREEN_BUNDLE_ID.to_owned());
        assert_eq!(classify_macos_window(&lock), Ok(WindowDecision::Ignore));

        let mut missing_focus_dialog = MacosAxSnapshot {
            subrole: AxAttr::Present(AX_DIALOG_SUBROLE.to_owned()),
            title: AxAttr::Present(String::new()),
            is_focused: AxAttr::Missing,
            is_main: AxAttr::Missing,
            ..MacosAxSnapshot::default()
        };
        assert_eq!(
            ax_window_type(&missing_focus_dialog),
            Ok(MacosAxWindowType::Dialog)
        );
        missing_focus_dialog.is_focused = AxAttr::Present(false);
        missing_focus_dialog.is_main = AxAttr::Present(false);
        assert_eq!(
            ax_window_type(&missing_focus_dialog),
            Ok(MacosAxWindowType::Popup)
        );
        missing_focus_dialog.title = AxAttr::Present("Window".to_owned());
        assert_eq!(
            ax_window_type(&missing_focus_dialog),
            Ok(MacosAxWindowType::Popup)
        );
    }

    #[test]
    fn native_tab_remap_deduplicates_ignores_zero_wid_and_checks_fingerprint_timeouts() {
        let mut snap = standard_tileable_snapshot();
        // `Present { enabled: TimedOut }` still fingerprints cleanly (only presence is checked).
        snap.close_button = AxButtonState::Present {
            enabled: AxAttr::TimedOut,
        };
        let Ok(fp_main) = snap.native_tab_fingerprint() else {
            panic!("fingerprint should ignore button enabled timeout");
        };
        snap.fullscreen_button = AxButtonState::TimedOut;
        assert_eq!(
            snap.native_tab_fingerprint(),
            Err(MacosClassifyError::TimedOut)
        );

        let fp_dialog = AxNativeTabGroupFingerprint {
            ax_subrole: AX_DIALOG_SUBROLE.to_owned(),
            has_close_button: true,
            has_fullscreen_button: false,
            has_minimize_button: false,
        };

        // Duplicate `wid` with identical fingerprint MUST still detect the 1-to-1 tab swap (H1)!
        assert_eq!(
            match_native_tab_remap(
                &[
                    (10, fp_main.clone()),
                    (11, fp_main.clone()),
                    (11, fp_main.clone()),
                ],
                &[(10, fp_main.clone()), (12, fp_main.clone())],
            ),
            Some((11, 12))
        );
        assert_eq!(
            match_native_tab_remap(
                &[(10, fp_main.clone()), (11, fp_main.clone())],
                &[
                    (10, fp_main.clone()),
                    (12, fp_main.clone()),
                    (12, fp_main.clone()),
                ],
            ),
            Some((11, 12))
        );
        // Conflicting fingerprints for same `wid` -> None.
        assert_eq!(
            match_native_tab_remap(
                &[(11, fp_main.clone()), (11, fp_dialog.clone())],
                &[(12, fp_main.clone())],
            ),
            None
        );
        // Phantom `cg_window_id == 0` MUST NEVER remap (H1)!
        assert_eq!(
            match_native_tab_remap(&[(11, fp_main.clone())], &[(0, fp_main.clone())]),
            None
        );
        // Empty, open-only, close-only, unchanged, mismatched, and multi-window bursts -> None.
        assert_eq!(match_native_tab_remap(&[], &[]), None);
        assert_eq!(match_native_tab_remap(&[], &[(12, fp_main.clone())]), None);
        assert_eq!(match_native_tab_remap(&[(11, fp_main.clone())], &[]), None);
        assert_eq!(
            match_native_tab_remap(&[(11, fp_main.clone())], &[(11, fp_main.clone())]),
            None
        );
        assert_eq!(
            match_native_tab_remap(&[(11, fp_dialog)], &[(12, fp_main.clone())]),
            None
        );
        assert_eq!(
            match_native_tab_remap(
                &[(10, fp_main.clone()), (11, fp_main.clone())],
                &[(12, fp_main.clone()), (13, fp_main)],
            ),
            None
        );
    }

    #[test]
    fn known_bundle_id_roundtrips_all_variants() {
        let all = [
            KnownBundleId::OnePassword,
            KnownBundleId::ActivityMonitor,
            KnownBundleId::Alacritty,
            KnownBundleId::BraveBrowser,
            KnownBundleId::Chrome,
            KnownBundleId::CleanShotX,
            KnownBundleId::Codex,
            KnownBundleId::Emacs,
            KnownBundleId::Finder,
            KnownBundleId::Ghostty,
            KnownBundleId::Gimp,
            KnownBundleId::IphoneSimulator,
            KnownBundleId::ITerm2,
            KnownBundleId::Kitty,
            KnownBundleId::Outlook,
            KnownBundleId::PhotoBooth,
            KnownBundleId::Qutebrowser,
            KnownBundleId::Rex,
            KnownBundleId::ScreenStudio,
            KnownBundleId::Slack,
            KnownBundleId::Steam,
            KnownBundleId::WezTerm,
            KnownBundleId::WisprFlow,
            KnownBundleId::Xcode,
            KnownBundleId::ZenBrowser,
            KnownBundleId::Zoom,
            KnownBundleId::MozillaFirefox,
            KnownBundleId::MozillaFirefoxDeveloperEdition,
            KnownBundleId::MozillaFirefoxNightly,
            KnownBundleId::VsCode,
            KnownBundleId::VsCodium,
        ];
        for id in all {
            assert_eq!(KnownBundleId::from_bundle_id(id.as_str()), Some(id));
        }
        assert!(KnownBundleId::Zoom.is_zoom());
        assert!(KnownBundleId::ZenBrowser.is_firefox());
        assert!(KnownBundleId::VsCodium.is_vscode());
        assert_eq!(KnownBundleId::from_bundle_id("com.unknown.app"), None);
    }
}
