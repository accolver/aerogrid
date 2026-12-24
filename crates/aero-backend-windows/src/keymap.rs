//! Pure Set-1 scan-code normalization, `AltGr` state machine, and hook decision logic (`TDD.md §9.1`).
//!
//! Zero `unsafe` and zero Win32 imports so this module compiles and unit-tests on every OS.

use std::collections::HashMap;

use aero_platform::{CompiledKeymap, KeyModifiers, PhysicalKey};

/// Extended `VK_LCONTROL` scan-code lead-in emitted by Windows for European `AltGr`.
pub const ALTGR_LEAD_IN_SCAN: u32 = 0x021D;

/// Default unassigned virtual key injected off-hook to mask `Win`/`Alt` chords.
pub const DEFAULT_MASK_KEY_VK: u32 = 0xE8;

/// Environment variable name carrying the CSPRNG self-injection tag (`dwExtraInfo`).
pub const AERO_INPUT_TAG_ENV: &str = "AEROGRID_INPUT_TAG";

const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;
const VK_PAUSE: u32 = 0x13;

const MOD_SHIFT: u8 = KeyModifiers::SHIFT.bits();
const MOD_CTRL: u8 = KeyModifiers::CTRL.bits();
const MOD_ALT: u8 = KeyModifiers::ALT.bits();
const MOD_SUPER: u8 = KeyModifiers::SUPER.bits();

/// Generates a non-zero CSPRNG input tag for `KBDLLHOOKSTRUCT::dwExtraInfo`.
///
/// Guarantees a non-zero return value so ordinary OS/application events carrying `0`
/// are never mistaken for `AeroGrid` self-injections.
pub fn generate_input_tag() -> Result<usize, getrandom::Error> {
    let mut bytes = [0u8; std::mem::size_of::<usize>()];
    getrandom::fill(&mut bytes)?;
    let raw = usize::from_ne_bytes(bytes);
    Ok(if raw == 0 { 1 } else { raw })
}

/// Normalized hardware Set-1 scan code independent of `0x45` inversion and extended flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NormalizedScanCode {
    /// Standard Set-1 make code (e.g. `RShift = 0x36`).
    Base(u8),
    /// Extended Set-1 make code carrying the `0xE0` prefix cleanly without `& 0x7F` truncation.
    Extended(u8),
    /// Windows inverted `0x45` with `extended = true` (`NumLock`).
    NumLock,
    /// Windows inverted `0x45` with `extended = false`, or `Ctrl+Pause` (`0xC6`).
    Pause,
    /// `PrintScreen` (`0xE037` / `0xB7`) or `Alt+PrintScreen` (`0x54`).
    PrintScreen,
    /// European ISO section key (`0x56`).
    IsoSection,
}

impl NormalizedScanCode {
    /// Maps every distinct [`NormalizedScanCode`] injectively into a collision-free `0..516` bitset slot.
    ///
    /// - `Base(0x00..=0xFF)` -> `0..=255`
    /// - `Extended(0x00..=0xFF)` -> `256..=511`
    /// - Special canonical keys (`NumLock`, `Pause`, `PrintScreen`, `IsoSection`) -> `512..=515`
    #[must_use]
    pub const fn bit_index(self) -> u16 {
        match self {
            Self::Base(code) => code as u16,
            Self::Extended(code) => 256 + (code as u16),
            Self::NumLock => 512,
            Self::Pause => 513,
            Self::PrintScreen => 514,
            Self::IsoSection => 515,
        }
    }
}

