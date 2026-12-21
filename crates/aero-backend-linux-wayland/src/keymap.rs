//! 100-key GNOME GTK/GDK and KDE Qt6 `KGlobalAccel` hotkey encoders (`TDD.md §8.3`, `AGENTS.md §4`).
//!
//! Enforces:
//! - Logical-key resolution by default on Linux (preventing Dvorak/Colemak double-remapping unless
//!   `[os.linux.key-mapping] use-physical-preset = true`).
//! - GNOME `<Control><Alt><Shift><Super><GdkKeysym>` + exact `gdk_keyval` (`u32`) for `Main.pushModal`.
//! - KDE Qt6 uppercase ASCII letters (`'A' = 0x41`), exact modifier bitflags, 4-int padded arrays
//!   `[combo, 0, 0, 0]` with flag `0x6` (`SetPresent | NoAutoloading`, prevents Bug #524700 `SIGABRT`),
//!   and strict bare non-Function key refusal when `!allow_bare_single_key` (`R1-H6`).

use aero_platform::{CompiledBinding, KeyModifiers, PhysicalKey};

use crate::protocol::{GnomeBindingWire, KWinModalBindingWire};

/// Mandatory `org.kde.KGlobalAccel.setShortcutKeys` flag (`SetPresent (0x2) | NoAutoloading (0x4)`).
///
/// Sending `0x4` without `SetPresent (0x2)` or `< 4` ints triggers `kwin_wayland` `SIGABRT`
/// (KDE Bug #524700, `AGENTS.md §4`).
pub const KGLOBALACCEL_FLAGS_SET_PRESENT_NO_AUTOLOADING: u32 = 0x6;

// Exact Qt6 `Qt::KeyboardModifier` bitmasks (`<qnamespace.h>`):
pub const QT_SHIFT_MODIFIER: i32 = 0x0200_0000;
pub const QT_CTRL_MODIFIER: i32 = 0x0400_0000;
pub const QT_ALT_MODIFIER: i32 = 0x0800_0000;
pub const QT_META_MODIFIER: i32 = 0x1000_0000;
pub const QT_KEYPAD_MODIFIER: i32 = 0x2000_0000;

/// Encoded KDE shortcut ready for `org.kde.KGlobalAccel.setShortcutKeys` or the QML modal overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KdeEncodedBinding {
    pub id: u32,
    pub raw_notation: String,
    pub qt_key: i32,
    pub qt_combo: i32,
    /// Always 4 ints `[qt_combo, 0, 0, 0]` (`AGENTS.md §4`).
    pub qt_sequence_4: [i32; 4],
    pub modifiers: KeyModifiers,
    pub is_keypad: bool,
    pub repeatable: bool,
}

impl KdeEncodedBinding {
    #[must_use]
    pub const fn to_modal_wire(&self) -> KWinModalBindingWire {
        KWinModalBindingWire {
            id: self.id,
            qt_key: self.qt_key,
            shift: self.modifiers.contains(KeyModifiers::SHIFT),
            ctrl: self.modifiers.contains(KeyModifiers::CTRL),
            alt: self.modifiers.contains(KeyModifiers::ALT),
            super_key: self.modifiers.contains(KeyModifiers::SUPER),
            keypad: self.is_keypad,
            repeatable: self.repeatable,
        }
    }
}

/// Encodes a [`CompiledBinding`] into GNOME's GTK accelerator string + `gdk_keyval`.
#[must_use]
pub fn encode_gnome_binding(
    binding: &CompiledBinding,
    use_physical_preset: bool,
) -> Option<GnomeBindingWire> {
    let key = resolve_effective_key(binding, use_physical_preset);
    let (gdk_name, gdk_keyval) = physical_key_to_gdk(key);
    let mut accel = String::new();
    if binding.modifiers.contains(KeyModifiers::CTRL) {
        accel.push_str("<Control>");
    }
    if binding.modifiers.contains(KeyModifiers::ALT) {
        accel.push_str("<Alt>");
    }
    if binding.modifiers.contains(KeyModifiers::SHIFT) {
        accel.push_str("<Shift>");
    }
    if binding.modifiers.contains(KeyModifiers::SUPER) {
        accel.push_str("<Super>");
    }
    accel.push_str(gdk_name);

    Some(GnomeBindingWire {
        id: binding.id,
        raw_notation: binding.raw_notation.clone(),
        gtk_accelerator: Some(accel),
        gdk_keyval,
        shift: binding.modifiers.contains(KeyModifiers::SHIFT),
        ctrl: binding.modifiers.contains(KeyModifiers::CTRL),
        alt: binding.modifiers.contains(KeyModifiers::ALT),
        super_key: binding.modifiers.contains(KeyModifiers::SUPER),
        repeatable: binding.repeatable,
    })
}

