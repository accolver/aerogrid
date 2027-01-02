//! Dual logical + ANSI-physical keymap resolution (`keysMap.swift`, `HotkeyBinding.swift`,
//! `parseKeyMapping.swift`, TDD.md §4.3).

use std::collections::BTreeMap;

use aero_cli_args::{CmdArgs, Shell};
use aero_platform::{
    CompiledBinding as PlatformCompiledBinding, CompiledKeymap, KeyModifiers, LogicalKey,
    PhysicalKey,
};
use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    /// Canonical modifier bitmask (`alt`, `ctrl`, `cmd`/`super`/`win`, `shift`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
    pub struct Modifiers: u8 {
        const ALT   = 1 << 0;
        const CTRL  = 1 << 1;
        const CMD   = 1 << 2;
        const SHIFT = 1 << 3;
    }
}

impl Modifiers {
    /// Parses a built-in modifier segment (`cmd`/`super`/`win`/`meta` map to `CMD`).
    pub fn parse_builtin(raw: &str) -> Option<Self> {
        match raw {
            "alt" => Some(Self::ALT),
            "ctrl" => Some(Self::CTRL),
            "cmd" | "super" | "win" | "meta" => Some(Self::CMD),
            "shift" => Some(Self::SHIFT),
            _ => None,
        }
    }

    /// Upstream canonical modifier string order (`keysMap.swift:255-264`: `alt-ctrl-cmd-shift`).
    pub fn to_canonical_string(self) -> String {
        let mut parts = Vec::with_capacity(4);
        if self.contains(Self::ALT) {
            parts.push("alt");
        }
        if self.contains(Self::CTRL) {
            parts.push("ctrl");
        }
        if self.contains(Self::CMD) {
            parts.push("cmd");
        }
        if self.contains(Self::SHIFT) {
            parts.push("shift");
        }
        parts.join("-")
    }
    pub const fn to_platform_modifiers(self) -> KeyModifiers {
        let mut out = KeyModifiers::empty();
        if self.contains(Self::SHIFT) {
            out = out.union(KeyModifiers::SHIFT);
        }
        if self.contains(Self::CTRL) {
            out = out.union(KeyModifiers::CTRL);
        }
        if self.contains(Self::ALT) {
            out = out.union(KeyModifiers::ALT);
        }
        if self.contains(Self::CMD) {
            out = out.union(KeyModifiers::SUPER);
        }
        out
    }
}

/// All 100 upstream `AeroSpace` key notations (`keysMap.swift:56-165`), including `SectionSign`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum KeyCode {
    SectionSign,
    Zero,
    One,
    Two,
    Three,
    Four,
    Five,
    Six,
    Seven,
    Eight,
    Nine,
    Minus,
    Equal,
    Q,
    W,
    E,
    R,
    T,
    Y,
    U,
    I,
    O,
    P,
    LeftSquareBracket,
    RightSquareBracket,
    Backslash,
    A,
    S,
    D,
    F,
    G,
    H,
    J,
    K,
    L,
    Semicolon,
    Quote,
    Z,
    X,
    C,
    V,
    B,
    N,
    M,
    Comma,
    Period,
    Slash,
    Keypad0,
    Keypad1,
    Keypad2,
    Keypad3,
    Keypad4,
    Keypad5,
    Keypad6,
    Keypad7,
    Keypad8,
    Keypad9,
    KeypadClear,
    KeypadDecimalMark,
    KeypadDivide,
    KeypadEnter,
    KeypadEqual,
    KeypadMinus,
    KeypadMultiply,
    KeypadPlus,
    PageUp,
    PageDown,
    Home,
    End,
    ForwardDelete,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    Backtick,
    Space,
    Enter,
    Esc,
    Backspace,
    Tab,
    Left,
    Down,
    Up,
    Right,
}

