//! Pure cross-platform macOS audio math, tray title formatting, and TCC reset bundle-ID
//! validation (`TDD.md §7.3.4`, `C2`, `C3`, `H1`).
//!
//! Zero `unsafe` code and zero macOS FFI dependencies so every edge case (NaN clamping, AVRCP
//! quantization step-up guard, unmute-on-up, allowlisted bundle IDs) is unit-tested on Linux,
//! macOS, and Windows.

use aero_platform::{TrayMenuState, VolumeOp};

/// Strict bundle-ID allowlist permitted for scoped `/usr/bin/tccutil reset Accessibility` (`C2`).
pub const ALLOWED_TCC_RESET_BUNDLE_IDS: &[&str] =
    &["io.aerogrid.daemon", "io.aerogrid.daemon.debug"];

/// Computed `CoreAudio` target transition and HUD display values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeTransition {
    pub target_scalar: Option<f32>,
    pub target_muted: Option<bool>,
    pub display_percent: u8,
    pub display_muted: bool,
}

/// Converts a normalized `0.0..=1.0` `CoreAudio` volume scalar to `0..=100` display percentage.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn scalar_to_percent(scalar: f32) -> u8 {
    let clamped = if scalar.is_finite() {
        scalar.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (clamped * 100.0).round().clamp(0.0, 100.0) as u8
}

/// Computes the next `CoreAudio` volume scalar and mute state for `op` (`TDD.md §7.3.4`, `H1`):
/// - `Up` uses `step_bps` (default `625` = `6.25%` = 1/16th macOS notch) and unmutes when muted.
/// - `Down` uses `step_bps` without forcing unmute.
/// - `Set(percent)` clamps to `0..=100` and unmutes when `percent > 0 && current_muted`.
/// - `Mute` / `Unmute` / `MuteToggle` mutate only mute state.
#[must_use]
pub fn compute_volume_transition(
    current_scalar: f32,
    current_muted: bool,
    op: VolumeOp,
) -> VolumeTransition {
    let cur = if current_scalar.is_finite() {
        current_scalar.clamp(0.0, 1.0)
    } else {
        0.0
    };
    match op {
        VolumeOp::Up { step_bps, .. } => {
            let step = f32::from(step_bps) / 10_000.0;
            let next = (cur + step).clamp(0.0, 1.0);
            let target_muted = current_muted.then_some(false);
            VolumeTransition {
                target_scalar: Some(next),
                target_muted,
                display_percent: scalar_to_percent(next),
                display_muted: false,
            }
        }
        VolumeOp::Down { step_bps, .. } => {
            let step = f32::from(step_bps) / 10_000.0;
            let next = (cur - step).clamp(0.0, 1.0);
            VolumeTransition {
                target_scalar: Some(next),
                target_muted: None,
                display_percent: scalar_to_percent(next),
                display_muted: current_muted,
            }
        }
        VolumeOp::Set { percent, .. } => {
            let pct = percent.min(100);
            let next = f32::from(pct) / 100.0;
            let unmute = pct > 0 && current_muted;
            VolumeTransition {
                target_scalar: Some(next),
                target_muted: unmute.then_some(false),
                display_percent: pct,
                display_muted: if unmute { false } else { current_muted },
            }
        }
        VolumeOp::Mute { .. } => VolumeTransition {
            target_scalar: None,
            target_muted: Some(true),
            display_percent: scalar_to_percent(cur),
            display_muted: true,
        },
        VolumeOp::Unmute { .. } => VolumeTransition {
            target_scalar: None,
            target_muted: Some(false),
            display_percent: scalar_to_percent(cur),
            display_muted: false,
        },
        VolumeOp::MuteToggle { .. } => {
            let next_muted = !current_muted;
            VolumeTransition {
                target_scalar: None,
                target_muted: Some(next_muted),
                display_percent: scalar_to_percent(cur),
                display_muted: next_muted,
            }
        }
    }
}