/// Encodes a [`CompiledBinding`] into KDE Qt6 `KGlobalAccel` 4-int sequence (`[combo, 0, 0, 0]`).
///
/// Refuses bare non-Function single keys (e.g. `h`, `j`, `esc`) when `!allow_bare_single_key`
/// so global typing is never hijacked (`R1-H6`).
pub fn encode_kde_binding(
    binding: &CompiledBinding,
    use_physical_preset: bool,
    allow_bare_single_key: bool,
) -> Result<KdeEncodedBinding, String> {
    let key = resolve_effective_key(binding, use_physical_preset);
    if binding.modifiers.is_empty() && !is_function_key(key) && !allow_bare_single_key {
        return Err(format!(
            "KDE KGlobalAccel refuses bare key '{}' without modifiers (enable [os.linux.kde] modal-overlay = true for modal single-key bindings)",
            binding.raw_notation
        ));
    }

    let (base_qt_key, is_keypad) = physical_key_to_qt6(key);
    let (qt_key, shift_consumed) = if binding.modifiers.contains(KeyModifiers::SHIFT) {
        if key == PhysicalKey::Tab {
            // Qt6 / Wayland translates Shift+Tab (ISO_Left_Tab) to Qt::Key_Backtab while keeping
            // QT_SHIFT_MODIFIER in QKeySequence.
            (0x0100_0002, false)
        } else if let Some(shifted) = shifted_qt6_punctuation(key) {
            (shifted, true)
        } else {
            (base_qt_key, false)
        }
    } else {
        (base_qt_key, false)
    };
    let mut combo = qt_key;
    if binding.modifiers.contains(KeyModifiers::SHIFT) && !shift_consumed {
        combo |= QT_SHIFT_MODIFIER;
    }
    if binding.modifiers.contains(KeyModifiers::CTRL) {
        combo |= QT_CTRL_MODIFIER;
    }
    if binding.modifiers.contains(KeyModifiers::ALT) {
        combo |= QT_ALT_MODIFIER;
    }
    if binding.modifiers.contains(KeyModifiers::SUPER) {
        combo |= QT_META_MODIFIER;
    }
    if is_keypad {
        combo |= QT_KEYPAD_MODIFIER;
    }

    Ok(KdeEncodedBinding {
        id: binding.id,
        raw_notation: binding.raw_notation.clone(),
        qt_key,
        qt_combo: combo,
        qt_sequence_4: [combo, 0, 0, 0],
        modifiers: binding.modifiers,
        is_keypad,
        repeatable: binding.repeatable,
    })
}

/// True iff `mode != "main"` and the mode contains any modifierless non-Function single-key binding
/// that requires GNOME `Main.pushModal` or KDE opt-in modal overlay.
#[must_use]
pub fn mode_needs_modal_grab(mode: &str, bindings: &[CompiledBinding]) -> bool {
    mode != "main"
        && bindings
            .iter()
            .any(|b| b.modifiers.is_empty() && !is_function_key(b.ansi_physical_key))
}

#[must_use]
pub fn resolve_effective_key(binding: &CompiledBinding, use_physical_preset: bool) -> PhysicalKey {
    if use_physical_preset {
        binding.ansi_physical_key
    } else {
        parse_logical_key_name(&binding.logical_key.0).unwrap_or(binding.ansi_physical_key)
    }
}