impl KeyCode {
    pub fn parse_qwerty(raw: &str) -> Option<Self> {
        match raw {
            "sectionSign" => Some(Self::SectionSign),
            "0" => Some(Self::Zero),
            "1" => Some(Self::One),
            "2" => Some(Self::Two),
            "3" => Some(Self::Three),
            "4" => Some(Self::Four),
            "5" => Some(Self::Five),
            "6" => Some(Self::Six),
            "7" => Some(Self::Seven),
            "8" => Some(Self::Eight),
            "9" => Some(Self::Nine),
            "minus" => Some(Self::Minus),
            "equal" => Some(Self::Equal),
            "q" => Some(Self::Q),
            "w" => Some(Self::W),
            "e" => Some(Self::E),
            "r" => Some(Self::R),
            "t" => Some(Self::T),
            "y" => Some(Self::Y),
            "u" => Some(Self::U),
            "i" => Some(Self::I),
            "o" => Some(Self::O),
            "p" => Some(Self::P),
            "leftSquareBracket" => Some(Self::LeftSquareBracket),
            "rightSquareBracket" => Some(Self::RightSquareBracket),
            "backslash" => Some(Self::Backslash),
            "a" => Some(Self::A),
            "s" => Some(Self::S),
            "d" => Some(Self::D),
            "f" => Some(Self::F),
            "g" => Some(Self::G),
            "h" => Some(Self::H),
            "j" => Some(Self::J),
            "k" => Some(Self::K),
            "l" => Some(Self::L),
            "semicolon" => Some(Self::Semicolon),
            "quote" => Some(Self::Quote),
            "z" => Some(Self::Z),
            "x" => Some(Self::X),
            "c" => Some(Self::C),
            "v" => Some(Self::V),
            "b" => Some(Self::B),
            "n" => Some(Self::N),
            "m" => Some(Self::M),
            "comma" => Some(Self::Comma),
            "period" => Some(Self::Period),
            "slash" => Some(Self::Slash),
            _ => Self::parse_special(raw),
        }
    }

    fn parse_special(raw: &str) -> Option<Self> {
        match raw {
            "keypad0" => Some(Self::Keypad0),
            "keypad1" => Some(Self::Keypad1),
            "keypad2" => Some(Self::Keypad2),
            "keypad3" => Some(Self::Keypad3),
            "keypad4" => Some(Self::Keypad4),
            "keypad5" => Some(Self::Keypad5),
            "keypad6" => Some(Self::Keypad6),
            "keypad7" => Some(Self::Keypad7),
            "keypad8" => Some(Self::Keypad8),
            "keypad9" => Some(Self::Keypad9),
            "keypadClear" => Some(Self::KeypadClear),
            "keypadDecimalMark" => Some(Self::KeypadDecimalMark),
            "keypadDivide" => Some(Self::KeypadDivide),
            "keypadEnter" => Some(Self::KeypadEnter),
            "keypadEqual" => Some(Self::KeypadEqual),
            "keypadMinus" => Some(Self::KeypadMinus),
            "keypadMultiply" => Some(Self::KeypadMultiply),
            "keypadPlus" => Some(Self::KeypadPlus),
            "pageUp" => Some(Self::PageUp),
            "pageDown" => Some(Self::PageDown),
            "home" => Some(Self::Home),
            "end" => Some(Self::End),
            "forwardDelete" => Some(Self::ForwardDelete),
            "f1" => Some(Self::F1),
            "f2" => Some(Self::F2),
            "f3" => Some(Self::F3),
            "f4" => Some(Self::F4),
            "f5" => Some(Self::F5),
            "f6" => Some(Self::F6),
            "f7" => Some(Self::F7),
            "f8" => Some(Self::F8),
            "f9" => Some(Self::F9),
            "f10" => Some(Self::F10),
            "f11" => Some(Self::F11),
            "f12" => Some(Self::F12),
            "f13" => Some(Self::F13),
            "f14" => Some(Self::F14),
            "f15" => Some(Self::F15),
            "f16" => Some(Self::F16),
            "f17" => Some(Self::F17),
            "f18" => Some(Self::F18),
            "f19" => Some(Self::F19),
            "f20" => Some(Self::F20),
            "backtick" => Some(Self::Backtick),
            "space" => Some(Self::Space),
            "enter" => Some(Self::Enter),
            "esc" => Some(Self::Esc),
            "backspace" => Some(Self::Backspace),
            "tab" => Some(Self::Tab),
            "left" => Some(Self::Left),
            "down" => Some(Self::Down),
            "up" => Some(Self::Up),
            "right" => Some(Self::Right),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SectionSign => "sectionSign",
            Self::Zero => "0",
            Self::One => "1",
            Self::Two => "2",
            Self::Three => "3",
            Self::Four => "4",
            Self::Five => "5",
            Self::Six => "6",
            Self::Seven => "7",
            Self::Eight => "8",
            Self::Nine => "9",
            Self::Minus => "minus",
            Self::Equal => "equal",
            Self::Q => "q",
            Self::W => "w",
            Self::E => "e",
            Self::R => "r",
            Self::T => "t",
            Self::Y => "y",
            Self::U => "u",
            Self::I => "i",
            Self::O => "o",
            Self::P => "p",
            Self::LeftSquareBracket => "leftSquareBracket",
            Self::RightSquareBracket => "rightSquareBracket",
            Self::Backslash => "backslash",
            Self::A => "a",
            Self::S => "s",
            Self::D => "d",
            Self::F => "f",
            Self::G => "g",
            Self::H => "h",
            Self::J => "j",
            Self::K => "k",
            Self::L => "l",
            Self::Semicolon => "semicolon",
            Self::Quote => "quote",
            Self::Z => "z",
            Self::X => "x",
            Self::C => "c",
            Self::V => "v",
            Self::B => "b",
            Self::N => "n",
            Self::M => "m",
            Self::Comma => "comma",
            Self::Period => "period",
            Self::Slash => "slash",
            _ => self.as_special_str(),
        }
    }

