//! Win32 admission and presentation policy (TDD §9.2). Native queries, lifetime
//! validation and title hydration belong to the backend and Brain.

use crate::WindowDecision;
use serde::{Deserialize, Serialize};

const WS_CHILD: u32 = 0x4000_0000;
const WS_DISABLED: u32 = 0x0800_0000;
const WS_CAPTION: u32 = 0x00c0_0000;
const WS_THICKFRAME: u32 = 0x0004_0000;
const EX_DIALOG: u32 = 1;
const EX_TRANSPARENT: u32 = 0x20;
const EX_TOOL: u32 = 0x80;
const EX_APP: u32 = 0x0004_0000;
const EX_LAYERED: u32 = 0x0008_0000;
const EX_NOACTIVATE: u32 = 0x0800_0000;
const CLOAKED_APP: u32 = 1;

const NOISE: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "Xaml_WindowedPopupClass",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "SnapAssistFlyout",
    "SnapAssistWindow",
    "IME",
    "MSCTFIME UI",
    "tooltips_class32",
    "#32768",
    "Chrome_RenderWidgetHostHWND",
    "OPContainerClass",
    "IHWindowClass",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Desktop {
    Current,
    Other,
    Unknown,
}

/// Physical, half-open RECT edges, including negative monitor origins.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Frame {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Frame {
    fn usable(self) -> bool {
        self.right.saturating_sub(self.left) > 1 && self.bottom.saturating_sub(self.top) > 1
    }

    fn covers(self, monitor: Self, tolerance: i64) -> bool {
        monitor.usable()
            && i64::from(self.left) <= i64::from(monitor.left) + tolerance
            && i64::from(self.top) <= i64::from(monitor.top) + tolerance
            && i64::from(self.right) + tolerance >= i64::from(monitor.right)
            && i64::from(self.bottom) + tolerance >= i64::from(monitor.bottom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct App {
    pub pid: u32,
    pub executable: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct Win32WindowSnapshot {
    pub valid: bool,
    pub visible: bool,
    pub iconic: bool,
    pub zoomed: bool,
    pub cloak_bits: u32,
    /// Evidence for this exact lifetime and operation, never an HWND-only lookup.
    pub self_hidden: bool,
    pub self_cloaked: bool,
    pub desktop: Desktop,
    pub style: u32,
    pub ex_style: u32,
    /// `None` for no owner; `Some(false)` for a hidden owner.
    pub owner_visible: Option<bool>,
    pub class: String,
    pub host: App,
    /// Identity-checked hosted child, for app matching only.
    pub hosted_child: Option<App>,
    pub splash: bool,
    pub frame: Frame,
    pub monitor: Option<Frame>,
    pub spans_monitors: bool,
    pub foreground: bool,
    pub d3d_fullscreen: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Win32Classification<'a> {
    pub base_decision: WindowDecision,
    pub is_fullscreen: bool,
    /// For app rules only. The backend always operates on the original host.
    pub app: &'a App,
    /// Necessary, not sufficient: revalidate identity and desktop before applying.
    pub desktop_confirmed: bool,
}

impl Win32Classification<'_> {
    pub const fn effective_decision(self) -> WindowDecision {
        if self.is_fullscreen {
            WindowDecision::Fullscreen
        } else {
            self.base_decision
        }
    }
}

impl Win32WindowSnapshot {
    fn excluded(&self) -> bool {
        let ex = self.ex_style;
        !self.valid
            || self.iconic
            || (!self.visible && !self.self_hidden)
            || (self.cloak_bits != 0 && !(self.cloak_bits == CLOAKED_APP && self.self_cloaked))
            || self.desktop == Desktop::Other
            || self.style & (WS_CHILD | WS_DISABLED) != 0
            || ex & EX_NOACTIVATE != 0
            || ex & (EX_TOOL | EX_APP) == EX_TOOL
            || ex & (EX_LAYERED | EX_TRANSPARENT) == (EX_LAYERED | EX_TRANSPARENT)
            || (self.owner_visible.is_some() && self.style & WS_CAPTION != WS_CAPTION)
            || !self.frame.usable()
            || NOISE
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&self.class))
    }

    fn app(&self) -> &App {
        let name = self
            .host
            .executable
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("");
        if name.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            self.hosted_child
                .as_ref()
                .filter(|child| {
                    child.pid != 0 && child.pid != self.host.pid && !child.executable.is_empty()
                })
                .unwrap_or(&self.host)
        } else {
            &self.host
        }
    }
}

/// `Ignore` suspends an existing binding; it is never proof of destruction.
pub fn classify_win32_window_full(s: &Win32WindowSnapshot) -> Win32Classification<'_> {
    let base_decision = if s.excluded() {
        WindowDecision::Ignore
    } else if s.owner_visible == Some(true)
        || s.ex_style & EX_DIALOG != 0
        || s.style & WS_THICKFRAME == 0
        || s.splash
    {
        WindowDecision::Float
    } else {
        WindowDecision::Tile
    };
    let managed = base_decision.is_managed();
    let is_fullscreen = managed
        && !s.spans_monitors
        && s.monitor.is_some_and(|monitor| {
            (!s.zoomed && s.frame.covers(monitor, 1))
                || (s.foreground && s.d3d_fullscreen && s.frame.covers(monitor, 0))
        });
    Win32Classification {
        base_decision,
        is_fullscreen,
        app: if managed { s.app() } else { &s.host },
        desktop_confirmed: s.desktop == Desktop::Current,
    }
}

pub fn classify_win32_window(s: &Win32WindowSnapshot) -> WindowDecision {
    classify_win32_window_full(s).effective_decision()
}
