//! Native Windows taskbar notification-area (system tray) icon and popup menu (`TDD.md §9`).
//!
//! Pure tray tooltip formatting, 32×32 BGRA32 workspace badge rendering, and popup menu model
//! construction compile and run unit tests on every OS with zero `unsafe`.
//! Win32 `Shell_NotifyIconW` / `CreateIconIndirect` / `TrackPopupMenuEx` integration is gated
//! behind `#[cfg(windows)]` and owned exclusively by Thread 2 (the Win32 message-pump thread).

use std::fmt::Write as _;

use aero_platform::backend::TrayApp;
use aero_platform::{TrayAction, TrayMenuState};

/// Width and height (in pixels) of the rendered BGRA32 workspace tray icon badge.
pub const TRAY_ICON_SIZE: usize = 32;

/// Escapes `&` as `&&` and strips NUL characters so Win32 menu mnemonic parsing never mangles
/// workspace names, app names, or warning strings.
#[must_use]
pub fn escape_win32_menu_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for ch in label.chars() {
        match ch {
            '\0' => {}
            '&' => out.push_str("&&"),
            _ => out.push(ch),
        }
    }
    out
}

/// Formats the taskbar tray icon hover tooltip matching macOS and KDE Plasma.
#[must_use]
pub fn format_tray_tooltip(state: &TrayMenuState) -> String {
    if !state.enabled {
        return "AeroGrid (Disabled)".to_owned();
    }
    let ws = state.workspace_label(active_workspace_label(state));
    match state.active_mode.as_deref() {
        Some(mode) if !mode.is_empty() && mode != "main" => {
            format!("AeroGrid \u{2014} Workspace {ws} [{mode}]")
        }
        _ => format!("AeroGrid \u{2014} Workspace {ws}"),
    }
}

fn active_workspace_label(state: &TrayMenuState) -> &str {
    let trimmed = state.active_workspace.trim();
    if trimmed.is_empty() { "1" } else { trimmed }
}

/// Returns a 5×7 monochrome glyph bitmap (7 rows of 5-bit masks, MSB = leftmost pixel).
#[allow(clippy::too_many_lines)]
const fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        _ => [
            0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
    }
}

/// Renders a 32×32 top-down BGRA32 rounded-square workspace badge (4096 bytes) for the Windows
/// notification area.
///
/// Colors (harmonized with the Rust Ember `AeroGrid` logo):
/// - Enabled normal (`main` mode): warm carbon badge with Rust Ember border
/// - Enabled non-`main` mode (`mode_active == true`): Rust Ember orange badge
/// - Disabled (`enabled == false`): muted warm gray badge
#[must_use]
pub fn render_workspace_badge_bgra32(workspace: &str, mode_active: bool, enabled: bool) -> Vec<u8> {
    const W: usize = TRAY_ICON_SIZE;
    const H: usize = TRAY_ICON_SIZE;
    let mut buf = vec![0u8; W * H * 4];

    // BGRA32 pixel format: [B, G, R, A].
    let (bg, border, fg): ([u8; 4], [u8; 4], [u8; 4]) = if !enabled {
        (
            [0x3C, 0x40, 0x44, 0xFF], // muted warm gray fill (#44403C)
            [0x4E, 0x53, 0x57, 0xFF], // muted warm gray border (#57534E)
            [0xD1, 0xD5, 0xDB, 0xFF], // soft stone text (#DBD5D1)
        )
    } else if mode_active {
        (
            [0x0C, 0x58, 0xEA, 0xFF], // Rust Ember fill (#EA580C)
            [0x74, 0xBA, 0xFD, 0xFF], // light ember border (#FDBA74)
            [0xFF, 0xFF, 0xFF, 0xFF], // crisp white text (#FFFFFF)
        )
    } else {
        (
            [0x18, 0x1B, 0x1F, 0xFF], // warm carbon fill (#1F1B18)
            [0x3C, 0x92, 0xFB, 0xFF], // Rust Ember accent border (#FB923C)
            [0xFC, 0xFA, 0xF8, 0xFF], // crisp off-white text (#F8FAFC)
        )
    };

    // Draw rounded 30×30 badge centered in 32×32 (coordinates 1..=30).
    for y in 1..31 {
        for x in 1..31 {
            let dx = x.min(31 - x);
            let dy = y.min(31 - y);
            // Clip 3 pixels at each corner for a smooth rounded square.
            if dx + dy < 4 {
                continue;
            }
            let is_border = x == 1 || x == 30 || y == 1 || y == 30 || dx + dy == 4;
            let px = if is_border { border } else { bg };
            let idx = (y * W + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&px);
        }
    }

    let trimmed = workspace.trim();
    let chars: Vec<char> = if trimmed.is_empty() {
        vec!['1']
    } else {
        trimmed
            .chars()
            .take(2)
            .map(|c| c.to_ascii_uppercase())
            .collect()
    };

    let scale = if chars.len() == 1 { 3 } else { 2 };
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = if chars.len() > 1 { 2 } else { 0 };
    let total_w = chars.len() * glyph_w + chars.len().saturating_sub(1) * gap;
    let start_x = (W.saturating_sub(total_w)) / 2;
    let start_y = (H.saturating_sub(glyph_h)) / 2;

    for (ci, ch) in chars.iter().enumerate() {
        let rows = glyph_5x7(*ch);
        let ox = start_x + ci * (glyph_w + gap);
        for (ry, &mask) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (mask & (1 << (4 - rx))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = ox + rx * scale + sx;
                            let py = start_y + ry * scale + sy;
                            if px < W && py < H {
                                let idx = (py * W + px) * 4;
                                buf[idx..idx + 4].copy_from_slice(&fg);
                            }
                        }
                    }
                }
            }
        }
    }

    buf
}