    const fn as_special_str(self) -> &'static str {
        match self {
            Self::Keypad0 => "keypad0",
            Self::Keypad1 => "keypad1",
            Self::Keypad2 => "keypad2",
            Self::Keypad3 => "keypad3",
            Self::Keypad4 => "keypad4",
            Self::Keypad5 => "keypad5",
            Self::Keypad6 => "keypad6",
            Self::Keypad7 => "keypad7",
            Self::Keypad8 => "keypad8",
            Self::Keypad9 => "keypad9",
            Self::KeypadClear => "keypadClear",
            Self::KeypadDecimalMark => "keypadDecimalMark",
            Self::KeypadDivide => "keypadDivide",
            Self::KeypadEnter => "keypadEnter",
            Self::KeypadEqual => "keypadEqual",
            Self::KeypadMinus => "keypadMinus",
            Self::KeypadMultiply => "keypadMultiply",
            Self::KeypadPlus => "keypadPlus",
            Self::PageUp => "pageUp",
            Self::PageDown => "pageDown",
            Self::Home => "home",
            Self::End => "end",
            Self::ForwardDelete => "forwardDelete",
            Self::F1 => "f1",
            Self::F2 => "f2",
            Self::F3 => "f3",
            Self::F4 => "f4",
            Self::F5 => "f5",
            Self::F6 => "f6",
            Self::F7 => "f7",
            Self::F8 => "f8",
            Self::F9 => "f9",
            Self::F10 => "f10",
            Self::F11 => "f11",
            Self::F12 => "f12",
            Self::F13 => "f13",
            Self::F14 => "f14",
            Self::F15 => "f15",
            Self::F16 => "f16",
            Self::F17 => "f17",
            Self::F18 => "f18",
            Self::F19 => "f19",
            Self::F20 => "f20",
            Self::Backtick => "backtick",
            Self::Space => "space",
            Self::Enter => "enter",
            Self::Esc => "esc",
            Self::Backspace => "backspace",
            Self::Tab => "tab",
            Self::Left => "left",
            Self::Down => "down",
            Self::Up => "up",
            Self::Right => "right",
            _ => "",
        }
    }
}

/// `[key-mapping] preset = 'qwerty' | 'dvorak' | 'colemak'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum KeyPreset {
    #[default]
    Qwerty,
    Dvorak,
    Colemak,
}

impl KeyPreset {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "qwerty" => Some(Self::Qwerty),
            "dvorak" => Some(Self::Dvorak),
            "colemak" => Some(Self::Colemak),
            _ => None,
        }
    }

    /// Maps a logical key notation to its ANSI physical key under this preset (`keysMap.swift:167-246`).
    pub const fn map_logical_to_physical(self, logical: KeyCode) -> KeyCode {
        match self {
            Self::Qwerty => logical,
            Self::Dvorak => map_dvorak(logical),
            Self::Colemak => map_colemak(logical),
        }
    }
}