/// Maps a platform-neutral [`PhysicalKey`] to its canonical Windows Set-1 [`NormalizedScanCode`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub const fn physical_key_to_scancode(key: PhysicalKey) -> NormalizedScanCode {
    match key {
        PhysicalKey::Esc => NormalizedScanCode::Base(0x01),
        PhysicalKey::Digit1 => NormalizedScanCode::Base(0x02),
        PhysicalKey::Digit2 => NormalizedScanCode::Base(0x03),
        PhysicalKey::Digit3 => NormalizedScanCode::Base(0x04),
        PhysicalKey::Digit4 => NormalizedScanCode::Base(0x05),
        PhysicalKey::Digit5 => NormalizedScanCode::Base(0x06),
        PhysicalKey::Digit6 => NormalizedScanCode::Base(0x07),
        PhysicalKey::Digit7 => NormalizedScanCode::Base(0x08),
        PhysicalKey::Digit8 => NormalizedScanCode::Base(0x09),
        PhysicalKey::Digit9 => NormalizedScanCode::Base(0x0A),
        PhysicalKey::Digit0 => NormalizedScanCode::Base(0x0B),
        PhysicalKey::Minus => NormalizedScanCode::Base(0x0C),
        PhysicalKey::Equal => NormalizedScanCode::Base(0x0D),
        PhysicalKey::Backspace => NormalizedScanCode::Base(0x0E),
        PhysicalKey::Tab => NormalizedScanCode::Base(0x0F),
        PhysicalKey::Q => NormalizedScanCode::Base(0x10),
        PhysicalKey::W => NormalizedScanCode::Base(0x11),
        PhysicalKey::E => NormalizedScanCode::Base(0x12),
        PhysicalKey::R => NormalizedScanCode::Base(0x13),
        PhysicalKey::T => NormalizedScanCode::Base(0x14),
        PhysicalKey::Y => NormalizedScanCode::Base(0x15),
        PhysicalKey::U => NormalizedScanCode::Base(0x16),
        PhysicalKey::I => NormalizedScanCode::Base(0x17),
        PhysicalKey::O => NormalizedScanCode::Base(0x18),
        PhysicalKey::P => NormalizedScanCode::Base(0x19),
        PhysicalKey::LeftSquareBracket => NormalizedScanCode::Base(0x1A),
        PhysicalKey::RightSquareBracket => NormalizedScanCode::Base(0x1B),
        PhysicalKey::Enter => NormalizedScanCode::Base(0x1C),
        PhysicalKey::A => NormalizedScanCode::Base(0x1E),
        PhysicalKey::S => NormalizedScanCode::Base(0x1F),
        PhysicalKey::D => NormalizedScanCode::Base(0x20),
        PhysicalKey::F => NormalizedScanCode::Base(0x21),
        PhysicalKey::G => NormalizedScanCode::Base(0x22),
        PhysicalKey::H => NormalizedScanCode::Base(0x23),
        PhysicalKey::J => NormalizedScanCode::Base(0x24),
        PhysicalKey::K => NormalizedScanCode::Base(0x25),
        PhysicalKey::L => NormalizedScanCode::Base(0x26),
        PhysicalKey::Semicolon => NormalizedScanCode::Base(0x27),
        PhysicalKey::Quote => NormalizedScanCode::Base(0x28),
        PhysicalKey::Backtick => NormalizedScanCode::Base(0x29),
        PhysicalKey::Backslash => NormalizedScanCode::Base(0x2B),
        PhysicalKey::Z => NormalizedScanCode::Base(0x2C),
        PhysicalKey::X => NormalizedScanCode::Base(0x2D),
        PhysicalKey::C => NormalizedScanCode::Base(0x2E),
        PhysicalKey::V => NormalizedScanCode::Base(0x2F),
        PhysicalKey::B => NormalizedScanCode::Base(0x30),
        PhysicalKey::N => NormalizedScanCode::Base(0x31),
        PhysicalKey::M => NormalizedScanCode::Base(0x32),
        PhysicalKey::Comma => NormalizedScanCode::Base(0x33),
        PhysicalKey::Period => NormalizedScanCode::Base(0x34),
        PhysicalKey::Slash => NormalizedScanCode::Base(0x35),
        PhysicalKey::KeypadMultiply => NormalizedScanCode::Base(0x37),
        PhysicalKey::Space => NormalizedScanCode::Base(0x39),
        PhysicalKey::F1 => NormalizedScanCode::Base(0x3B),
        PhysicalKey::F2 => NormalizedScanCode::Base(0x3C),
        PhysicalKey::F3 => NormalizedScanCode::Base(0x3D),
        PhysicalKey::F4 => NormalizedScanCode::Base(0x3E),
        PhysicalKey::F5 => NormalizedScanCode::Base(0x3F),
        PhysicalKey::F6 => NormalizedScanCode::Base(0x40),
        PhysicalKey::F7 => NormalizedScanCode::Base(0x41),
        PhysicalKey::F8 => NormalizedScanCode::Base(0x42),
        PhysicalKey::F9 => NormalizedScanCode::Base(0x43),
        PhysicalKey::F10 => NormalizedScanCode::Base(0x44),
        PhysicalKey::Keypad7 => NormalizedScanCode::Base(0x47),
        PhysicalKey::Keypad8 => NormalizedScanCode::Base(0x48),
        PhysicalKey::Keypad9 => NormalizedScanCode::Base(0x49),
        PhysicalKey::KeypadMinus => NormalizedScanCode::Base(0x4A),
        PhysicalKey::Keypad4 => NormalizedScanCode::Base(0x4B),
        PhysicalKey::Keypad5 => NormalizedScanCode::Base(0x4C),
        PhysicalKey::Keypad6 => NormalizedScanCode::Base(0x4D),
        PhysicalKey::KeypadPlus => NormalizedScanCode::Base(0x4E),
        PhysicalKey::Keypad1 => NormalizedScanCode::Base(0x4F),
        PhysicalKey::Keypad2 => NormalizedScanCode::Base(0x50),
        PhysicalKey::Keypad3 => NormalizedScanCode::Base(0x51),
        PhysicalKey::Keypad0 => NormalizedScanCode::Base(0x52),
        PhysicalKey::KeypadDecimalMark => NormalizedScanCode::Base(0x53),
        PhysicalKey::IsoSection => NormalizedScanCode::IsoSection,
        PhysicalKey::F11 => NormalizedScanCode::Base(0x57),
        PhysicalKey::F12 => NormalizedScanCode::Base(0x58),
        PhysicalKey::KeypadEqual => NormalizedScanCode::Base(0x59),
        PhysicalKey::F13 => NormalizedScanCode::Base(0x64),
        PhysicalKey::F14 => NormalizedScanCode::Base(0x65),
        PhysicalKey::F15 => NormalizedScanCode::Base(0x66),
        PhysicalKey::F16 => NormalizedScanCode::Base(0x67),
        PhysicalKey::F17 => NormalizedScanCode::Base(0x68),
        PhysicalKey::F18 => NormalizedScanCode::Base(0x69),
        PhysicalKey::F19 => NormalizedScanCode::Base(0x6A),
        PhysicalKey::F20 => NormalizedScanCode::Base(0x6B),
        PhysicalKey::KeypadEnter => NormalizedScanCode::Extended(0x1C),
        PhysicalKey::KeypadDivide => NormalizedScanCode::Extended(0x35),
        PhysicalKey::KeypadClear => NormalizedScanCode::NumLock,
        PhysicalKey::Home => NormalizedScanCode::Extended(0x47),
        PhysicalKey::Up => NormalizedScanCode::Extended(0x48),
        PhysicalKey::PageUp => NormalizedScanCode::Extended(0x49),
        PhysicalKey::Left => NormalizedScanCode::Extended(0x4B),
        PhysicalKey::Right => NormalizedScanCode::Extended(0x4D),
        PhysicalKey::End => NormalizedScanCode::Extended(0x4F),
        PhysicalKey::Down => NormalizedScanCode::Extended(0x50),
        PhysicalKey::PageDown => NormalizedScanCode::Extended(0x51),
        PhysicalKey::ForwardDelete => NormalizedScanCode::Extended(0x53),
    }
}