/// One-shot Bluetooth AVRCP quantization guard (`H1`): if `VolumeOp::Up` requested an increase
/// from `prev_scalar` to `requested`, and device readback stayed within `0.005` of `prev_scalar`
/// while `requested < 1.0`, nudges the request up by `+2.5%` once so coarse hardware steps advance.
#[must_use]
pub fn avrcp_step_up_nudge(
    prev_scalar: f32,
    requested: f32,
    readback: f32,
    op: VolumeOp,
) -> Option<f32> {
    if !matches!(op, VolumeOp::Up { .. }) {
        return None;
    }
    if !prev_scalar.is_finite() || !requested.is_finite() || !readback.is_finite() {
        return None;
    }
    if requested > prev_scalar + 0.005
        && (readback - prev_scalar).abs() < 0.005
        && requested < 0.999
    {
        Some((requested + 0.025).min(1.0))
    } else {
        None
    }
}

/// Parses a macOS `MonitorInfo.id` (`"cg-display-<id>"`, `"cg:<id>"`, or bare `"<id>"`) into its
/// numeric `CGDirectDisplayID` for multi-monitor HUD placement (`Review #1 #3`).
#[must_use]
pub fn parse_macos_monitor_cg_id(monitor_id: &str) -> Option<u32> {
    let trimmed = monitor_id.trim();
    let num = trimmed
        .strip_prefix("cg-display-")
        .or_else(|| trimmed.strip_prefix("cg:"))
        .unwrap_or(trimmed);
    num.parse::<u32>().ok()
}

/// Validates that a macOS bundle ID and bundle path belong strictly to an allowlisted signed
/// `AeroGrid` `.app` bundle before permitting `/usr/bin/tccutil reset Accessibility` (`C2`).
pub fn validate_tcc_reset_bundle(bundle_id: &str, bundle_path: &str) -> Result<(), &'static str> {
    if bundle_path.is_empty()
        || !bundle_path.starts_with('/')
        || !std::path::Path::new(bundle_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        return Err("TCC reset is only permitted from an installed .app bundle");
    }
    if !ALLOWED_TCC_RESET_BUNDLE_IDS.contains(&bundle_id) {
        return Err("Bundle identifier is not in the AeroGrid TCC reset allowlist");
    }
    Ok(())
}

/// Plain text equivalent of the attributed menu bar label.
#[must_use]
pub fn format_tray_button_title(state: &TrayMenuState, secure_input_active: bool) -> String {
    tray_label(state, secure_input_active).0
}