const fn map_dvorak(k: KeyCode) -> KeyCode {
    match k {
        KeyCode::LeftSquareBracket => KeyCode::Minus,
        KeyCode::RightSquareBracket => KeyCode::Equal,
        KeyCode::Quote => KeyCode::Q,
        KeyCode::Comma => KeyCode::W,
        KeyCode::Period => KeyCode::E,
        KeyCode::P => KeyCode::R,
        KeyCode::Y => KeyCode::T,
        KeyCode::F => KeyCode::Y,
        KeyCode::G => KeyCode::U,
        KeyCode::C => KeyCode::I,
        KeyCode::R => KeyCode::O,
        KeyCode::L => KeyCode::P,
        KeyCode::Slash => KeyCode::LeftSquareBracket,
        KeyCode::Equal => KeyCode::RightSquareBracket,
        KeyCode::O => KeyCode::S,
        KeyCode::E => KeyCode::D,
        KeyCode::U => KeyCode::F,
        KeyCode::I => KeyCode::G,
        KeyCode::D => KeyCode::H,
        KeyCode::H => KeyCode::J,
        KeyCode::T => KeyCode::K,
        KeyCode::N => KeyCode::L,
        KeyCode::S => KeyCode::Semicolon,
        KeyCode::Minus => KeyCode::Quote,
        KeyCode::Semicolon => KeyCode::Z,
        KeyCode::Q => KeyCode::X,
        KeyCode::J => KeyCode::C,
        KeyCode::K => KeyCode::V,
        KeyCode::X => KeyCode::B,
        KeyCode::B => KeyCode::N,
        KeyCode::W => KeyCode::Comma,
        KeyCode::V => KeyCode::Period,
        KeyCode::Z => KeyCode::Slash,
        other => other,
    }
}

const fn map_colemak(k: KeyCode) -> KeyCode {
    match k {
        KeyCode::F => KeyCode::E,
        KeyCode::P => KeyCode::R,
        KeyCode::G => KeyCode::T,
        KeyCode::J => KeyCode::Y,
        KeyCode::L => KeyCode::U,
        KeyCode::U => KeyCode::I,
        KeyCode::Y => KeyCode::O,
        KeyCode::Semicolon => KeyCode::P,
        KeyCode::R => KeyCode::S,
        KeyCode::S => KeyCode::D,
        KeyCode::T => KeyCode::F,
        KeyCode::D => KeyCode::G,
        KeyCode::N => KeyCode::J,
        KeyCode::E => KeyCode::K,
        KeyCode::I => KeyCode::L,
        KeyCode::O => KeyCode::Semicolon,
        KeyCode::K => KeyCode::N,
        other => other,
    }
}

/// Key mapping table merged sequentially across `[os.*]` layers (TDD.md §4.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMappingConfig {
    pub preset: KeyPreset,
    pub key_notation_to_key_code: BTreeMap<String, KeyCode>,
    pub modifier_aliases: BTreeMap<String, Modifiers>,
    pub use_physical_preset: bool,
}

impl KeyMappingConfig {
    /// Resolves a modifier alias value such as `'alt'` or `'ctrl-alt-shift-super'`.
    pub fn parse_modifier_alias_value(raw: &str) -> Result<Modifiers, String> {
        if raw.is_empty() {
            return Err("modifier alias cannot be empty".to_owned());
        }
        let mut mods = Modifiers::empty();
        for seg in raw.split('-') {
            let Some(m) = Modifiers::parse_builtin(seg) else {
                return Err(format!(
                    "unknown modifier '{seg}' in modifier alias '{raw}'"
                ));
            };
            mods |= m;
        }
        Ok(mods)
    }