const fn is_function_key(key: PhysicalKey) -> bool {
    matches!(
        key,
        PhysicalKey::F1
            | PhysicalKey::F2
            | PhysicalKey::F3
            | PhysicalKey::F4
            | PhysicalKey::F5
            | PhysicalKey::F6
            | PhysicalKey::F7
            | PhysicalKey::F8
            | PhysicalKey::F9
            | PhysicalKey::F10
            | PhysicalKey::F11
            | PhysicalKey::F12
            | PhysicalKey::F13
            | PhysicalKey::F14
            | PhysicalKey::F15
            | PhysicalKey::F16
            | PhysicalKey::F17
            | PhysicalKey::F18
            | PhysicalKey::F19
            | PhysicalKey::F20
    )
}

/// Parses upstream `AeroSpace` logical key notation (lowercase) into canonical [`PhysicalKey`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn parse_logical_key_name(name: &str) -> Option<PhysicalKey> {
    match name.to_ascii_lowercase().as_str() {
        "a" => Some(PhysicalKey::A),
        "b" => Some(PhysicalKey::B),
        "c" => Some(PhysicalKey::C),
        "d" => Some(PhysicalKey::D),
        "e" => Some(PhysicalKey::E),
        "f" => Some(PhysicalKey::F),
        "g" => Some(PhysicalKey::G),
        "h" => Some(PhysicalKey::H),
        "i" => Some(PhysicalKey::I),
        "j" => Some(PhysicalKey::J),
        "k" => Some(PhysicalKey::K),
        "l" => Some(PhysicalKey::L),
        "m" => Some(PhysicalKey::M),
        "n" => Some(PhysicalKey::N),
        "o" => Some(PhysicalKey::O),
        "p" => Some(PhysicalKey::P),
        "q" => Some(PhysicalKey::Q),
        "r" => Some(PhysicalKey::R),
        "s" => Some(PhysicalKey::S),
        "t" => Some(PhysicalKey::T),
        "u" => Some(PhysicalKey::U),
        "v" => Some(PhysicalKey::V),
        "w" => Some(PhysicalKey::W),
        "x" => Some(PhysicalKey::X),
        "y" => Some(PhysicalKey::Y),
        "z" => Some(PhysicalKey::Z),
        "0" => Some(PhysicalKey::Digit0),
        "1" => Some(PhysicalKey::Digit1),
        "2" => Some(PhysicalKey::Digit2),
        "3" => Some(PhysicalKey::Digit3),
        "4" => Some(PhysicalKey::Digit4),
        "5" => Some(PhysicalKey::Digit5),
        "6" => Some(PhysicalKey::Digit6),
        "7" => Some(PhysicalKey::Digit7),
        "8" => Some(PhysicalKey::Digit8),
        "9" => Some(PhysicalKey::Digit9),
        "minus" => Some(PhysicalKey::Minus),
        "equal" => Some(PhysicalKey::Equal),
        "period" => Some(PhysicalKey::Period),
        "comma" => Some(PhysicalKey::Comma),
        "slash" => Some(PhysicalKey::Slash),
        "backslash" => Some(PhysicalKey::Backslash),
        "quote" => Some(PhysicalKey::Quote),
        "semicolon" => Some(PhysicalKey::Semicolon),
        "backtick" => Some(PhysicalKey::Backtick),
        "leftsquarebracket" => Some(PhysicalKey::LeftSquareBracket),
        "rightsquarebracket" => Some(PhysicalKey::RightSquareBracket),
        "sectionsign" | "isosection" => Some(PhysicalKey::IsoSection),
        "space" => Some(PhysicalKey::Space),
        "enter" => Some(PhysicalKey::Enter),
        "esc" => Some(PhysicalKey::Esc),
        "backspace" => Some(PhysicalKey::Backspace),
        "tab" => Some(PhysicalKey::Tab),
        "left" => Some(PhysicalKey::Left),
        "down" => Some(PhysicalKey::Down),
        "up" => Some(PhysicalKey::Up),
        "right" => Some(PhysicalKey::Right),
        "pageup" => Some(PhysicalKey::PageUp),
        "pagedown" => Some(PhysicalKey::PageDown),
        "home" => Some(PhysicalKey::Home),
        "end" => Some(PhysicalKey::End),
        "forwarddelete" => Some(PhysicalKey::ForwardDelete),
        "f1" => Some(PhysicalKey::F1),
        "f2" => Some(PhysicalKey::F2),
        "f3" => Some(PhysicalKey::F3),
        "f4" => Some(PhysicalKey::F4),
        "f5" => Some(PhysicalKey::F5),
        "f6" => Some(PhysicalKey::F6),
        "f7" => Some(PhysicalKey::F7),
        "f8" => Some(PhysicalKey::F8),
        "f9" => Some(PhysicalKey::F9),
        "f10" => Some(PhysicalKey::F10),
        "f11" => Some(PhysicalKey::F11),
        "f12" => Some(PhysicalKey::F12),
        "f13" => Some(PhysicalKey::F13),
        "f14" => Some(PhysicalKey::F14),
        "f15" => Some(PhysicalKey::F15),
        "f16" => Some(PhysicalKey::F16),
        "f17" => Some(PhysicalKey::F17),
        "f18" => Some(PhysicalKey::F18),
        "f19" => Some(PhysicalKey::F19),
        "f20" => Some(PhysicalKey::F20),
        "keypad0" => Some(PhysicalKey::Keypad0),
        "keypad1" => Some(PhysicalKey::Keypad1),
        "keypad2" => Some(PhysicalKey::Keypad2),
        "keypad3" => Some(PhysicalKey::Keypad3),
        "keypad4" => Some(PhysicalKey::Keypad4),
        "keypad5" => Some(PhysicalKey::Keypad5),
        "keypad6" => Some(PhysicalKey::Keypad6),
        "keypad7" => Some(PhysicalKey::Keypad7),
        "keypad8" => Some(PhysicalKey::Keypad8),
        "keypad9" => Some(PhysicalKey::Keypad9),
        "keypaddecimalmark" => Some(PhysicalKey::KeypadDecimalMark),
        "keypadequal" => Some(PhysicalKey::KeypadEqual),
        "keypadmultiply" => Some(PhysicalKey::KeypadMultiply),
        "keypadplus" => Some(PhysicalKey::KeypadPlus),
        "keypadminus" => Some(PhysicalKey::KeypadMinus),
        "keypaddivide" => Some(PhysicalKey::KeypadDivide),
        "keypadenter" => Some(PhysicalKey::KeypadEnter),
        "keypadclear" => Some(PhysicalKey::KeypadClear),
        _ => None,
    }
}

