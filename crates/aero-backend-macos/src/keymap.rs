//! macOS Carbon virtual keycode (`kVK_*`) and modifier mask compiler plus `RegisterEventHotKey`
//! `OSStatus` diagnostics (`TDD.md §7.3.4`, `keysMap.swift`, `<HIToolbox/Events.h>`).

use aero_platform::{CompiledBinding, CompiledKeymap, KeyModifiers, PhysicalKey};

/// Carbon modifier mask for Command (`cmdKey` in `<Carbon/Events.h>`).
pub const CARBON_CMD_KEY: u32 = 0x0100;
/// Carbon modifier mask for Shift (`shiftKey` in `<Carbon/Events.h>`).
pub const CARBON_SHIFT_KEY: u32 = 0x0200;
/// Carbon modifier mask for Option/Alt (`optionKey` in `<Carbon/Events.h>`).
pub const CARBON_OPTION_KEY: u32 = 0x0800;
/// Carbon modifier mask for Control (`controlKey` in `<Carbon/Events.h>`).
pub const CARBON_CONTROL_KEY: u32 = 0x1000;

/// Carbon `OSStatus`: `eventInternalErr` (also returned on macOS Sequoia 15.0–15.1 for Option hotkeys).
pub const OSSTATUS_EVENT_INTERNAL_ERR: i32 = -9868;
/// Carbon `OSStatus`: `eventHotKeyExistsErr` (hotkey already claimed by Spotlight/system/another app).
pub const OSSTATUS_EVENT_HOTKEY_EXISTS_ERR: i32 = -9878;
/// Carbon `OSStatus`: `eventHotKeyInvalidErr`.
pub const OSSTATUS_EVENT_HOTKEY_INVALID_ERR: i32 = -9879;
/// Carbon `OSStatus`: `paramErr`.
pub const OSSTATUS_PARAM_ERR: i32 = -50;

/// Compiled Carbon hotkey specification ready for `RegisterEventHotKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarbonHotkeySpec {
    /// Upstream 1-based binding ID dispatched back to `Brain` in `PlatformEvent::HotkeyTriggered`.
    pub binding_id: u32,
    pub mode: String,
    pub registration: Option<aero_platform::CommandToken>,
    pub repeatable: bool,
    /// Monotonic keymap-generation cookie paired with `binding_id` to drop stale mode callbacks (`H7`).
    pub keymap_gen: u64,
    pub raw_notation: String,
    pub modifiers: KeyModifiers,
    pub virtual_keycode: u32,
    pub carbon_modifiers: u32,
}

/// Converts cross-platform [`KeyModifiers`] to exact Carbon modifier bitmask (`TDD.md §7.1`).
#[must_use]
pub const fn modifiers_to_carbon_mask(mods: KeyModifiers) -> u32 {
    let mut mask = 0u32;
    if mods.contains(KeyModifiers::SUPER) {
        mask |= CARBON_CMD_KEY;
    }
    if mods.contains(KeyModifiers::SHIFT) {
        mask |= CARBON_SHIFT_KEY;
    }
    if mods.contains(KeyModifiers::ALT) {
        mask |= CARBON_OPTION_KEY;
    }
    if mods.contains(KeyModifiers::CTRL) {
        mask |= CARBON_CONTROL_KEY;
    }
    mask
}