    /// Resolves a binding key notation (e.g. `mod-shift-h` or `esc`) into
    /// `(modifiers, logical_key, ansi_physical_key)` applying `modifier_aliases` strictly to
    /// modifier segments (`parts[..len-1]`, NEVER the key segment, TDD.md §4.3).
    pub fn resolve_binding_key(
        &self,
        raw: &str,
    ) -> Result<(Modifiers, Option<KeyCode>, KeyCode), String> {
        let parts: Vec<&str> = raw.split('-').collect();
        let Some(&key_part) = parts.last() else {
            return Err(format!("Can't parse the key in '{raw}' binding"));
        };
        if key_part.is_empty() {
            return Err(format!("Can't parse the key in '{raw}' binding"));
        }

        let mut modifiers = Modifiers::empty();
        for &mod_part in &parts[..parts.len().saturating_sub(1)] {
            if let Some(&aliased) = self.modifier_aliases.get(mod_part) {
                modifiers |= aliased;
            } else if let Some(builtin) = Modifiers::parse_builtin(mod_part) {
                modifiers |= builtin;
            } else {
                return Err(format!("Can't parse modifiers in '{raw}' binding"));
            }
        }

        let logical_key = KeyCode::parse_qwerty(key_part);
        let physical_key = if let Some(&custom) = self.key_notation_to_key_code.get(key_part) {
            custom
        } else if let Some(base) = logical_key {
            self.preset.map_logical_to_physical(base)
        } else {
            return Err(format!("Can't parse the key in '{raw}' binding"));
        };

        Ok((modifiers, logical_key, physical_key))
    }
}

/// Formats canonical binding key ID (`alt-ctrl-cmd-shift-<key>`, `HotkeyBinding.swift:69-71`).
pub fn format_canonical_key_id(modifiers: Modifiers, key: KeyCode) -> String {
    if modifiers.is_empty() {
        key.as_str().to_owned()
    } else {
        format!("{}-{}", modifiers.to_canonical_string(), key.as_str())
    }
}

/// Compiled binding holding BOTH `logical_key` (Linux XKB) and `ansi_physical_key` (macOS/Windows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledBinding {
    pub modifiers: Modifiers,
    pub logical_key: Option<KeyCode>,
    pub ansi_physical_key: KeyCode,
    pub description_with_key_code: String,
    pub description_with_key_notation: String,
    /// Canonical upstream `Shell<Command>.shellOfCommandsDescription` rendered by `aerogrid config`.
    #[serde(default)]
    pub commands_description: String,
    pub commands: Shell<CmdArgs>,
}

/// Compiled mode table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeConfig {
    pub bindings: BTreeMap<String, CompiledBinding>,
}

/// Converts a [`KeyCode`] to its strongly-typed [`PhysicalKey`] in `aero-platform`.
impl KeyCode {
    pub const fn to_physical_key(self) -> PhysicalKey {
        match self {
            Self::SectionSign => PhysicalKey::IsoSection,
            Self::Zero => PhysicalKey::Digit0,
            Self::One => PhysicalKey::Digit1,
            Self::Two => PhysicalKey::Digit2,
            Self::Three => PhysicalKey::Digit3,
            Self::Four => PhysicalKey::Digit4,
            Self::Five => PhysicalKey::Digit5,
            Self::Six => PhysicalKey::Digit6,
            Self::Seven => PhysicalKey::Digit7,
            Self::Eight => PhysicalKey::Digit8,
            Self::Nine => PhysicalKey::Digit9,
            Self::Minus => PhysicalKey::Minus,
            Self::Equal => PhysicalKey::Equal,
            Self::Q => PhysicalKey::Q,
            Self::W => PhysicalKey::W,
            Self::E => PhysicalKey::E,
            Self::R => PhysicalKey::R,
            Self::T => PhysicalKey::T,
            Self::Y => PhysicalKey::Y,
            Self::U => PhysicalKey::U,
            Self::I => PhysicalKey::I,
            Self::O => PhysicalKey::O,
            Self::P => PhysicalKey::P,
            Self::LeftSquareBracket => PhysicalKey::LeftSquareBracket,
            Self::RightSquareBracket => PhysicalKey::RightSquareBracket,
            Self::Backslash => PhysicalKey::Backslash,
            Self::A => PhysicalKey::A,
            Self::S => PhysicalKey::S,
            Self::D => PhysicalKey::D,
            Self::F => PhysicalKey::F,
            Self::G => PhysicalKey::G,
            Self::H => PhysicalKey::H,
            Self::J => PhysicalKey::J,
            Self::K => PhysicalKey::K,
            Self::L => PhysicalKey::L,
            Self::Semicolon => PhysicalKey::Semicolon,
            Self::Quote => PhysicalKey::Quote,
            Self::Z => PhysicalKey::Z,
            Self::X => PhysicalKey::X,
            Self::C => PhysicalKey::C,
            Self::V => PhysicalKey::V,
            Self::B => PhysicalKey::B,
            Self::N => PhysicalKey::N,
            Self::M => PhysicalKey::M,
            Self::Comma => PhysicalKey::Comma,
            Self::Period => PhysicalKey::Period,
            Self::Slash => PhysicalKey::Slash,
            _ => self.to_special_physical_key(),
        }
    }