/// Compiles an `aero-platform` [`CompiledKeymap`] into a lock-free Windows [`ModeKeymap`].
#[must_use]
pub fn compile_mode_keymap(keymap: &CompiledKeymap) -> ModeKeymap {
    let mut mode_map = ModeKeymap::new();
    for binding in &keymap.bindings {
        let scan = physical_key_to_scancode(binding.ansi_physical_key);
        mode_map.insert(
            scan,
            binding.modifiers.bits(),
            binding.id,
            binding.repeatable,
        );
    }
    mode_map
}

/// Normalizes a raw Windows `(vk_code, scan_code, extended)` triple into a [`NormalizedScanCode`].
///
/// Handles:
/// - Windows inverted `0x45` (`ext = true` → `NumLock`, `ext = false` → `Pause`)
/// - `Alt+PrintScreen` (`0x54`) and `0xB7`/`0xE037` → `PrintScreen`
/// - `Ctrl+Pause` (`0xC6`) and `VK_PAUSE` → `Pause`
/// - `0x56` → `IsoSection`
/// - `RShift` kept at `Base(0x36)`
/// - `0xE0xx` extended prefixes preserved via [`NormalizedScanCode::Extended`] without blind `& 0x7F` truncation
#[must_use]
pub const fn normalize_scancode(
    vk_code: u32,
    scan_code: u32,
    extended: bool,
) -> NormalizedScanCode {
    let code = (scan_code & 0xFF) as u8;
    let has_e0_prefix = (scan_code & 0xFF00) == 0xE000;
    let is_ext = extended || has_e0_prefix;

    if vk_code == VK_PAUSE || code == 0xC6 {
        return NormalizedScanCode::Pause;
    }
    if code == 0x45 {
        return if is_ext {
            NormalizedScanCode::NumLock
        } else {
            NormalizedScanCode::Pause
        };
    }
    if (code == 0x54 && !is_ext) || code == 0xB7 || (is_ext && code == 0x37) {
        return NormalizedScanCode::PrintScreen;
    }
    if code == 0x56 && !is_ext {
        return NormalizedScanCode::IsoSection;
    }
    if code == 0x36 {
        return NormalizedScanCode::Base(0x36);
    }
    if is_ext {
        NormalizedScanCode::Extended(code)
    } else {
        NormalizedScanCode::Base(code)
    }
}

/// Action metadata stored inside [`ModeKeymap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeymapBinding {
    pub id: u32,
    pub repeatable: bool,
}

