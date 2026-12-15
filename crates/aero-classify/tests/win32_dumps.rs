#![forbid(unsafe_code)]

use aero_classify::WindowDecision::{Float, Fullscreen, Ignore, Tile};
use aero_classify::win32::{
    App, Desktop, Frame, Win32WindowSnapshot, classify_win32_window as classify,
    classify_win32_window_full as full,
};

fn gedit() -> Win32WindowSnapshot {
    serde_json::from_str(include_str!(
        "../../../fixtures/win32-dumps/gedit-wslg.json"
    ))
    .unwrap_or_else(|e| panic!("invalid WSLg fixture: {e}"))
}

fn resizable() -> Win32WindowSnapshot {
    Win32WindowSnapshot {
        style: 0x00cf_0000,
        ex_style: 0x0020_0000, // WinUI 3: WS_EX_NOREDIRECTIONBITMAP
        class: "WinUIDesktopWin32WindowClass".into(),
        ..gedit()
    }
}

#[test]
fn layered_wslg_is_not_a_click_through_overlay() {
    let mut s = gedit();
    assert_eq!(classify(&s), Float);
    s.ex_style |= 0x20;
    assert_eq!(classify(&s), Ignore);
}

#[test]
fn modal_owner_suspends_and_resumes_and_caption_requires_both_bits() {
    let mut s = resizable();
    assert_eq!(classify(&s), Tile);
    s.style |= 0x0800_0000;
    assert_eq!(classify(&s), Ignore);
    s.style &= !0x0800_0000;
    assert_eq!(classify(&s), Tile);
    s.owner_visible = Some(true);
    assert_eq!(classify(&s), Float);
    s.owner_visible = Some(false);
    assert_eq!(classify(&s), Tile);
    for bit in [0x0040_0000, 0x0080_0000] {
        let mut partial = s.clone();
        partial.style &= !bit;
        assert_eq!(classify(&partial), Ignore);
    }
}

#[test]
fn self_evidence_does_not_override_foreign_cloaks_or_desktops() {
    let mut s = resizable();
    s.visible = false;
    s.cloak_bits = 1;
    s.self_cloaked = true;
    assert_eq!(classify(&s), Ignore);
    s.self_hidden = true;
    assert_eq!(classify(&s), Tile);
    s.self_cloaked = false;
    assert_eq!(classify(&s), Ignore);
    s.self_cloaked = true;
    for bits in [2, 3, 4, 5, u32::MAX] {
        s.cloak_bits = bits;
        assert_eq!(classify(&s), Ignore);
    }
    s.cloak_bits = 1;
    s.desktop = Desktop::Other;
    assert_eq!(classify(&s), Ignore);
    s.desktop = Desktop::Unknown;
    assert_eq!(classify(&s), Tile);
    assert!(!full(&s).desktop_confirmed);
    s.desktop = Desktop::Current;
    assert!(full(&s).desktop_confirmed);
}

#[test]
fn invalid_and_iconic_windows_override_floating_hints() {
    let mut s = resizable();
    s.splash = true;
    assert_eq!(classify(&s), Float);
    s.valid = false;
    assert_eq!(classify(&s), Ignore);
    s.valid = true;
    s.splash = false;
    s.ex_style |= 1;
    assert_eq!(classify(&s), Float);
    s.iconic = true;
    assert_eq!(classify(&s), Ignore);
}

#[test]
fn hosted_child_is_metadata_only() {
    let mut s = resizable();
    s.hosted_child = Some(App {
        pid: 42,
        executable: "CalculatorApp.exe".into(),
    });
    assert_eq!(full(&s).app.pid, 10);
    s.host.executable = r"C:\Windows\System32\APPLICATIONFRAMEHOST.EXE".into();
    assert_eq!(full(&s).app.pid, 42);
    assert_eq!(s.host.pid, 10);
    s.class = "Windows.UI.Core.CoreWindow".into();
    assert_eq!(classify(&s), Ignore);
    assert_eq!(full(&s).app.pid, 10);
    s.class = "ApplicationFrameWindow".into();
    for (pid, executable) in [(0, "Invalid.exe"), (10, "Host.exe"), (42, "")] {
        s.hosted_child = Some(App {
            pid,
            executable: executable.into(),
        });
        assert_eq!(full(&s).app.pid, 10);
        assert_eq!(full(&s).app.executable, s.host.executable);
    }
    s.hosted_child = None;
    assert_eq!(full(&s).app.pid, 10);
}

#[test]
fn style_and_class_exclusions_precede_fullscreen() {
    let mut s = resizable();
    s.monitor = Some(s.frame);
    for class in [
        "workerw",
        "Shell_SecondaryTrayWnd",
        "#32768",
        "IME",
        "SnapAssistFlyout",
        "IHWindowClass",
        "Chrome_RenderWidgetHostHWND",
    ] {
        s.class = class.into();
        assert_eq!(classify(&s), Ignore, "{class}");
    }
    s.class = "WorkerWindow".into();
    for ex in [0x80, 0x0800_0000, 0x0008_0020] {
        s.ex_style = ex;
        assert_eq!(classify(&s), Ignore);
    }
    s.ex_style = 0x0004_0080;
    assert_eq!(classify(&s), Fullscreen);
    s.style |= 0x4000_0000;
    assert_eq!(classify(&s), Ignore);
}

#[test]
fn fullscreen_preserves_float_and_requires_unambiguous_physical_coverage() {
    let mut s = gedit();
    let monitor = Frame {
        left: i32::MIN,
        top: -1080,
        right: -1,
        bottom: 0,
    };
    s.monitor = Some(monitor);
    s.frame = monitor;
    s.frame.left += 1;
    assert_eq!(full(&s).base_decision, Float);
    assert_eq!(classify(&s), Fullscreen);
    s.frame.left += 1;
    assert_eq!(classify(&s), Float);
    s.zoomed = true;
    s.frame = monitor;
    assert_eq!(classify(&s), Float);
    s.d3d_fullscreen = true;
    s.foreground = false;
    assert_eq!(classify(&s), Float);
    s.foreground = true;
    assert_eq!(classify(&s), Fullscreen);
    s.frame.left += 1;
    assert_eq!(classify(&s), Float);
    s.frame = monitor;
    s.spans_monitors = true;
    assert_eq!(classify(&s), Float);
    s.spans_monitors = false;
    s.monitor = None;
    assert_eq!(classify(&s), Float);
    s.frame.right = i32::MIN + 1;
    assert_eq!(classify(&s), Ignore);
}