/// Pure, OS-independent representation of the Windows tray popup menu.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayMenuModel {
    pub items: Vec<TrayMenuItem>,
}

/// Single entry inside a [`TrayMenuModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuItem {
    /// Clickable or disabled informational item.
    Item {
        label: String,
        enabled: bool,
        checked: bool,
        action: Option<TrayAction>,
    },
    /// Nested popup submenu.
    Submenu {
        label: String,
        enabled: bool,
        items: Vec<TrayMenuItem>,
    },
    /// Horizontal menu divider.
    Separator,
}

fn clean_app_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_exe =
        if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe") {
            &trimmed[..trimmed.len() - 4]
        } else {
            trimmed
        };
    let truncated: String = without_exe.chars().take(32).collect();
    // Capitalize simple all-lowercase executable names (e.g. `brave` -> `Brave`),
    // while preserving mixed-case names like `Antigravity` or `StreamDeck`.
    if !truncated.is_empty() && truncated.chars().all(|c| !c.is_ascii_uppercase()) {
        let mut chars = truncated.chars();
        if let Some(first) = chars.next() {
            let mut capitalized = String::with_capacity(truncated.len());
            for up in first.to_uppercase() {
                capitalized.push(up);
            }
            capitalized.push_str(chars.as_str());
            return capitalized;
        }
    }
    truncated
}

fn format_raw_app_label(app: &TrayApp) -> String {
    let name = [app.name.as_str(), app.id.as_str()]
        .into_iter()
        .find(|s| !s.trim().is_empty() && !s.contains(['/', '\\']) && !s.contains(char::is_control))
        .unwrap_or("Application");
    let display = clean_app_display_name(name);
    if app.count > 1 {
        format!("{display} \u{00D7}{}", app.count)
    } else {
        display
    }
}

fn app_preferences(state: &TrayMenuState, app: &TrayApp) -> TrayMenuItem {
    let label = escape_win32_menu_label(&format_raw_app_label(app));
    if state.read_only || app.token == 0 || app.id.is_empty() {
        return TrayMenuItem::Item {
            label,
            enabled: false,
            checked: false,
            action: None,
        };
    }
    let destination = app.workspace.as_deref().map_or_else(
        || "Current workspace".to_owned(),
        |ws| state.workspace_label(ws),
    );
    let preference = |title: &str, checked| TrayMenuItem::Item {
        label: escape_win32_menu_label(title),
        enabled: true,
        checked,
        action: Some(TrayAction::AppSettings(app.token)),
    };
    TrayMenuItem::Submenu {
        label,
        enabled: true,
        items: vec![
            preference("Always float…", app.floating),
            preference(&format!("Open on {destination}…"), app.workspace.is_some()),
        ],
    }
}

fn push_workspace_items(items: &mut Vec<TrayMenuItem>, state: &TrayMenuState, interactive: bool) {
    let active_ws = active_workspace_label(state);
    let mut empty_workspaces = Vec::new();

    for ws in &state.workspaces {
        let label = state.workspace_label(ws);
        let apps = state
            .mac
            .by_workspace
            .get(ws)
            .map_or(&[][..], Vec::as_slice);
        if apps.is_empty() {
            empty_workspaces.push(TrayMenuItem::Item {
                label: escape_win32_menu_label(&label),
                enabled: interactive,
                checked: ws == active_ws,
                action: Some(TrayAction::SwitchWorkspace(ws.clone())),
            });
            continue;
        }

        let mut summary = apps
            .iter()
            .take(2)
            .map(format_raw_app_label)
            .collect::<Vec<_>>()
            .join(", ");
        if apps.len() > 2 {
            let _ = write!(summary, " +{}", apps.len() - 2);
        }

        items.push(TrayMenuItem::Item {
            label: escape_win32_menu_label(&format!("{label}    {summary}")),
            enabled: interactive,
            checked: ws == active_ws,
            action: Some(TrayAction::SwitchWorkspace(ws.clone())),
        });

        // Let the native popup scroll rather than hiding targets after the first 16.
        items.push(TrayMenuItem::Submenu {
            label: escape_win32_menu_label(&format!("Applications on {label}")),
            enabled: true,
            items: apps.iter().map(|app| app_preferences(state, app)).collect(),
        });
    }

    if !empty_workspaces.is_empty() {
        items.push(TrayMenuItem::Submenu {
            label: "Empty Workspaces".to_owned(),
            enabled: interactive,
            items: empty_workspaces,
        });
    }
}