/// Immutable per-mode lookup table keyed by `(NormalizedScanCode, modifiers)`.
///
/// Contains zero internal locks; Thread 1 owns a snapshot via atomic `Arc<ModeKeymap>` swap.
#[derive(Debug, Clone, Default)]
pub struct ModeKeymap {
    bindings: HashMap<(NormalizedScanCode, u8), KeymapBinding>,
}

impl ModeKeymap {
    /// Creates an empty keymap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a binding entry for `(scan, modifiers)`.
    pub fn insert(&mut self, scan: NormalizedScanCode, modifiers: u8, id: u32, repeatable: bool) {
        self.bindings
            .insert((scan, modifiers), KeymapBinding { id, repeatable });
    }

    /// Looks up a binding matching `(scan, modifiers)`.
    #[must_use]
    pub fn lookup(&self, scan: NormalizedScanCode, modifiers: u8) -> Option<KeymapBinding> {
        self.bindings.get(&(scan, modifiers)).copied()
    }

    /// Returns `true` when the keymap has no bindings.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Returns the number of bindings in the keymap.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bindings.len()
    }
}

/// Normalized snapshot of a single `KBDLLHOOKSTRUCT` keyboard event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEventInput {
    pub vk_code: u32,
    pub scan_code: u32,
    pub extended: bool,
    pub is_key_up: bool,
    pub is_injected: bool,
    pub dw_extra_info: usize,
}

/// Outcome of processing a single keyboard hook event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDecision {
    /// Forward the event unchanged to Windows and subsequent hooks.
    PassThrough,
    /// Suppress the event and dispatch the matched binding.
    Suppress {
        binding_id: u32,
        /// Whether Thread 1b should inject an unassigned mask key to suppress OS `Win`/`Alt` menus.
        needs_mask_key: bool,
        /// Monotonic generation token used to cancel stale mask injections.
        mask_generation: u64,
    },
    /// Swallow an auto-repeat of an already-suppressed non-repeatable binding without re-firing it.
    SwallowRepeat,
    /// Swallow an orphan key-up for a previously suppressed key-down.
    SwallowOrphanKeyUp {
        /// Updated mask generation after canceling any pending stale mask.
        mask_generation: u64,
    },
}

/// Thread-1 keyboard state machine tracking held/suppressed keys, modifiers, `AltGr`, and mask generation.
#[derive(Debug, Clone)]
pub struct WindowsKeyState {
    self_input_tag: usize,
    held_keys: [u64; 9],
    suppressed_keys: [u64; 9],
    modifiers: u8,
    altgr_lead_in: bool,
    altgr_active: bool,
    mask_generation: u64,
    suppression_enabled: bool,
}

impl WindowsKeyState {
    /// Creates a new key state machine with suppression disabled by default (`TDD.md §9` gate).
    #[must_use]
    pub const fn new(self_input_tag: usize) -> Self {
        Self {
            self_input_tag,
            held_keys: [0; 9],
            suppressed_keys: [0; 9],
            modifiers: 0,
            altgr_lead_in: false,
            altgr_active: false,
            mask_generation: 0,
            suppression_enabled: false,
        }
    }

    /// Enables or disables key suppression (remains `false` until traced local/RDP/remapper checks pass).
    pub const fn set_suppression_enabled(&mut self, enabled: bool) {
        self.suppression_enabled = enabled;
    }

    #[must_use]
    pub const fn is_suppression_enabled(&self) -> bool {
        self.suppression_enabled
    }

    #[must_use]
    pub const fn self_input_tag(&self) -> usize {
        self.self_input_tag
    }

    #[must_use]
    pub const fn modifiers(&self) -> u8 {
        self.modifiers
    }

    #[must_use]
    pub const fn altgr_lead_in(&self) -> bool {
        self.altgr_lead_in
    }

    #[must_use]
    pub const fn altgr_active(&self) -> bool {
        self.altgr_active
    }

    #[must_use]
    pub const fn mask_generation(&self) -> u64 {
        self.mask_generation
    }

    #[must_use]
    pub const fn is_key_held(&self, key: NormalizedScanCode) -> bool {
        bitset_get(&self.held_keys, key.bit_index())
    }

    #[must_use]
    pub const fn is_key_suppressed(&self, key: NormalizedScanCode) -> bool {
        bitset_get(&self.suppressed_keys, key.bit_index())
    }

    /// Clears transient key/modifier/`AltGr` state and advances `mask_generation` to cancel stale masks.
    pub const fn reset_transient_input_state(&mut self) {
        self.held_keys = [0; 9];
        self.suppressed_keys = [0; 9];
        self.modifiers = 0;
        self.altgr_lead_in = false;
        self.altgr_active = false;
        self.mask_generation = self.mask_generation.wrapping_add(1);
    }