/// Exhaustive 100-key bijection from [`PhysicalKey`] to Apple `<HIToolbox/Events.h>` `kVK_*`
/// virtual keycodes (`L1`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub const fn physical_key_to_macos_vk(key: PhysicalKey) -> u32 {
    match key {
        PhysicalKey::A => 0x00,
        PhysicalKey::S => 0x01,
        PhysicalKey::D => 0x02,
        PhysicalKey::F => 0x03,
        PhysicalKey::H => 0x04,
        PhysicalKey::G => 0x05,
        PhysicalKey::Z => 0x06,
        PhysicalKey::X => 0x07,
        PhysicalKey::C => 0x08,
        PhysicalKey::V => 0x09,
        PhysicalKey::IsoSection => 0x0A,
        PhysicalKey::B => 0x0B,
        PhysicalKey::Q => 0x0C,
        PhysicalKey::W => 0x0D,
        PhysicalKey::E => 0x0E,
        PhysicalKey::R => 0x0F,
        PhysicalKey::Y => 0x10,
        PhysicalKey::T => 0x11,
        PhysicalKey::Digit1 => 0x12,
        PhysicalKey::Digit2 => 0x13,
        PhysicalKey::Digit3 => 0x14,
        PhysicalKey::Digit4 => 0x15,
        PhysicalKey::Digit6 => 0x16,
        PhysicalKey::Digit5 => 0x17,
        PhysicalKey::Equal => 0x18,
        PhysicalKey::Digit9 => 0x19,
        PhysicalKey::Digit7 => 0x1A,
        PhysicalKey::Minus => 0x1B,
        PhysicalKey::Digit8 => 0x1C,
        PhysicalKey::Digit0 => 0x1D,
        PhysicalKey::RightSquareBracket => 0x1E,
        PhysicalKey::O => 0x1F,
        PhysicalKey::U => 0x20,
        PhysicalKey::LeftSquareBracket => 0x21,
        PhysicalKey::I => 0x22,
        PhysicalKey::P => 0x23,
        PhysicalKey::Enter => 0x24,
        PhysicalKey::L => 0x25,
        PhysicalKey::J => 0x26,
        PhysicalKey::Quote => 0x27,
        PhysicalKey::K => 0x28,
        PhysicalKey::Semicolon => 0x29,
        PhysicalKey::Backslash => 0x2A,
        PhysicalKey::Comma => 0x2B,
        PhysicalKey::Slash => 0x2C,
        PhysicalKey::N => 0x2D,
        PhysicalKey::M => 0x2E,
        PhysicalKey::Period => 0x2F,
        PhysicalKey::Tab => 0x30,
        PhysicalKey::Space => 0x31,
        PhysicalKey::Backtick => 0x32,
        PhysicalKey::Backspace => 0x33,
        PhysicalKey::Esc => 0x35,
        PhysicalKey::F17 => 0x40,
        PhysicalKey::KeypadDecimalMark => 0x41,
        PhysicalKey::KeypadMultiply => 0x43,
        PhysicalKey::KeypadPlus => 0x45,
        PhysicalKey::KeypadClear => 0x47,
        PhysicalKey::KeypadDivide => 0x4B,
        PhysicalKey::KeypadEnter => 0x4C,
        PhysicalKey::KeypadMinus => 0x4E,
        PhysicalKey::F18 => 0x4F,
        PhysicalKey::F19 => 0x50,
        PhysicalKey::KeypadEqual => 0x51,
        PhysicalKey::Keypad0 => 0x52,
        PhysicalKey::Keypad1 => 0x53,
        PhysicalKey::Keypad2 => 0x54,
        PhysicalKey::Keypad3 => 0x55,
        PhysicalKey::Keypad4 => 0x56,
        PhysicalKey::Keypad5 => 0x57,
        PhysicalKey::Keypad6 => 0x58,
        PhysicalKey::Keypad7 => 0x59,
        PhysicalKey::F20 => 0x5A,
        PhysicalKey::Keypad8 => 0x5B,
        PhysicalKey::Keypad9 => 0x5C,
        PhysicalKey::F5 => 0x60,
        PhysicalKey::F6 => 0x61,
        PhysicalKey::F7 => 0x62,
        PhysicalKey::F3 => 0x63,
        PhysicalKey::F8 => 0x64,
        PhysicalKey::F9 => 0x65,
        PhysicalKey::F11 => 0x67,
        PhysicalKey::F13 => 0x69,
        PhysicalKey::F16 => 0x6A,
        PhysicalKey::F14 => 0x6B,
        PhysicalKey::F10 => 0x6D,
        PhysicalKey::F12 => 0x6F,
        PhysicalKey::F15 => 0x71,
        PhysicalKey::Home => 0x73,
        PhysicalKey::PageUp => 0x74,
        PhysicalKey::ForwardDelete => 0x75,
        PhysicalKey::F4 => 0x76,
        PhysicalKey::End => 0x77,
        PhysicalKey::F2 => 0x78,
        PhysicalKey::PageDown => 0x79,
        PhysicalKey::F1 => 0x7A,
        PhysicalKey::Left => 0x7B,
        PhysicalKey::Right => 0x7C,
        PhysicalKey::Down => 0x7D,
        PhysicalKey::Up => 0x7E,
    }
}

/// Compiles a [`CompiledKeymap`] into macOS Carbon hotkey specs tagged with `keymap_gen` (`H7`).
#[must_use]
pub fn compile_carbon_keymap(keymap: &CompiledKeymap, keymap_gen: u64) -> Vec<CarbonHotkeySpec> {
    keymap
        .bindings
        .iter()
        .map(|b| compile_single_binding(b, keymap_gen, &keymap.mode))
        .collect()
}