    const fn to_special_physical_key(self) -> PhysicalKey {
        match self {
            Self::Keypad0 => PhysicalKey::Keypad0,
            Self::Keypad1 => PhysicalKey::Keypad1,
            Self::Keypad2 => PhysicalKey::Keypad2,
            Self::Keypad3 => PhysicalKey::Keypad3,
            Self::Keypad4 => PhysicalKey::Keypad4,
            Self::Keypad5 => PhysicalKey::Keypad5,
            Self::Keypad6 => PhysicalKey::Keypad6,
            Self::Keypad7 => PhysicalKey::Keypad7,
            Self::Keypad8 => PhysicalKey::Keypad8,
            Self::Keypad9 => PhysicalKey::Keypad9,
            Self::KeypadClear => PhysicalKey::KeypadClear,
            Self::KeypadDecimalMark => PhysicalKey::KeypadDecimalMark,
            Self::KeypadDivide => PhysicalKey::KeypadDivide,
            Self::KeypadEnter => PhysicalKey::KeypadEnter,
            Self::KeypadEqual => PhysicalKey::KeypadEqual,
            Self::KeypadMinus => PhysicalKey::KeypadMinus,
            Self::KeypadMultiply => PhysicalKey::KeypadMultiply,
            Self::KeypadPlus => PhysicalKey::KeypadPlus,
            Self::PageUp => PhysicalKey::PageUp,
            Self::PageDown => PhysicalKey::PageDown,
            Self::Home => PhysicalKey::Home,
            Self::End => PhysicalKey::End,
            Self::ForwardDelete => PhysicalKey::ForwardDelete,
            Self::F1 => PhysicalKey::F1,
            Self::F2 => PhysicalKey::F2,
            Self::F3 => PhysicalKey::F3,
            Self::F4 => PhysicalKey::F4,
            Self::F5 => PhysicalKey::F5,
            Self::F6 => PhysicalKey::F6,
            Self::F7 => PhysicalKey::F7,
            Self::F8 => PhysicalKey::F8,
            Self::F9 => PhysicalKey::F9,
            Self::F10 => PhysicalKey::F10,
            Self::F11 => PhysicalKey::F11,
            Self::F12 => PhysicalKey::F12,
            Self::F13 => PhysicalKey::F13,
            Self::F14 => PhysicalKey::F14,
            Self::F15 => PhysicalKey::F15,
            Self::F16 => PhysicalKey::F16,
            Self::F17 => PhysicalKey::F17,
            Self::F18 => PhysicalKey::F18,
            Self::F19 => PhysicalKey::F19,
            Self::F20 => PhysicalKey::F20,
            Self::Backtick => PhysicalKey::Backtick,
            Self::Space => PhysicalKey::Space,
            Self::Enter => PhysicalKey::Enter,
            Self::Esc => PhysicalKey::Esc,
            Self::Backspace => PhysicalKey::Backspace,
            Self::Tab => PhysicalKey::Tab,
            Self::Left => PhysicalKey::Left,
            Self::Down => PhysicalKey::Down,
            Self::Up => PhysicalKey::Up,
            Self::Right => PhysicalKey::Right,
            _ => PhysicalKey::IsoSection,
        }
    }
}

/// Only a single relative resize or gap step can safely be generated by a held shortcut.
#[must_use]
pub const fn is_relative_resize(shell: &Shell<CmdArgs>) -> bool {
    use aero_cli_args::ResizeUnitsArg::{Add, Subtract};
    matches!(
        shell,
        Shell::Cmd(
            CmdArgs::Resize {
                units: Add(1..) | Subtract(1..),
                ..
            } | CmdArgs::Gaps {
                units: Add(1..) | Subtract(1..),
                ..
            }
        )
    )
}