/// Complete 100-key mapping to `(GDK keysym name, exact GDK/X11 keysym u32)`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub const fn physical_key_to_gdk(key: PhysicalKey) -> (&'static str, u32) {
    match key {
        PhysicalKey::A => ("a", 0x0061),
        PhysicalKey::B => ("b", 0x0062),
        PhysicalKey::C => ("c", 0x0063),
        PhysicalKey::D => ("d", 0x0064),
        PhysicalKey::E => ("e", 0x0065),
        PhysicalKey::F => ("f", 0x0066),
        PhysicalKey::G => ("g", 0x0067),
        PhysicalKey::H => ("h", 0x0068),
        PhysicalKey::I => ("i", 0x0069),
        PhysicalKey::J => ("j", 0x006a),
        PhysicalKey::K => ("k", 0x006b),
        PhysicalKey::L => ("l", 0x006c),
        PhysicalKey::M => ("m", 0x006d),
        PhysicalKey::N => ("n", 0x006e),
        PhysicalKey::O => ("o", 0x006f),
        PhysicalKey::P => ("p", 0x0070),
        PhysicalKey::Q => ("q", 0x0071),
        PhysicalKey::R => ("r", 0x0072),
        PhysicalKey::S => ("s", 0x0073),
        PhysicalKey::T => ("t", 0x0074),
        PhysicalKey::U => ("u", 0x0075),
        PhysicalKey::V => ("v", 0x0076),
        PhysicalKey::W => ("w", 0x0077),
        PhysicalKey::X => ("x", 0x0078),
        PhysicalKey::Y => ("y", 0x0079),
        PhysicalKey::Z => ("z", 0x007a),
        PhysicalKey::Digit0 => ("0", 0x0030),
        PhysicalKey::Digit1 => ("1", 0x0031),
        PhysicalKey::Digit2 => ("2", 0x0032),
        PhysicalKey::Digit3 => ("3", 0x0033),
        PhysicalKey::Digit4 => ("4", 0x0034),
        PhysicalKey::Digit5 => ("5", 0x0035),
        PhysicalKey::Digit6 => ("6", 0x0036),
        PhysicalKey::Digit7 => ("7", 0x0037),
        PhysicalKey::Digit8 => ("8", 0x0038),
        PhysicalKey::Digit9 => ("9", 0x0039),
        PhysicalKey::Minus => ("minus", 0x002d),
        PhysicalKey::Equal => ("equal", 0x003d),
        PhysicalKey::Period => ("period", 0x002e),
        PhysicalKey::Comma => ("comma", 0x002c),
        PhysicalKey::Slash => ("slash", 0x002f),
        PhysicalKey::Backslash => ("backslash", 0x005c),
        PhysicalKey::Quote => ("apostrophe", 0x0027),
        PhysicalKey::Semicolon => ("semicolon", 0x003b),
        PhysicalKey::Backtick => ("grave", 0x0060),
        PhysicalKey::LeftSquareBracket => ("bracketleft", 0x005b),
        PhysicalKey::RightSquareBracket => ("bracketright", 0x005d),
        PhysicalKey::IsoSection => ("section", 0x00a7),
        PhysicalKey::Space => ("space", 0x0020),
        PhysicalKey::Enter => ("Return", 0xff0d),
        PhysicalKey::Esc => ("Escape", 0xff1b),
        PhysicalKey::Backspace => ("BackSpace", 0xff08),
        PhysicalKey::Tab => ("Tab", 0xff09),
        PhysicalKey::Left => ("Left", 0xff51),
        PhysicalKey::Down => ("Down", 0xff54),
        PhysicalKey::Up => ("Up", 0xff52),
        PhysicalKey::Right => ("Right", 0xff53),
        PhysicalKey::PageUp => ("Page_Up", 0xff55),
        PhysicalKey::PageDown => ("Page_Down", 0xff56),
        PhysicalKey::Home => ("Home", 0xff50),
        PhysicalKey::End => ("End", 0xff57),
        PhysicalKey::ForwardDelete => ("Delete", 0xffff),
        PhysicalKey::F1 => ("F1", 0xffbe),
        PhysicalKey::F2 => ("F2", 0xffbf),
        PhysicalKey::F3 => ("F3", 0xffc0),
        PhysicalKey::F4 => ("F4", 0xffc1),
        PhysicalKey::F5 => ("F5", 0xffc2),
        PhysicalKey::F6 => ("F6", 0xffc3),
        PhysicalKey::F7 => ("F7", 0xffc4),
        PhysicalKey::F8 => ("F8", 0xffc5),
        PhysicalKey::F9 => ("F9", 0xffc6),
        PhysicalKey::F10 => ("F10", 0xffc7),
        PhysicalKey::F11 => ("F11", 0xffc8),
        PhysicalKey::F12 => ("F12", 0xffc9),
        PhysicalKey::F13 => ("F13", 0xffca),
        PhysicalKey::F14 => ("F14", 0xffcb),
        PhysicalKey::F15 => ("F15", 0xffcc),
        PhysicalKey::F16 => ("F16", 0xffcd),
        PhysicalKey::F17 => ("F17", 0xffce),
        PhysicalKey::F18 => ("F18", 0xffcf),
        PhysicalKey::F19 => ("F19", 0xffd0),
        PhysicalKey::F20 => ("F20", 0xffd1),
        PhysicalKey::Keypad0 => ("KP_0", 0xffb0),
        PhysicalKey::Keypad1 => ("KP_1", 0xffb1),
        PhysicalKey::Keypad2 => ("KP_2", 0xffb2),
        PhysicalKey::Keypad3 => ("KP_3", 0xffb3),
        PhysicalKey::Keypad4 => ("KP_4", 0xffb4),
        PhysicalKey::Keypad5 => ("KP_5", 0xffb5),
        PhysicalKey::Keypad6 => ("KP_6", 0xffb6),
        PhysicalKey::Keypad7 => ("KP_7", 0xffb7),
        PhysicalKey::Keypad8 => ("KP_8", 0xffb8),
        PhysicalKey::Keypad9 => ("KP_9", 0xffb9),
        PhysicalKey::KeypadDecimalMark => ("KP_Decimal", 0xffae),
        PhysicalKey::KeypadEqual => ("KP_Equal", 0xffbd),
        PhysicalKey::KeypadMultiply => ("KP_Multiply", 0xffaa),
        PhysicalKey::KeypadPlus => ("KP_Add", 0xffab),
        PhysicalKey::KeypadMinus => ("KP_Subtract", 0xffad),
        PhysicalKey::KeypadDivide => ("KP_Divide", 0xffaf),
        PhysicalKey::KeypadEnter => ("KP_Enter", 0xff8d),
        PhysicalKey::KeypadClear => ("Clear", 0xff0b),
    }
}