/// Builds the platform-neutral tray popup menu model mirroring macOS and KDE Plasma (`sni_tray.rs`).
#[must_use]
pub fn build_tray_menu_model(state: &TrayMenuState) -> TrayMenuModel {
    let mut items = Vec::new();
    let interactive = state.enabled && !state.read_only;

    // 1. Prominent top escape hatch when in a non-main binding mode.
    if state.enabled
        && let Some(mode) = state.active_mode.as_deref()
        && !mode.is_empty()
        && mode != "main"
    {
        items.push(TrayMenuItem::Item {
            label: escape_win32_menu_label(&format!("Exit '{mode}' mode -> main")),
            enabled: !state.read_only,
            checked: false,
            action: Some(TrayAction::ExitModeToMain),
        });
        items.push(TrayMenuItem::Separator);
    }

    // 2. Active health warnings (disabled informational rows).
    let mut any_warning = false;
    if let Some(warn) = state.wal_warning.as_deref() {
        items.push(TrayMenuItem::Item {
            label: escape_win32_menu_label(&format!("WAL warning: {warn}")),
            enabled: false,
            checked: false,
            action: None,
        });
        any_warning = true;
    }
    if let Some(warn) = state.login_item_warning.as_deref() {
        items.push(TrayMenuItem::Item {
            label: escape_win32_menu_label(warn),
            enabled: false,
            checked: false,
            action: None,
        });
        any_warning = true;
    }
    if any_warning {
        items.push(TrayMenuItem::Separator);
    }

    // 3-4. Occupied workspaces (+ per-workspace app submenu) and Empty Workspaces submenu.
    push_workspace_items(&mut items, state, interactive);

    // 5. Separator before operational controls.
    if !items.is_empty() && !matches!(items.last(), Some(TrayMenuItem::Separator)) {
        items.push(TrayMenuItem::Separator);
    }

    // 6-8. Operational controls.
    let toggle_label = if state.enabled {
        "Disable AeroGrid"
    } else {
        "Enable AeroGrid"
    };
    items.push(TrayMenuItem::Item {
        label: toggle_label.to_owned(),
        enabled: !state.read_only,
        checked: false,
        action: Some(TrayAction::ToggleEnable),
    });
    items.push(TrayMenuItem::Item {
        label: "Settings…".to_owned(),
        enabled: !state.read_only,
        checked: false,
        action: Some(TrayAction::EditConfig),
    });
    items.push(TrayMenuItem::Item {
        label: "Reload Config".to_owned(),
        enabled: interactive,
        checked: false,
        action: Some(TrayAction::ReloadConfig),
    });
    items.push(TrayMenuItem::Item {
        label: "Open Config".to_owned(),
        enabled: !state.read_only,
        checked: false,
        action: Some(TrayAction::OpenInEditor),
    });
    items.push(TrayMenuItem::Item {
        label: "Recover Windows".to_owned(),
        enabled: !state.read_only,
        checked: false,
        action: Some(TrayAction::RecoverWindows),
    });

    // 9-10. Separator + Quit (always enabled, even in read-only mode).
    items.push(TrayMenuItem::Separator);
    items.push(TrayMenuItem::Item {
        label: "Quit AeroGrid".to_owned(),
        enabled: true,
        checked: false,
        action: Some(TrayAction::Quit),
    });

    TrayMenuModel { items }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::ptr;

    use aero_platform::{TrayAction, TrayMenuState};
    use windows_sys::Win32::Foundation::{HWND, POINT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, RGBQUAD,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
        HICON, HMENU, ICONINFO, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
        PostMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenuEx, WM_NULL,
    };

    use super::{
        TRAY_ICON_SIZE, TrayMenuItem, active_workspace_label, build_tray_menu_model,
        format_tray_tooltip, render_workspace_badge_bgra32,
    };
    use crate::win32_util::to_wide_null;

    /// Stable notification icon identifier scoped to our hidden message window `HWND`.
    const TRAY_ICON_UID: u32 = 1;

    /// Creates a Win32 `HICON` from a 32×32 top-down BGRA32 pixel buffer.
    ///
    /// Caller owns the returned `HICON` and must destroy it via `DestroyIcon` when non-null.
    /// Temporary color and mask bitmaps are always destroyed before returning.
    pub(crate) fn create_hicon_from_bgra32(bgra32: &[u8]) -> HICON {
        let expected_len = TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4;
        if bgra32.len() != expected_len {
            return ptr::null_mut();
        }

        let Ok(width) = i32::try_from(TRAY_ICON_SIZE) else {
            return ptr::null_mut();
        };
        let Ok(header_size) = u32::try_from(size_of::<BITMAPINFOHEADER>()) else {
            return ptr::null_mut();
        };

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: header_size,
                biWidth: width,
                biHeight: -width, // negative height = top-down DIB matching `bgra32` row order
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }],
        };

        let mut bits: *mut c_void = ptr::null_mut();
        // SAFETY: `bmi` is a valid top-down 32bpp `BITMAPINFO`; `bits` receives the DIB pixel pointer; `color_bmp` is freed via `DeleteObject` on every exit path.
        let color_bmp = unsafe {
            CreateDIBSection(
                ptr::null_mut(),
                &raw const bmi,
                DIB_RGB_COLORS,
                &raw mut bits,
                ptr::null_mut(),
                0,
            )
        };
        if color_bmp.is_null() || bits.is_null() {
            if !color_bmp.is_null() {
                // SAFETY: `color_bmp` is a valid GDI bitmap handle created above.
                unsafe {
                    let _ = DeleteObject(color_bmp);
                }
            }
            return ptr::null_mut();
        }

        // SAFETY: `bits` points to `TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4` writable bytes allocated by `CreateDIBSection`, non-overlapping with `bgra32`.
        unsafe {
            ptr::copy_nonoverlapping(bgra32.as_ptr(), bits.cast::<u8>(), expected_len);
        }

        // All-zero monochrome mask: per-pixel alpha in the 32bpp color DIB controls transparency.
        let mask_bytes = [0u8; TRAY_ICON_SIZE * (TRAY_ICON_SIZE / 8)];
        // SAFETY: `mask_bytes` holds `32 * 4 = 128` bytes matching a 32×32 1bpp monochrome bitmap; `mask_bmp` is freed via `DeleteObject` below.
        let mask_bmp = unsafe { CreateBitmap(width, width, 1, 1, mask_bytes.as_ptr().cast()) };
        if mask_bmp.is_null() {
            // SAFETY: `color_bmp` is a valid GDI bitmap handle created above.
            unsafe {
                let _ = DeleteObject(color_bmp);
            }
            return ptr::null_mut();
        }

        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        // SAFETY: `icon_info` references two live GDI bitmaps; `CreateIconIndirect` copies their data into the returned `HICON`.
        let hicon = unsafe { CreateIconIndirect(&raw const icon_info) };

        // SAFETY: Both temporary GDI bitmaps are owned locally and no longer needed after `CreateIconIndirect`.
        unsafe {
            let _ = DeleteObject(color_bmp);
            let _ = DeleteObject(mask_bmp);
        }

        hicon
    }

    fn write_tooltip_utf16(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (slot, unit) in dst.iter_mut().take(127).zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    fn make_notify_icon_data(
        hwnd: HWND,
        callback_msg: u32,
        icon: HICON,
        tooltip: Option<&str>,
    ) -> NOTIFYICONDATAW {
        // SAFETY: `NOTIFYICONDATAW` is a plain Win32 C struct where all-zero is a valid baseline representation.
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0);
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_UID;
        nid.uCallbackMessage = callback_msg;
        nid.uFlags = NIF_MESSAGE;
        if !icon.is_null() {
            nid.hIcon = icon;
            nid.uFlags |= NIF_ICON;
        }
        if let Some(tip) = tooltip {
            write_tooltip_utf16(&mut nid.szTip, tip);
            nid.uFlags |= NIF_TIP;
        }
        nid
    }

    fn populate_hmenu(hmenu: HMENU, items: &[TrayMenuItem], actions: &mut Vec<TrayAction>) {
        for item in items {
            match item {
                TrayMenuItem::Separator => {
                    // SAFETY: `hmenu` is a live Win32 menu handle owned by the caller.
                    unsafe {
                        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
                    }
                }
                TrayMenuItem::Item {
                    label,
                    enabled,
                    checked,
                    action,
                } => {
                    let mut flags = MF_STRING;
                    if !enabled {
                        flags |= MF_GRAYED;
                    }
                    if *checked {
                        flags |= MF_CHECKED;
                    }
                    let cmd_id = if let Some(act) = action {
                        actions.push(act.clone());
                        actions.len()
                    } else {
                        0
                    };
                    let wide = to_wide_null(label);
                    // SAFETY: `hmenu` is a live Win32 menu handle and `wide` is null-terminated UTF-16.
                    unsafe {
                        let _ = AppendMenuW(hmenu, flags, cmd_id, wide.as_ptr());
                    }
                }
                TrayMenuItem::Submenu {
                    label,
                    enabled,
                    items: children,
                } => {
                    // SAFETY: Creates a child popup menu attached to `hmenu` (or destroyed immediately on `AppendMenuW` failure).
                    let sub = unsafe { CreatePopupMenu() };
                    if sub.is_null() {
                        continue;
                    }
                    populate_hmenu(sub, children, actions);
                    let mut flags = MF_POPUP;
                    if !enabled {
                        flags |= MF_GRAYED;
                    }
                    let wide = to_wide_null(label);
                    let sub_id = sub as usize;
                    // SAFETY: `hmenu` and `sub` are live Win32 menu handles; on success `hmenu` assumes ownership of `sub`.
                    let appended = unsafe { AppendMenuW(hmenu, flags, sub_id, wide.as_ptr()) };
                    if appended == 0 {
                        // SAFETY: `AppendMenuW` failed so `sub` was not attached and must be destroyed locally.
                        unsafe {
                            let _ = DestroyMenu(sub);
                        }
                    }
                }
            }
        }
    }

    /// Win32 taskbar system tray icon controller owned exclusively by Thread 2.
    pub struct WindowsTray {
        callback_msg: u32,
        icon: HICON,
        installed: bool,
    }

    impl std::fmt::Debug for WindowsTray {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("WindowsTray")
                .field("callback_msg", &self.callback_msg)
                .field("has_icon", &(!self.icon.is_null()))
                .field("installed", &self.installed)
                .finish()
        }
    }

    impl WindowsTray {
        /// Creates an uninstalled [`WindowsTray`] configured to deliver tray mouse callbacks via
        /// `callback_msg`.
        #[must_use]
        pub const fn new(callback_msg: u32) -> Self {
            Self {
                callback_msg,
                icon: ptr::null_mut(),
                installed: false,
            }
        }

        fn build_icon_for_state(state: &TrayMenuState) -> HICON {
            let ws = active_workspace_label(state);
            let mode_active = state.enabled
                && state
                    .active_mode
                    .as_deref()
                    .is_some_and(|m| !m.is_empty() && m != "main");
            let pixels = render_workspace_badge_bgra32(ws, mode_active, state.enabled);
            create_hicon_from_bgra32(&pixels)
        }

        fn replace_icon(&mut self, new_icon: HICON) {
            if !new_icon.is_null() {
                if !self.icon.is_null() {
                    // SAFETY: `self.icon` is a previously created `HICON` owned exclusively by `self`.
                    unsafe {
                        let _ = DestroyIcon(self.icon);
                    }
                }
                self.icon = new_icon;
            }
        }

        /// Adds the notification icon to the Windows taskbar (`NIM_ADD`).
        pub fn install(&mut self, hwnd: HWND, state: &TrayMenuState) {
            if hwnd.is_null() {
                return;
            }
            let new_icon = Self::build_icon_for_state(state);
            let icon_for_nid = if new_icon.is_null() {
                self.icon
            } else {
                new_icon
            };
            let tooltip = format_tray_tooltip(state);
            let nid = make_notify_icon_data(hwnd, self.callback_msg, icon_for_nid, Some(&tooltip));
            // SAFETY: `hwnd` is Thread 2's live hidden window and `nid` is a fully initialized `NOTIFYICONDATAW`.
            let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const nid) != 0 };
            self.replace_icon(new_icon);
            if ok {
                self.installed = true;
            }
        }

        /// Updates the tray icon and tooltip (`NIM_MODIFY`), falling back to `NIM_ADD` if not yet
        /// installed.
        pub fn update(&mut self, hwnd: HWND, state: &TrayMenuState) {
            if hwnd.is_null() {
                return;
            }
            if !self.installed {
                self.install(hwnd, state);
                return;
            }
            let new_icon = Self::build_icon_for_state(state);
            let icon_for_nid = if new_icon.is_null() {
                self.icon
            } else {
                new_icon
            };
            let tooltip = format_tray_tooltip(state);
            let nid = make_notify_icon_data(hwnd, self.callback_msg, icon_for_nid, Some(&tooltip));
            // SAFETY: `hwnd` is Thread 2's live hidden window and `nid` is a fully initialized `NOTIFYICONDATAW`.
            let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const nid) != 0 };
            self.replace_icon(new_icon);
            if !ok {
                // Explorer may have restarted between messages; attempt `NIM_ADD`.
                let retry_nid =
                    make_notify_icon_data(hwnd, self.callback_msg, self.icon, Some(&tooltip));
                // SAFETY: `hwnd` is Thread 2's live hidden window and `retry_nid` is fully initialized.
                self.installed = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const retry_nid) != 0 };
            }
        }

        /// Re-registers the tray icon after Explorer restarts (`TaskbarCreated`).
        pub fn reinstall_after_explorer_restart(&mut self, hwnd: HWND, state: &TrayMenuState) {
            self.installed = false;
            self.install(hwnd, state);
        }

        /// Removes the tray icon from the taskbar (`NIM_DELETE`) and destroys the owned `HICON`.
        pub fn remove(&mut self, hwnd: HWND) {
            if self.installed && !hwnd.is_null() {
                let nid = make_notify_icon_data(hwnd, self.callback_msg, ptr::null_mut(), None);
                // SAFETY: `hwnd` is Thread 2's hidden window and `nid` identifies our installed icon.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &raw const nid);
                }
                self.installed = false;
            }
            if !self.icon.is_null() {
                // SAFETY: `self.icon` is an `HICON` owned exclusively by `self`.
                unsafe {
                    let _ = DestroyIcon(self.icon);
                }
                self.icon = ptr::null_mut();
            }
        }

        /// Displays the native Win32 popup context menu for `state` at the current cursor
        /// position without borrowing `&self` (safe to call after releasing `&mut MessagePumpState`
        /// before entering `TrackPopupMenuEx`'s nested modal loop).
        #[must_use]
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        pub fn show_context_menu_for_state(
            hwnd: HWND,
            state: &TrayMenuState,
        ) -> Option<TrayAction> {
            if hwnd.is_null() {
                return None;
            }
            let model = build_tray_menu_model(state);
            let mut actions = Vec::new();

            // SAFETY: Creates a root popup menu destroyed unconditionally before returning.
            let menu = unsafe { CreatePopupMenu() };
            if menu.is_null() {
                return None;
            }
            populate_hmenu(menu, &model.items, &mut actions);

            let mut pt = POINT { x: 0, y: 0 };
            // SAFETY: `pt` is a valid stack `POINT` out-parameter.
            let _ = unsafe { GetCursorPos(&raw mut pt) };

            // KB135788: `SetForegroundWindow` before `TrackPopupMenuEx` and `PostMessageW(WM_NULL)`
            // afterward so clicking outside dismisses the tray popup reliably.
            // SAFETY: `hwnd` is Thread 2's hidden window; `menu` is live and destroyed immediately after `TrackPopupMenuEx` returns.
            let cmd = unsafe {
                let _ = SetForegroundWindow(hwnd);
                let selected = TrackPopupMenuEx(
                    menu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                    pt.x,
                    pt.y,
                    hwnd,
                    ptr::null(),
                );
                let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
                let _ = DestroyMenu(menu);
                selected
            };

            let idx = usize::try_from(cmd).ok()?.checked_sub(1)?;
            actions.get(idx).cloned()
        }

        /// Displays the native Win32 popup context menu for `state` at the current cursor
        /// position and returns the chosen [`TrayAction`], if any.
        #[must_use]
        pub fn show_context_menu(&self, hwnd: HWND, state: &TrayMenuState) -> Option<TrayAction> {
            Self::show_context_menu_for_state(hwnd, state)
        }
    }

    impl Drop for WindowsTray {
        fn drop(&mut self) {
            if !self.icon.is_null() {
                // SAFETY: `self.icon` is an `HICON` owned exclusively by `self`.
                unsafe {
                    let _ = DestroyIcon(self.icon);
                }
                self.icon = ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
pub use win32::WindowsTray;

#[cfg(test)]
mod tests {
    use super::*;
    use aero_platform::backend::MacTrayDetails;

    fn sample_state() -> TrayMenuState {
        let mut by_workspace = std::collections::BTreeMap::new();
        by_workspace.insert(
            "1".to_owned(),
            vec![
                TrayApp {
                    id: "code.exe".to_owned(),
                    name: "VS Code".to_owned(),
                    pid: 100,
                    count: 2,
                    token: 111,
                    floating: false,
                    workspace: None,
                },
                TrayApp {
                    id: "firefox.exe".to_owned(),
                    name: "R&D Browser".to_owned(),
                    pid: 200,
                    count: 1,
                    token: 222,
                    floating: false,
                    workspace: None,
                },
                TrayApp {
                    id: "wt.exe".to_owned(),
                    name: "Terminal".to_owned(),
                    pid: 300,
                    count: 3,
                    token: 0,
                    floating: false,
                    workspace: None,
                },
            ],
        );
        by_workspace.insert(
            "2".to_owned(),
            vec![TrayApp {
                id: "slack.exe".to_owned(),
                name: "Slack".to_owned(),
                pid: 400,
                count: 1,
                token: u64::MAX,
                floating: true,
                workspace: Some("2".into()),
            }],
        );
        TrayMenuState {
            mac: MacTrayDetails {
                by_workspace,
                ..MacTrayDetails::default()
            },
            active_workspace: "1".to_owned(),
            active_mode: Some("main".to_owned()),
            enabled: true,
            read_only: false,
            workspaces: vec!["1".to_owned(), "2".to_owned(), "3".to_owned()],
            ..TrayMenuState::default()
        }
    }

    #[test]
    fn format_tray_tooltip_covers_normal_mode_and_disabled() {
        let mut state = sample_state();
        assert_eq!(format_tray_tooltip(&state), "AeroGrid \u{2014} Workspace 1");

        state.active_mode = Some("resize".to_owned());
        assert_eq!(
            format_tray_tooltip(&state),
            "AeroGrid \u{2014} Workspace 1 [resize]"
        );

        state.enabled = false;
        assert_eq!(format_tray_tooltip(&state), "AeroGrid (Disabled)");
    }

    #[test]
    fn render_workspace_badge_bgra32_size_alpha_and_distinct_palettes() {
        let normal = render_workspace_badge_bgra32("1", false, true);
        let mode_active = render_workspace_badge_bgra32("1", true, true);
        let disabled = render_workspace_badge_bgra32("1", false, false);
        let two_char = render_workspace_badge_bgra32("12", false, true);

        assert_eq!(normal.len(), 32 * 32 * 4);
        assert_eq!(mode_active.len(), 32 * 32 * 4);
        assert_eq!(disabled.len(), 32 * 32 * 4);
        assert_eq!(two_char.len(), 32 * 32 * 4);

        // Non-empty alpha pixels exist inside the badge.
        assert!(normal.as_chunks::<4>().0.iter().any(|px| px[3] > 0));
        // Transparent corners remain transparent.
        assert_eq!(normal[3], 0);
        // Palettes are distinct across normal, mode-active, and disabled.
        assert_ne!(normal, mode_active);
        assert_ne!(normal, disabled);
        assert_ne!(mode_active, disabled);

        // Verify exact BGRA32 Rust Ember interior & border colors (guards against R/B swaps).
        let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
            let i = (y * TRAY_ICON_SIZE + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        assert_eq!(px(&normal, 4, 4), [0x18, 0x1B, 0x1F, 0xFF]);
        assert_eq!(px(&normal, 16, 1), [0x3C, 0x92, 0xFB, 0xFF]);
        assert_eq!(px(&mode_active, 4, 4), [0x0C, 0x58, 0xEA, 0xFF]);
        assert_eq!(px(&mode_active, 16, 1), [0x74, 0xBA, 0xFD, 0xFF]);
        assert_eq!(px(&disabled, 4, 4), [0x3C, 0x40, 0x44, 0xFF]);
        assert_eq!(px(&disabled, 16, 1), [0x4E, 0x53, 0x57, 0xFF]);
    }

    #[test]
    fn build_tray_menu_model_workspaces_submenus_and_escaping() {
        let mut state = sample_state();
        state.active_mode = Some("resize".to_owned());
        state.wal_warning = Some("disk & IO slow".to_owned());
        state.login_item_warning = Some("Login item disabled".to_owned());

        let model = build_tray_menu_model(&state);

        // First item is non-main mode escape hatch.
        assert_eq!(
            model.items.first(),
            Some(&TrayMenuItem::Item {
                label: "Exit 'resize' mode -> main".to_owned(),
                enabled: true,
                checked: false,
                action: Some(TrayAction::ExitModeToMain),
            })
        );

        // WAL warning escapes `&` -> `&&`.
        assert!(model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Item { label, enabled: false, action: None, .. }
                if label == "WAL warning: disk && IO slow"
        )));

        // Workspace 1 is occupied, checked, shows first 2 apps + "+1", omits `×1`, and escapes `&`.
        assert!(model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Item {
                label,
                enabled: true,
                checked: true,
                action: Some(TrayAction::SwitchWorkspace(ws)),
            } if ws == "1" && label == "1    VS Code \u{00D7}2, R&&D Browser +1"
        )));

        // Stripping `.exe`, capitalizing lowercase names, and omitting `×1`.
        assert_eq!(
            format_raw_app_label(&TrayApp {
                id: "brave.exe".to_owned(),
                name: "brave.exe".to_owned(),
                pid: 1,
                count: 1,
                token: 0,
                floating: false,
                workspace: None,
            }),
            "Brave"
        );
        assert_eq!(
            format_raw_app_label(&TrayApp {
                id: "brave.exe".to_owned(),
                name: "brave.exe".to_owned(),
                pid: 1,
                count: 3,
                token: 0,
                floating: false,
                workspace: None,
            }),
            "Brave \u{00D7}3"
        );
        assert_eq!(
            format_raw_app_label(&TrayApp {
                id: "Antigravity.exe".to_owned(),
                name: "Antigravity.exe".to_owned(),
                pid: 2,
                count: 1,
                token: 0,
                floating: false,
                workspace: None,
            }),
            "Antigravity"
        );

        // Workspace 1 includes an app without an actionable identity.
        assert!(model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Submenu { label, enabled: true, items }
                if label == "Applications on 1" && items.len() == 3
                    && matches!(items.last(), Some(TrayMenuItem::Item { enabled: false, action: None, .. }))
        )));

        // Workspace 3 is empty -> placed under "Empty Workspaces" submenu.
        assert!(model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Submenu { label, enabled: true, items }
                if label == "Empty Workspaces"
                    && items == &vec![TrayMenuItem::Item {
                        label: "3".to_owned(),
                        enabled: true,
                        checked: false,
                        action: Some(TrayAction::SwitchWorkspace("3".to_owned())),
                    }]
        )));
    }

    #[test]
    fn open_config_uses_native_editor_after_reload() {
        let model = build_tray_menu_model(&sample_state());
        // "Open Config" sits immediately after "Reload Config" and is enabled in normal mode.
        let reload_idx = model.items.iter().position(|item| {
            matches!(
                item,
                TrayMenuItem::Item {
                    label,
                    action: Some(TrayAction::ReloadConfig),
                    ..
                } if label == "Reload Config"
            )
        });
        assert_eq!(
            reload_idx.and_then(|i| model.items.get(i + 1)),
            Some(&TrayMenuItem::Item {
                label: "Open Config".to_owned(),
                enabled: true,
                checked: false,
                action: Some(TrayAction::OpenInEditor),
            })
        );
    }

    #[test]
    fn read_only_disables_mutation_but_keeps_quit_enabled() {
        let mut state = sample_state();
        state.read_only = true;
        let ro_model = build_tray_menu_model(&state);
        assert!(ro_model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Item {
                label,
                enabled: false,
                action: Some(TrayAction::ToggleEnable),
                ..
            } if label == "Disable AeroGrid"
        )));
        assert!(ro_model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Item {
                label,
                enabled: false,
                action: Some(TrayAction::OpenInEditor),
                ..
            } if label == "Open Config"
        )));
        assert!(ro_model.items.iter().any(|item| matches!(
            item,
            TrayMenuItem::Item {
                label,
                enabled: true,
                action: Some(TrayAction::Quit),
                ..
            } if label == "Quit AeroGrid"
        )));
    }

    #[test]
    fn single_app_settings_use_opaque_token_and_labels_even_when_paused() {
        let mut state = sample_state();
        state.workspace_labels.insert("2".into(), "R&D".into());
        for read_only in [false, true] {
            state.enabled = false;
            state.read_only = read_only;
            let model = build_tray_menu_model(&state);
            assert!(model.items.iter().any(|item| matches!(item,
                TrayMenuItem::Item { label, enabled, action: Some(TrayAction::OpenInEditor), .. }
                if label == "Open Config" && *enabled != read_only
            )));
            assert!(model.items.iter().any(|item| matches!(item,
                TrayMenuItem::Item { label, enabled, action: Some(TrayAction::EditConfig), .. }
                if label == "Settings…" && *enabled != read_only
            )));
            assert!(model.items.iter().any(|item| matches!(item,
                TrayMenuItem::Item { label, enabled: false, action: Some(TrayAction::SwitchWorkspace(ws)), .. }
                if ws == "2" && label == "[2] R&&D    Slack"
            )));
            let app = model.items.iter().find_map(|item| match item {
                TrayMenuItem::Submenu { label, items, .. }
                    if label == "Applications on [2] R&&D" =>
                {
                    items.first()
                }
                _ => None,
            });
            if read_only {
                assert!(matches!(
                    app,
                    Some(TrayMenuItem::Item {
                        enabled: false,
                        action: None,
                        ..
                    })
                ));
            } else {
                let Some(TrayMenuItem::Submenu { items, .. }) = app else {
                    panic!("expected Slack preferences");
                };
                assert_eq!(items.len(), 2);
                for (item, title) in items.iter().zip(["Always float…", "Open on [2] R&&D…"]) {
                    assert!(matches!(item, TrayMenuItem::Item {
                        label, enabled: true, checked: true, action: Some(TrayAction::AppSettings(u64::MAX))
                    } if label == title));
                }
            }
        }
    }

    #[test]
    fn applications_beyond_the_first_16_remain_actionable() {
        let mut state = sample_state();
        let apps: Vec<TrayApp> = (0..20)
            .map(|i| TrayApp {
                id: format!("app{i}.exe"),
                name: format!("App {i}"),
                pid: 1000 + i,
                count: 1,
                token: u64::from(i) + 1,
                floating: false,
                workspace: None,
            })
            .collect();
        state.mac.by_workspace.insert("1".to_owned(), apps);

        let model = build_tray_menu_model(&state);
        let sub = model.items.iter().find_map(|item| match item {
            TrayMenuItem::Submenu { label, items, .. } if label == "Applications on 1" => {
                Some(items)
            }
            _ => None,
        });
        let Some(rows) = sub else {
            panic!("expected Applications on 1 submenu");
        };
        assert_eq!(rows.len(), 20);
        assert!(
            matches!(rows.last(), Some(TrayMenuItem::Submenu { items, .. })
            if matches!(items.first(), Some(TrayMenuItem::Item {
                action: Some(TrayAction::AppSettings(20)), enabled: true, ..
            })))
        );
    }

    #[cfg(windows)]
    #[test]
    fn create_and_destroy_real_win32_hicon_from_badge() {
        use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

        let pixels = render_workspace_badge_bgra32("A", false, true);
        let hicon = win32::create_hicon_from_bgra32(&pixels);
        assert!(!hicon.is_null(), "expected non-null HICON from badge DIB");
        // SAFETY: `hicon` was created by `create_hicon_from_bgra32` above and is destroyed once here.
        let destroyed = unsafe { DestroyIcon(hicon) };
        assert_ne!(destroyed, 0, "DestroyIcon should succeed");
    }
}