    /// Clear-only modifier self-healing: clears stale bits whose OS key state is up, never sets bits.
    ///
    /// Also clears `altgr_active` when `rmenu_down` (or `alt_down`) is false so a lost `VK_RMENU`
    /// key-up (e.g., across UAC/elevated windows) cannot leave `AltGr` permanently stuck.
    #[allow(clippy::fn_params_excessive_bools)]
    pub const fn reconcile_modifiers_clear_only(
        &mut self,
        shift_down: bool,
        ctrl_down: bool,
        alt_down: bool,
        super_down: bool,
        rmenu_down: bool,
    ) {
        if !shift_down {
            self.modifiers &= !MOD_SHIFT;
        }
        if !ctrl_down {
            self.modifiers &= !MOD_CTRL;
        }
        if !alt_down {
            self.modifiers &= !MOD_ALT;
        }
        if !super_down {
            self.modifiers &= !MOD_SUPER;
        }
        if !rmenu_down || !alt_down {
            self.altgr_active = false;
        }
    }

    /// Evaluates a single keyboard hook event against `keymap` and updates internal state.
    pub fn process_event(&mut self, event: KeyEventInput, keymap: &ModeKeymap) -> HookDecision {
        // Skip self-injections solely via CSPRNG tag, preserving external remappers.
        if self.self_input_tag != 0 && event.dw_extra_info == self.self_input_tag {
            return HookDecision::PassThrough;
        }

        let norm = normalize_scancode(event.vk_code, event.scan_code, event.extended);
        let bit = norm.bit_index();

        // Handle European AltGr lead-in (VK_LCONTROL with scan high byte 0x02).
        if event.vk_code == VK_LCONTROL && (event.scan_code & 0xFF00) == 0x0200 {
            self.altgr_lead_in = !event.is_key_up;
            return HookDecision::PassThrough;
        }

        // Handle paired VK_RMENU for AltGr.
        if event.vk_code == VK_RMENU {
            if event.is_key_up {
                if self.altgr_active {
                    self.altgr_active = false;
                    self.altgr_lead_in = false;
                    return HookDecision::PassThrough;
                }
            } else if self.altgr_lead_in || self.altgr_active {
                self.altgr_lead_in = false;
                self.altgr_active = true;
                return HookDecision::PassThrough;
            }
        }

        // Ambiguous AltGr sequence: clear lead-in and pass through rather than misinterpreting.
        if self.altgr_lead_in {
            self.altgr_lead_in = false;
            if event.is_key_up {
                bitset_clear(&mut self.held_keys, bit);
            } else {
                bitset_set(&mut self.held_keys, bit);
            }
            return HookDecision::PassThrough;
        }

        // Track standard modifier keys.
        if let Some(mod_bit) = modifier_bit_for_vk(event.vk_code) {
            if event.is_key_up {
                bitset_clear(&mut self.held_keys, bit);
                self.modifiers &= !mod_bit;
                if bitset_get(&self.suppressed_keys, bit) {
                    bitset_clear(&mut self.suppressed_keys, bit);
                    self.mask_generation = self.mask_generation.wrapping_add(1);
                    return HookDecision::SwallowOrphanKeyUp {
                        mask_generation: self.mask_generation,
                    };
                }
            } else {
                bitset_set(&mut self.held_keys, bit);
                self.modifiers |= mod_bit;
            }
            return HookDecision::PassThrough;
        }

        // Non-modifier key-up.
        if event.is_key_up {
            bitset_clear(&mut self.held_keys, bit);
            if bitset_get(&self.suppressed_keys, bit) {
                bitset_clear(&mut self.suppressed_keys, bit);
                self.mask_generation = self.mask_generation.wrapping_add(1);
                return HookDecision::SwallowOrphanKeyUp {
                    mask_generation: self.mask_generation,
                };
            }
            return HookDecision::PassThrough;
        }

        // Non-modifier key-down.
        let is_repeat = bitset_get(&self.held_keys, bit);
        bitset_set(&mut self.held_keys, bit);

        if self.altgr_active || !self.suppression_enabled {
            return HookDecision::PassThrough;
        }

        let Some(binding) = keymap.lookup(norm, self.modifiers) else {
            return HookDecision::PassThrough;
        };

        if is_repeat && !binding.repeatable {
            return if bitset_get(&self.suppressed_keys, bit) {
                HookDecision::SwallowRepeat
            } else {
                HookDecision::PassThrough
            };
        }

        bitset_set(&mut self.suppressed_keys, bit);
        let needs_mask_key = (self.modifiers & (MOD_ALT | MOD_SUPER)) != 0;
        if needs_mask_key {
            self.mask_generation = self.mask_generation.wrapping_add(1);
        }
        HookDecision::Suppress {
            binding_id: binding.id,
            needs_mask_key,
            mask_generation: self.mask_generation,
        }
    }
}