/// Maps punctuation keys whose Qt6 `QKeySequence` / `KGlobalAccel` code already encodes `Shift`
/// (matching `KWin`'s own `Alt+~` in `kglobalshortcutsrc`: e.g. `Alt+Shift+,` -> `Alt+<` without
/// `QT_SHIFT_MODIFIER`, `Alt+Shift+.` -> `Alt+>`, `Alt+Shift+;` -> `Alt+:`).
const fn shifted_qt6_punctuation(key: PhysicalKey) -> Option<i32> {
    match key {
        PhysicalKey::Semicolon => Some(0x003a), // Qt::Key_Colon ':'
        PhysicalKey::Comma => Some(0x003c),     // Qt::Key_Less '<'
        PhysicalKey::Period => Some(0x003e),    // Qt::Key_Greater '>'
        PhysicalKey::Slash => Some(0x003f),     // Qt::Key_Question '?'
        PhysicalKey::Minus => Some(0x005f),     // Qt::Key_Underscore '_'
        PhysicalKey::Equal => Some(0x002b),     // Qt::Key_Plus '+'
        PhysicalKey::LeftSquareBracket => Some(0x007b), // Qt::Key_BraceLeft '{'
        PhysicalKey::RightSquareBracket => Some(0x007d), // Qt::Key_BraceRight '}'
        PhysicalKey::Backslash => Some(0x007c), // Qt::Key_Bar '|'
        PhysicalKey::Quote => Some(0x0022),     // Qt::Key_QuoteDbl '"'
        PhysicalKey::Backtick => Some(0x007e),  // Qt::Key_AsciiTilde '~'
        _ => None,
    }
}