fn compile_single_binding(b: &CompiledBinding, keymap_gen: u64, mode: &str) -> CarbonHotkeySpec {
    CarbonHotkeySpec {
        binding_id: b.id,
        mode: mode.to_owned(),
        registration: None,
        repeatable: b.repeatable,
        keymap_gen,
        raw_notation: b.raw_notation.clone(),
        modifiers: b.modifiers,
        virtual_keycode: physical_key_to_macos_vk(b.ansi_physical_key),
        carbon_modifiers: modifiers_to_carbon_mask(b.modifiers),
    }
}

/// Formats an actionable warning diagnostic for a failed `RegisterEventHotKey` `OSStatus`
/// (`TDD.md §7.3.4`, `L1`), including the macOS Sequoia 15.0–15.1 `-9868` Option-key hint.
#[must_use]
pub fn format_register_hotkey_error(
    raw_notation: &str,
    modifiers: KeyModifiers,
    os_status: i32,
    macos_version: Option<(u32, u32)>,
) -> String {
    let is_option_only_or_shift =
        modifiers == KeyModifiers::ALT || modifiers == (KeyModifiers::ALT | KeyModifiers::SHIFT);
    let is_sequoia_15_0_or_15_1 = matches!(macos_version, Some((15, 0 | 1)));

    match os_status {
        OSSTATUS_EVENT_INTERNAL_ERR if is_option_only_or_shift && is_sequoia_15_0_or_15_1 => {
            format!(
                "Failed to register hotkey '{raw_notation}' (OSStatus {os_status} eventInternalErr): \
                 macOS Sequoia 15.0–15.1 blocks Option / Option+Shift Carbon hotkeys — upgrade to \
                 macOS 15.2+ or switch modifiers"
            )
        }
        OSSTATUS_EVENT_INTERNAL_ERR if is_option_only_or_shift => {
            format!(
                "Failed to register hotkey '{raw_notation}' (OSStatus {os_status} eventInternalErr): \
                 Option / Option+Shift hotkey rejected by Carbon (on macOS Sequoia 15.0–15.1, upgrade to 15.2+)"
            )
        }
        OSSTATUS_EVENT_INTERNAL_ERR => format!(
            "Failed to register hotkey '{raw_notation}' (OSStatus {os_status} eventInternalErr)"
        ),
        OSSTATUS_EVENT_HOTKEY_EXISTS_ERR => format!(
            "Failed to register hotkey '{raw_notation}' (OSStatus {os_status} eventHotKeyExistsErr): \
             already claimed by macOS or another application (check System Settings -> Keyboard Shortcuts)"
        ),
        OSSTATUS_EVENT_HOTKEY_INVALID_ERR => format!(
            "Failed to register hotkey '{raw_notation}' (OSStatus {os_status} eventHotKeyInvalidErr)"
        ),
        OSSTATUS_PARAM_ERR => {
            format!("Failed to register hotkey '{raw_notation}' (OSStatus {os_status} paramErr)")
        }
        other => format!("Failed to register hotkey '{raw_notation}' (OSStatus {other})"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const ALL_100_PHYSICAL_KEYS: [PhysicalKey; 100] = [
        PhysicalKey::A,
        PhysicalKey::B,
        PhysicalKey::C,
        PhysicalKey::D,
        PhysicalKey::E,
        PhysicalKey::F,
        PhysicalKey::G,
        PhysicalKey::H,
        PhysicalKey::I,
        PhysicalKey::J,
        PhysicalKey::K,
        PhysicalKey::L,
        PhysicalKey::M,
        PhysicalKey::N,
        PhysicalKey::O,
        PhysicalKey::P,
        PhysicalKey::Q,
        PhysicalKey::R,
        PhysicalKey::S,
        PhysicalKey::T,
        PhysicalKey::U,
        PhysicalKey::V,
        PhysicalKey::W,
        PhysicalKey::X,
        PhysicalKey::Y,
        PhysicalKey::Z,
        PhysicalKey::Digit0,
        PhysicalKey::Digit1,
        PhysicalKey::Digit2,
        PhysicalKey::Digit3,
        PhysicalKey::Digit4,
        PhysicalKey::Digit5,
        PhysicalKey::Digit6,
        PhysicalKey::Digit7,
        PhysicalKey::Digit8,
        PhysicalKey::Digit9,
        PhysicalKey::Minus,
        PhysicalKey::Equal,
        PhysicalKey::Period,
        PhysicalKey::Comma,
        PhysicalKey::Slash,
        PhysicalKey::Backslash,
        PhysicalKey::Quote,
        PhysicalKey::Semicolon,
        PhysicalKey::Backtick,
        PhysicalKey::LeftSquareBracket,
        PhysicalKey::RightSquareBracket,
        PhysicalKey::IsoSection,
        PhysicalKey::Space,
        PhysicalKey::Enter,
        PhysicalKey::Esc,
        PhysicalKey::Backspace,
        PhysicalKey::Tab,
        PhysicalKey::Left,
        PhysicalKey::Down,
        PhysicalKey::Up,
        PhysicalKey::Right,
        PhysicalKey::PageUp,
        PhysicalKey::PageDown,
        PhysicalKey::Home,
        PhysicalKey::End,
        PhysicalKey::ForwardDelete,
        PhysicalKey::F1,
        PhysicalKey::F2,
        PhysicalKey::F3,
        PhysicalKey::F4,
        PhysicalKey::F5,
        PhysicalKey::F6,
        PhysicalKey::F7,
        PhysicalKey::F8,
        PhysicalKey::F9,
        PhysicalKey::F10,
        PhysicalKey::F11,
        PhysicalKey::F12,
        PhysicalKey::F13,
        PhysicalKey::F14,
        PhysicalKey::F15,
        PhysicalKey::F16,
        PhysicalKey::F17,
        PhysicalKey::F18,
        PhysicalKey::F19,
        PhysicalKey::F20,
        PhysicalKey::Keypad0,
        PhysicalKey::Keypad1,
        PhysicalKey::Keypad2,
        PhysicalKey::Keypad3,
        PhysicalKey::Keypad4,
        PhysicalKey::Keypad5,
        PhysicalKey::Keypad6,
        PhysicalKey::Keypad7,
        PhysicalKey::Keypad8,
        PhysicalKey::Keypad9,
        PhysicalKey::KeypadClear,
        PhysicalKey::KeypadDecimalMark,
        PhysicalKey::KeypadDivide,
        PhysicalKey::KeypadEnter,
        PhysicalKey::KeypadEqual,
        PhysicalKey::KeypadMinus,
        PhysicalKey::KeypadMultiply,
        PhysicalKey::KeypadPlus,
    ];

    #[test]
    fn all_100_physical_keys_map_bijectively_to_hitoolbox_vk_codes() {
        let mut seen = BTreeSet::new();
        for key in ALL_100_PHYSICAL_KEYS {
            let vk = physical_key_to_macos_vk(key);
            assert!(
                seen.insert(vk),
                "duplicate Carbon virtual keycode 0x{vk:02X} for {key:?}"
            );
        }
        assert_eq!(seen.len(), 100);
        // Spot-check famously non-monotonic Apple HIToolbox constants (`L1`).
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::IsoSection), 0x0A);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit6), 0x16);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit5), 0x17);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit9), 0x19);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit7), 0x1A);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit8), 0x1C);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Digit0), 0x1D);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Backtick), 0x32);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::F20), 0x5A);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Keypad8), 0x5B);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Left), 0x7B);
        assert_eq!(physical_key_to_macos_vk(PhysicalKey::Up), 0x7E);
    }

    #[test]
    fn carbon_modifier_masks_and_osstatus_diagnostics_match_spec() {
        assert_eq!(modifiers_to_carbon_mask(KeyModifiers::SUPER), 0x0100);
        assert_eq!(modifiers_to_carbon_mask(KeyModifiers::SHIFT), 0x0200);
        assert_eq!(modifiers_to_carbon_mask(KeyModifiers::ALT), 0x0800);
        assert_eq!(modifiers_to_carbon_mask(KeyModifiers::CTRL), 0x1000);
        assert_eq!(
            modifiers_to_carbon_mask(KeyModifiers::SUPER | KeyModifiers::ALT | KeyModifiers::SHIFT),
            0x0B00
        );

        let seq = format_register_hotkey_error(
            "alt-h",
            KeyModifiers::ALT,
            OSSTATUS_EVENT_INTERNAL_ERR,
            Some((15, 1)),
        );
        assert!(seq.contains("-9868") && seq.contains("15.0–15.1") && seq.contains("15.2+"));

        let exists = format_register_hotkey_error(
            "cmd-space",
            KeyModifiers::SUPER,
            OSSTATUS_EVENT_HOTKEY_EXISTS_ERR,
            Some((15, 2)),
        );
        assert!(exists.contains("-9878") && exists.contains("eventHotKeyExistsErr"));

        let invalid = format_register_hotkey_error(
            "alt-a",
            KeyModifiers::ALT,
            OSSTATUS_EVENT_HOTKEY_INVALID_ERR,
            None,
        );
        assert!(invalid.contains("-9879"));

        let param =
            format_register_hotkey_error("alt-a", KeyModifiers::ALT, OSSTATUS_PARAM_ERR, None);
        assert!(param.contains("-50"));
    }
}