const fn modifier_bit_for_vk(vk_code: u32) -> Option<u8> {
    match vk_code {
        VK_LSHIFT | VK_RSHIFT => Some(MOD_SHIFT),
        VK_LCONTROL | VK_RCONTROL => Some(MOD_CTRL),
        VK_LMENU | VK_RMENU => Some(MOD_ALT),
        VK_LWIN | VK_RWIN => Some(MOD_SUPER),
        _ => None,
    }
}

const fn bitset_get(bits: &[u64; 9], idx: u16) -> bool {
    let word = (idx >> 6) as usize;
    let offset = idx & 63;
    (bits[word] & (1u64 << offset)) != 0
}

const fn bitset_set(bits: &mut [u64; 9], idx: u16) {
    let word = (idx >> 6) as usize;
    let offset = idx & 63;
    bits[word] |= 1u64 << offset;
}

const fn bitset_clear(bits: &mut [u64; 9], idx: u16) {
    let word = (idx >> 6) as usize;
    let offset = idx & 63;
    bits[word] &= !(1u64 << offset);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_down(vk_code: u32, scan_code: u32, extended: bool) -> KeyEventInput {
        KeyEventInput {
            vk_code,
            scan_code,
            extended,
            is_key_up: false,
            is_injected: false,
            dw_extra_info: 0,
        }
    }

    fn key_up(vk_code: u32, scan_code: u32, extended: bool) -> KeyEventInput {
        KeyEventInput {
            vk_code,
            scan_code,
            extended,
            is_key_up: true,
            is_injected: false,
            dw_extra_info: 0,
        }
    }

    #[test]
    fn generate_input_tag_is_non_zero() {
        for _ in 0..8 {
            let tag = generate_input_tag();
            assert!(tag.is_ok());
            assert_ne!(tag.ok(), Some(0));
        }
    }

    #[test]
    fn normalize_scancode_handles_windows_quirks() {
        assert_eq!(
            normalize_scancode(0x90, 0x45, true),
            NormalizedScanCode::NumLock
        );
        assert_eq!(
            normalize_scancode(0x13, 0x45, false),
            NormalizedScanCode::Pause
        );
        assert_eq!(
            normalize_scancode(0x13, 0xC6, false),
            NormalizedScanCode::Pause
        );
        assert_eq!(
            normalize_scancode(0x2C, 0x54, false),
            NormalizedScanCode::PrintScreen
        );
        assert_eq!(
            normalize_scancode(0x2C, 0xE037, false),
            NormalizedScanCode::PrintScreen
        );
        assert_eq!(
            normalize_scancode(0xE2, 0x56, false),
            NormalizedScanCode::IsoSection
        );
        assert_eq!(
            normalize_scancode(0xA1, 0x36, false),
            NormalizedScanCode::Base(0x36)
        );
        assert_eq!(
            normalize_scancode(0xA1, 0x36, true),
            NormalizedScanCode::Base(0x36)
        );
        assert_eq!(
            normalize_scancode(0x25, 0xE04B, false),
            NormalizedScanCode::Extended(0x4B)
        );
        assert_eq!(
            normalize_scancode(0x00, 0xE081, false),
            NormalizedScanCode::Extended(0x81)
        );
    }

    #[test]
    fn self_injection_passes_through_but_external_injected_events_do_not() {
        let mut map = ModeKeymap::new();
        let h = normalize_scancode(0x48, 0x23, false);
        map.insert(h, MOD_ALT, 42, false);

        let mut state = WindowsKeyState::new(0xDEAD_BEEF);
        state.set_suppression_enabled(true);

        // Press Alt.
        assert_eq!(
            state.process_event(key_down(VK_LMENU, 0x38, false), &map),
            HookDecision::PassThrough
        );

        // Self-injected H must pass through.
        let self_event = KeyEventInput {
            vk_code: 0x48,
            scan_code: 0x23,
            extended: false,
            is_key_up: false,
            is_injected: true,
            dw_extra_info: 0xDEAD_BEEF,
        };
        assert_eq!(
            state.process_event(self_event, &map),
            HookDecision::PassThrough
        );

        // External remapper (injected=true, different tag) is still matched.
        let external_event = KeyEventInput {
            dw_extra_info: 0x1234,
            ..self_event
        };
        assert_eq!(
            state.process_event(external_event, &map),
            HookDecision::Suppress {
                binding_id: 42,
                needs_mask_key: true,
                mask_generation: 1,
            }
        );

        // Orphan key-up is swallowed and advances mask generation.
        assert_eq!(
            state.process_event(key_up(0x48, 0x23, false), &map),
            HookDecision::SwallowOrphanKeyUp { mask_generation: 2 }
        );
    }

    #[test]
    fn suppression_defaults_false() {
        let mut map = ModeKeymap::new();
        map.insert(normalize_scancode(0x48, 0x23, false), MOD_ALT, 1, false);

        let mut state = WindowsKeyState::new(99);
        assert!(!state.is_suppression_enabled());
        state.process_event(key_down(VK_LMENU, 0x38, false), &map);
        assert_eq!(
            state.process_event(key_down(0x48, 0x23, false), &map),
            HookDecision::PassThrough
        );
    }

    #[test]
    fn altgr_sequence_never_triggers_alt_bindings() {
        let mut map = ModeKeymap::new();
        // Alt+7 binding (would conflict with '{' on German keyboards without AltGr protection).
        map.insert(normalize_scancode(0x37, 0x08, false), MOD_ALT, 7, false);

        let mut state = WindowsKeyState::new(77);
        state.set_suppression_enabled(true);

        // Fake LCtrl lead-in with scan high byte 0x02.
        assert_eq!(
            state.process_event(key_down(VK_LCONTROL, ALTGR_LEAD_IN_SCAN, false), &map),
            HookDecision::PassThrough
        );
        assert!(state.altgr_lead_in());
        assert_eq!(state.modifiers(), 0);

        // Paired RMENU activates altgr_active without setting MOD_ALT.
        assert_eq!(
            state.process_event(key_down(VK_RMENU, 0x38, true), &map),
            HookDecision::PassThrough
        );
        assert!(state.altgr_active());
        assert_eq!(state.modifiers() & MOD_ALT, 0);

        // Pressing '7' must pass through.
        assert_eq!(
            state.process_event(key_down(0x37, 0x08, false), &map),
            HookDecision::PassThrough
        );
        state.process_event(key_up(0x37, 0x08, false), &map);

        // Release AltGr.
        state.process_event(key_up(VK_LCONTROL, ALTGR_LEAD_IN_SCAN, false), &map);
        state.process_event(key_up(VK_RMENU, 0x38, true), &map);
        assert!(!state.altgr_active());
        assert!(!state.altgr_lead_in());
    }

    #[test]
    fn ambiguous_altgr_sequence_passes_through_and_clears_lead_in() {
        let mut map = ModeKeymap::new();
        map.insert(normalize_scancode(0x37, 0x08, false), 0, 7, false);

        let mut state = WindowsKeyState::new(77);
        state.set_suppression_enabled(true);
        state.process_event(key_down(VK_LCONTROL, ALTGR_LEAD_IN_SCAN, false), &map);
        assert!(state.altgr_lead_in());

        // Unexpected non-RMENU key arrives while lead-in is active.
        assert_eq!(
            state.process_event(key_down(0x37, 0x08, false), &map),
            HookDecision::PassThrough
        );
        assert!(!state.altgr_lead_in());
    }

    #[test]
    fn repeat_policy_gates_non_repeatable_bindings() {
        let mut map = ModeKeymap::new();
        let j = normalize_scancode(0x4A, 0x24, false);
        let k = normalize_scancode(0x4B, 0x25, false);
        map.insert(j, 0, 1, false);
        map.insert(k, 0, 2, true);

        let mut state = WindowsKeyState::new(11);
        state.set_suppression_enabled(true);

        assert_eq!(
            state.process_event(key_down(0x4A, 0x24, false), &map),
            HookDecision::Suppress {
                binding_id: 1,
                needs_mask_key: false,
                mask_generation: 0,
            }
        );
        // Repeat of non-repeatable suppressed binding is swallowed without re-firing or leaking.
        assert_eq!(
            state.process_event(key_down(0x4A, 0x24, false), &map),
            HookDecision::SwallowRepeat
        );

        assert_eq!(
            state.process_event(key_down(0x4B, 0x25, false), &map),
            HookDecision::Suppress {
                binding_id: 2,
                needs_mask_key: false,
                mask_generation: 0,
            }
        );
        // Repeat of repeatable binding fires again.
        assert_eq!(
            state.process_event(key_down(0x4B, 0x25, false), &map),
            HookDecision::Suppress {
                binding_id: 2,
                needs_mask_key: false,
                mask_generation: 0,
            }
        );
    }

    #[test]
    fn reconcile_modifiers_is_clear_only_and_reset_advances_mask_generation() {
        let map = ModeKeymap::new();
        let mut state = WindowsKeyState::new(1);
        state.process_event(key_down(VK_LMENU, 0x38, false), &map);
        state.process_event(key_down(VK_LSHIFT, 0x2A, false), &map);
        assert_eq!(state.modifiers(), MOD_ALT | MOD_SHIFT);

        // Must clear ALT, keep SHIFT, and NEVER set CTRL or SUPER.
        state.reconcile_modifiers_clear_only(true, true, false, true, false);
        assert_eq!(state.modifiers(), MOD_SHIFT);

        let gen_before = state.mask_generation();
        state.reset_transient_input_state();
        assert_eq!(state.modifiers(), 0);
        assert!(!state.altgr_lead_in());
        assert!(!state.altgr_active());
        assert_eq!(state.mask_generation(), gen_before + 1);
    }

    #[test]
    fn reconcile_modifiers_clears_stuck_altgr_when_rmenu_is_up() {
        let mut map = ModeKeymap::new();
        map.insert(normalize_scancode(0x48, 0x23, false), 0, 10, false);

        let mut state = WindowsKeyState::new(77);
        state.set_suppression_enabled(true);

        // Activate AltGr, then simulate a lost VK_RMENU key-up (e.g. UAC elevation).
        state.process_event(key_down(VK_LCONTROL, ALTGR_LEAD_IN_SCAN, false), &map);
        state.process_event(key_down(VK_RMENU, 0x38, true), &map);
        assert!(state.altgr_active());

        // While RMENU and ALT are still held, altgr_active must remain true.
        state.reconcile_modifiers_clear_only(false, false, true, false, true);
        assert!(state.altgr_active());

        // Once VK_RMENU is up, clear-only reconciliation must clear altgr_active.
        state.reconcile_modifiers_clear_only(false, false, false, false, false);
        assert!(!state.altgr_active());

        // Subsequent bindings must now match normally again.
        assert_eq!(
            state.process_event(key_down(0x48, 0x23, false), &map),
            HookDecision::Suppress {
                binding_id: 10,
                needs_mask_key: false,
                mask_generation: 0,
            }
        );
    }

    #[test]
    fn bit_index_is_collision_free_across_all_variants() {
        use std::collections::HashSet;

        assert_ne!(
            NormalizedScanCode::Extended(0xC5).bit_index(),
            NormalizedScanCode::NumLock.bit_index()
        );
        assert_ne!(
            NormalizedScanCode::Extended(0x81).bit_index(),
            NormalizedScanCode::Extended(0x01).bit_index()
        );
        assert_ne!(
            NormalizedScanCode::Base(0x56).bit_index(),
            NormalizedScanCode::IsoSection.bit_index()
        );
        assert_ne!(
            NormalizedScanCode::Extended(0x37).bit_index(),
            NormalizedScanCode::PrintScreen.bit_index()
        );

        let mut seen = HashSet::new();
        for code in 0u8..=u8::MAX {
            assert!(seen.insert(NormalizedScanCode::Base(code).bit_index()));
            assert!(seen.insert(NormalizedScanCode::Extended(code).bit_index()));
        }
        for special in [
            NormalizedScanCode::NumLock,
            NormalizedScanCode::Pause,
            NormalizedScanCode::PrintScreen,
            NormalizedScanCode::IsoSection,
        ] {
            assert!(seen.insert(special.bit_index()));
        }
        assert_eq!(seen.len(), 516);
    }

    #[test]
    fn compile_mode_keymap_maps_physical_keys_and_modifiers() {
        use aero_platform::{CompiledBinding, LogicalKey};

        let compiled_input = CompiledKeymap {
            mode: "main".to_owned(),
            bindings: vec![
                CompiledBinding {
                    id: 1,
                    raw_notation: "alt-h".to_owned(),
                    modifiers: KeyModifiers::ALT,
                    logical_key: LogicalKey("h".to_owned()),
                    ansi_physical_key: PhysicalKey::H,
                    repeatable: false,
                },
                CompiledBinding {
                    id: 2,
                    raw_notation: "alt-shift-left".to_owned(),
                    modifiers: KeyModifiers::ALT | KeyModifiers::SHIFT,
                    logical_key: LogicalKey("left".to_owned()),
                    ansi_physical_key: PhysicalKey::Left,
                    repeatable: true,
                },
                CompiledBinding {
                    id: 3,
                    raw_notation: "section".to_owned(),
                    modifiers: KeyModifiers::empty(),
                    logical_key: LogicalKey("section".to_owned()),
                    ansi_physical_key: PhysicalKey::IsoSection,
                    repeatable: false,
                },
            ],
        };

        let mode_map = compile_mode_keymap(&compiled_input);
        assert_eq!(mode_map.len(), 3);
        assert_eq!(
            mode_map.lookup(NormalizedScanCode::Base(0x23), MOD_ALT),
            Some(KeymapBinding {
                id: 1,
                repeatable: false,
            })
        );
        assert_eq!(
            mode_map.lookup(NormalizedScanCode::Extended(0x4B), MOD_ALT | MOD_SHIFT),
            Some(KeymapBinding {
                id: 2,
                repeatable: true,
            })
        );
        assert_eq!(
            mode_map.lookup(NormalizedScanCode::IsoSection, 0),
            Some(KeymapBinding {
                id: 3,
                repeatable: false,
            })
        );
    }
}