/// Exports a compiled `ModeConfig` into `aero_platform::CompiledKeymap` for backend consumption.
pub fn export_platform_keymap(mode: &str, config: &ModeConfig) -> CompiledKeymap {
    export_profile_keymap(mode, config, false)
}

pub(crate) fn export_profile_keymap(
    mode: &str,
    config: &ModeConfig,
    restrict_repeat: bool,
) -> CompiledKeymap {
    let mut bindings = Vec::with_capacity(config.bindings.len());
    for (idx, binding) in config.bindings.values().enumerate() {
        let id = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let logical_key = LogicalKey(
            binding
                .logical_key
                .unwrap_or(binding.ansi_physical_key)
                .as_str()
                .to_owned(),
        );
        bindings.push(PlatformCompiledBinding {
            id,
            raw_notation: binding.description_with_key_notation.clone(),
            modifiers: binding.modifiers.to_platform_modifiers(),
            logical_key,
            ansi_physical_key: binding.ansi_physical_key.to_physical_key(),
            repeatable: !restrict_repeat || is_relative_resize(&binding.commands),
        });
    }
    CompiledKeymap {
        mode: mode.to_owned(),
        bindings,
    }
}

pub fn is_valid_key_notation(raw: &str) -> bool {
    !raw.is_empty() && !raw.contains('-') && !raw.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_cli_args::{GapsTargetArg, ResizeUnitsArg};

    #[test]
    fn relative_gaps_are_repeatable_and_absolute_or_zero_are_not() {
        let add = Shell::Cmd(CmdArgs::Gaps {
            target: GapsTargetArg::Inner,
            units: ResizeUnitsArg::Add(5),
        });
        let sub = Shell::Cmd(CmdArgs::Gaps {
            target: GapsTargetArg::InnerHorizontal,
            units: ResizeUnitsArg::Subtract(5),
        });
        let set = Shell::Cmd(CmdArgs::Gaps {
            target: GapsTargetArg::Inner,
            units: ResizeUnitsArg::Set(10),
        });
        let zero = Shell::Cmd(CmdArgs::Gaps {
            target: GapsTargetArg::Inner,
            units: ResizeUnitsArg::Add(0),
        });
        let all_add = Shell::Cmd(CmdArgs::Gaps {
            target: GapsTargetArg::All,
            units: ResizeUnitsArg::Add(5),
        });
        let outer_sub = Shell::Cmd(CmdArgs::Gaps {
            target: GapsTargetArg::Outer,
            units: ResizeUnitsArg::Subtract(5),
        });
        assert!(is_relative_resize(&add));
        assert!(is_relative_resize(&sub));
        assert!(is_relative_resize(&all_add));
        assert!(is_relative_resize(&outer_sub));
        assert!(!is_relative_resize(&set));
        assert!(!is_relative_resize(&zero));

        let mut bindings = BTreeMap::new();
        for (name, shell) in [
            ("ctrl-alt-shift-equal", add),
            ("ctrl-alt-shift-minus", sub),
            ("ctrl-alt-shift-0", set),
        ] {
            bindings.insert(
                name.to_owned(),
                CompiledBinding {
                    description_with_key_notation: name.to_owned(),
                    description_with_key_code: name.to_owned(),
                    commands_description: String::new(),
                    modifiers: Modifiers::CTRL | Modifiers::ALT | Modifiers::SHIFT,
                    ansi_physical_key: KeyCode::Equal,
                    logical_key: None,
                    commands: shell,
                },
            );
        }
        let exported = export_profile_keymap("main", &ModeConfig { bindings }, true);
        let mac_repeat = |raw: &str| {
            exported
                .bindings
                .iter()
                .find(|b| b.raw_notation == raw)
                .map(|b| b.repeatable)
        };
        assert_eq!(mac_repeat("ctrl-alt-shift-equal"), Some(true));
        assert_eq!(mac_repeat("ctrl-alt-shift-minus"), Some(true));
        assert_eq!(mac_repeat("ctrl-alt-shift-0"), Some(false));
    }
}