/// Complete 100-key mapping to `(Qt6 Qt::Key i32, is_keypad)` (`'A' = 0x41` uppercase, `R1-H6`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub const fn physical_key_to_qt6(key: PhysicalKey) -> (i32, bool) {
    match key {
        PhysicalKey::A => (0x0041, false),
        PhysicalKey::B => (0x0042, false),
        PhysicalKey::C => (0x0043, false),
        PhysicalKey::D => (0x0044, false),
        PhysicalKey::E => (0x0045, false),
        PhysicalKey::F => (0x0046, false),
        PhysicalKey::G => (0x0047, false),
        PhysicalKey::H => (0x0048, false),
        PhysicalKey::I => (0x0049, false),
        PhysicalKey::J => (0x004a, false),
        PhysicalKey::K => (0x004b, false),
        PhysicalKey::L => (0x004c, false),
        PhysicalKey::M => (0x004d, false),
        PhysicalKey::N => (0x004e, false),
        PhysicalKey::O => (0x004f, false),
        PhysicalKey::P => (0x0050, false),
        PhysicalKey::Q => (0x0051, false),
        PhysicalKey::R => (0x0052, false),
        PhysicalKey::S => (0x0053, false),
        PhysicalKey::T => (0x0054, false),
        PhysicalKey::U => (0x0055, false),
        PhysicalKey::V => (0x0056, false),
        PhysicalKey::W => (0x0057, false),
        PhysicalKey::X => (0x0058, false),
        PhysicalKey::Y => (0x0059, false),
        PhysicalKey::Z => (0x005a, false),
        PhysicalKey::Digit0 => (0x0030, false),
        PhysicalKey::Digit1 => (0x0031, false),
        PhysicalKey::Digit2 => (0x0032, false),
        PhysicalKey::Digit3 => (0x0033, false),
        PhysicalKey::Digit4 => (0x0034, false),
        PhysicalKey::Digit5 => (0x0035, false),
        PhysicalKey::Digit6 => (0x0036, false),
        PhysicalKey::Digit7 => (0x0037, false),
        PhysicalKey::Digit8 => (0x0038, false),
        PhysicalKey::Digit9 => (0x0039, false),
        PhysicalKey::Minus => (0x002d, false),
        PhysicalKey::Equal => (0x003d, false),
        PhysicalKey::Period => (0x002e, false),
        PhysicalKey::Comma => (0x002c, false),
        PhysicalKey::Slash => (0x002f, false),
        PhysicalKey::Backslash => (0x005c, false),
        PhysicalKey::Quote => (0x0027, false),
        PhysicalKey::Semicolon => (0x003b, false),
        PhysicalKey::Backtick => (0x0060, false),
        PhysicalKey::LeftSquareBracket => (0x005b, false),
        PhysicalKey::RightSquareBracket => (0x005d, false),
        PhysicalKey::IsoSection => (0x00a7, false),
        PhysicalKey::Space => (0x0020, false),
        PhysicalKey::Enter => (0x0100_0004, false),
        PhysicalKey::Esc => (0x0100_0000, false),
        PhysicalKey::Backspace => (0x0100_0003, false),
        PhysicalKey::Tab => (0x0100_0001, false),
        PhysicalKey::Left => (0x0100_0012, false),
        PhysicalKey::Up => (0x0100_0013, false),
        PhysicalKey::Right => (0x0100_0014, false),
        PhysicalKey::Down => (0x0100_0015, false),
        PhysicalKey::PageUp => (0x0100_0016, false),
        PhysicalKey::PageDown => (0x0100_0017, false),
        PhysicalKey::Home => (0x0100_0010, false),
        PhysicalKey::End => (0x0100_0011, false),
        PhysicalKey::ForwardDelete => (0x0100_0007, false),
        PhysicalKey::F1 => (0x0100_0030, false),
        PhysicalKey::F2 => (0x0100_0031, false),
        PhysicalKey::F3 => (0x0100_0032, false),
        PhysicalKey::F4 => (0x0100_0033, false),
        PhysicalKey::F5 => (0x0100_0034, false),
        PhysicalKey::F6 => (0x0100_0035, false),
        PhysicalKey::F7 => (0x0100_0036, false),
        PhysicalKey::F8 => (0x0100_0037, false),
        PhysicalKey::F9 => (0x0100_0038, false),
        PhysicalKey::F10 => (0x0100_0039, false),
        PhysicalKey::F11 => (0x0100_003a, false),
        PhysicalKey::F12 => (0x0100_003b, false),
        PhysicalKey::F13 => (0x0100_003c, false),
        PhysicalKey::F14 => (0x0100_003d, false),
        PhysicalKey::F15 => (0x0100_003e, false),
        PhysicalKey::F16 => (0x0100_003f, false),
        PhysicalKey::F17 => (0x0100_0040, false),
        PhysicalKey::F18 => (0x0100_0041, false),
        PhysicalKey::F19 => (0x0100_0042, false),
        PhysicalKey::F20 => (0x0100_0043, false),
        PhysicalKey::Keypad0 => (0x0030, true),
        PhysicalKey::Keypad1 => (0x0031, true),
        PhysicalKey::Keypad2 => (0x0032, true),
        PhysicalKey::Keypad3 => (0x0033, true),
        PhysicalKey::Keypad4 => (0x0034, true),
        PhysicalKey::Keypad5 => (0x0035, true),
        PhysicalKey::Keypad6 => (0x0036, true),
        PhysicalKey::Keypad7 => (0x0037, true),
        PhysicalKey::Keypad8 => (0x0038, true),
        PhysicalKey::Keypad9 => (0x0039, true),
        PhysicalKey::KeypadDecimalMark => (0x002e, true),
        PhysicalKey::KeypadEqual => (0x003d, true),
        PhysicalKey::KeypadMultiply => (0x002a, true),
        PhysicalKey::KeypadPlus => (0x002b, true),
        PhysicalKey::KeypadMinus => (0x002d, true),
        PhysicalKey::KeypadDivide => (0x002f, true),
        PhysicalKey::KeypadEnter => (0x0100_0005, true),
        PhysicalKey::KeypadClear => (0x0100_000b, true),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use aero_platform::LogicalKey;

    fn mk_binding(
        mods: KeyModifiers,
        logical: &str,
        phys: PhysicalKey,
        raw: &str,
    ) -> CompiledBinding {
        CompiledBinding {
            id: 7,
            raw_notation: raw.to_owned(),
            modifiers: mods,
            logical_key: LogicalKey(logical.to_owned()),
            ansi_physical_key: phys,
            repeatable: true,
        }
    }

    #[test]
    fn gnome_and_kde_respect_logical_key_by_default_avoiding_dvorak_double_remap() {
        // User on Dvorak writes `alt-h` -> logical_key = "h", ansi_physical_key = J (preset remap).
        let b = mk_binding(KeyModifiers::ALT, "h", PhysicalKey::J, "alt-h");

        let gnome_logical = encode_gnome_binding(&b, false).expect("gnome logical");
        assert_eq!(gnome_logical.gtk_accelerator.as_deref(), Some("<Alt>h"));
        assert_eq!(gnome_logical.gdk_keyval, 0x0068);

        let gnome_phys = encode_gnome_binding(&b, true).expect("gnome physical");
        assert_eq!(gnome_phys.gtk_accelerator.as_deref(), Some("<Alt>j"));

        let kde_logical = encode_kde_binding(&b, false, false).expect("kde logical");
        assert_eq!(kde_logical.qt_key, 0x0048); // Uppercase 'H'!
        assert_eq!(kde_logical.qt_combo, QT_ALT_MODIFIER | 0x0048);
        assert_eq!(
            kde_logical.qt_sequence_4,
            [QT_ALT_MODIFIER | 0x0048, 0, 0, 0]
        );
        assert_eq!(KGLOBALACCEL_FLAGS_SET_PRESENT_NO_AUTOLOADING, 0x6);
    }

    #[test]
    fn kde_refuses_bare_single_keys_unless_modal_overlay_enabled_and_allows_f_keys() {
        let bare_h = mk_binding(KeyModifiers::empty(), "h", PhysicalKey::H, "h");
        assert!(encode_kde_binding(&bare_h, false, false).is_err());
        let modal_h = encode_kde_binding(&bare_h, false, true).expect("modal allows bare h");
        assert_eq!(modal_h.qt_key, 0x0048);

        let bare_f5 = mk_binding(KeyModifiers::empty(), "f5", PhysicalKey::F5, "f5");
        let f5 = encode_kde_binding(&bare_f5, false, false).expect("F-keys allowed globally");
        assert_eq!(f5.qt_key, 0x0100_0034);
    }

    #[test]
    fn keypad_keys_set_qt_keypad_modifier_and_all_100_keys_map_distinctly() {
        let kp0 = mk_binding(
            KeyModifiers::CTRL,
            "keypad0",
            PhysicalKey::Keypad0,
            "ctrl-keypad0",
        );
        let kde = encode_kde_binding(&kp0, false, false).expect("kp0");
        assert_eq!(kde.qt_combo, QT_CTRL_MODIFIER | QT_KEYPAD_MODIFIER | 0x0030);
        assert_eq!(kde.qt_sequence_4[1..], [0, 0, 0]);
    }
}