/// `AppKit` measures attributed ranges in UTF-16 code units, including for emoji names.
pub(crate) fn tray_label(
    state: &TrayMenuState,
    secure_input_active: bool,
) -> (String, Option<(usize, usize)>) {
    let mut text = String::new();
    let mut bold = None;
    for (id, name) in &state.visible_workspaces {
        if !text.is_empty() {
            text.push_str(" | ");
        }
        if state.focused_monitor_id.as_ref() == Some(id) {
            bold = Some((text.encode_utf16().count(), name.encode_utf16().count()));
        }
        text.push_str(name);
    }
    if text.is_empty() {
        text.clone_from(&state.active_workspace);
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(text);
    }
    if !state.enabled {
        parts.push("(off)".to_owned());
    } else if state.read_only {
        parts.push("(ro)".to_owned());
    } else if let Some(ref mode) = state.active_mode
        && mode != "main"
    {
        parts.push(format!("[{mode}]"));
    }
    if secure_input_active || state.wal_warning.is_some() {
        parts.push("!".to_owned());
    }
    (parts.join(" "), bold)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_transition_handles_16th_notch_unmute_nan_and_avrcp_nudge() {
        let up = compute_volume_transition(
            0.5,
            true,
            VolumeOp::Up {
                step_bps: VolumeOp::STANDARD_STEP_BPS,
                show_gui: true,
            },
        );
        assert_eq!(up.target_muted, Some(false));
        assert_eq!(up.display_percent, 56);
        assert!(!up.display_muted);

        let down = compute_volume_transition(
            f32::NAN,
            true,
            VolumeOp::Down {
                step_bps: VolumeOp::STANDARD_STEP_BPS,
                show_gui: false,
            },
        );
        assert_eq!(down.target_scalar, Some(0.0));
        assert_eq!(down.target_muted, None);
        assert!(down.display_muted);

        let set_zero = compute_volume_transition(
            0.4,
            true,
            VolumeOp::Set {
                percent: 0,
                show_gui: true,
            },
        );
        assert_eq!(set_zero.target_muted, None);
        assert_eq!(set_zero.display_percent, 0);

        let set_over = compute_volume_transition(
            0.2,
            true,
            VolumeOp::Set {
                percent: 150,
                show_gui: true,
            },
        );
        assert_eq!(set_over.target_scalar, Some(1.0));
        assert_eq!(set_over.target_muted, Some(false));
        assert_eq!(set_over.display_percent, 100);

        // AVRCP quantization guard nudges once when hardware rounds back down.
        let nudge = avrcp_step_up_nudge(
            0.50,
            0.5625,
            0.501,
            VolumeOp::Up {
                step_bps: 625,
                show_gui: true,
            },
        );
        assert!(nudge.is_some_and(|v| (v - 0.5875).abs() < 0.001));
        assert!(
            avrcp_step_up_nudge(
                0.50,
                0.5625,
                0.56,
                VolumeOp::Up {
                    step_bps: 625,
                    show_gui: true
                }
            )
            .is_none()
        );
    }

    #[test]
    fn tcc_reset_bundle_allowlist_and_tray_title_formatting() {
        assert!(
            validate_tcc_reset_bundle("io.aerogrid.daemon", "/Applications/AeroGrid.app").is_ok()
        );
        assert!(
            validate_tcc_reset_bundle("io.aerogrid.daemon.debug", "/Users/dev/AeroGrid.app")
                .is_ok()
        );
        assert!(
            validate_tcc_reset_bundle("com.apple.Terminal", "/System/Applications/Terminal.app")
                .is_err()
        );
        assert!(
            validate_tcc_reset_bundle("io.aerogrid.daemon", "/usr/local/bin/aerogrid-daemon")
                .is_err()
        );
        assert!(validate_tcc_reset_bundle("io.aerogrid.daemon", "relative/AeroGrid.app").is_err());

        let st = TrayMenuState {
            enabled: true,
            read_only: false,
            active_mode: Some("service".to_owned()),
            active_workspace: "3".to_owned(),
            workspaces: vec!["1".to_owned(), "3".to_owned()],
            visible_workspaces: Vec::new(),
            focused_monitor_id: Some("cg:1".to_owned()),
            wal_warning: None,
            login_item_warning: None,
            ..Default::default()
        };
        assert_eq!(format_tray_button_title(&st, false), "3 [service]");
        assert_eq!(format_tray_button_title(&st, true), "3 [service] !");
    }

    #[test]
    fn tray_focus_is_a_utf16_range_in_spatial_order() {
        let mut state = TrayMenuState {
            enabled: true,
            visible_workspaces: vec![
                ("L".into(), "🌙".into()),
                ("M".into(), "10".into()),
                ("R".into(), "A".into()),
            ],
            ..Default::default()
        };
        for (id, offset, len) in [("L", 0, 2), ("M", 5, 2), ("R", 10, 1)] {
            state.focused_monitor_id = Some(id.into());
            assert_eq!(
                tray_label(&state, false),
                ("🌙 | 10 | A".into(), Some((offset, len)))
            );
        }
        state.visible_workspaces[1].1 = "B".into();
        assert_eq!(
            tray_label(&state, true),
            ("🌙 | B | A !".into(), Some((9, 1)))
        );
        state.visible_workspaces.drain(0..2);
        assert_eq!(tray_label(&state, false), ("A".into(), Some((0, 1))));
        state.workspace_labels.insert("A".into(), "🎵".into());
        assert_eq!(tray_label(&state, false), ("A".into(), Some((0, 1))));
    }

    #[test]
    fn parse_macos_monitor_cg_id_handles_canonical_cg_display_prefix() {
        assert_eq!(parse_macos_monitor_cg_id("cg-display-42"), Some(42));
        assert_eq!(parse_macos_monitor_cg_id("cg:7"), Some(7));
        assert_eq!(parse_macos_monitor_cg_id("1"), Some(1));
        assert_eq!(parse_macos_monitor_cg_id("virtual-fallback"), None);
        assert_eq!(parse_macos_monitor_cg_id(""), None);
    }
}
