//! Pure-Rust X11 XKB Group-0 keymap decoder, `xkeysym` translator, dynamic lock-mask discovery,
//! and passive `XGrabKey` manager (`TDD.md §8.1–§8.2`, `AGENTS.md §4`).
//!
//! Zero `libxkbcommon`, zero `libxcb`, zero `dlopen`: queries the live X server keymap directly
//! via `xkb::get_map(KEY_SYMS | KEY_TYPES)` (with `xproto::get_keyboard_mapping` fallback) so
//! live `setxkbmap`, `xkbcomp`, and `xmodmap` edits work verbatim and Dvorak/Colemak users sharing
//! macOS dotfiles are never double-remapped.

use std::collections::{BTreeMap, HashMap};

use aero_platform::{CompiledBinding, CompiledKeymap, KeyModifiers, LogicalKey, PhysicalKey};
use smallvec::SmallVec;
use x11rb::connection::Connection;
use x11rb::protocol::xkb::{self, ConnectionExt as XkbExt, ID, MapPart, PerClientFlag};
use x11rb::protocol::xproto::{
    ConnectionExt as XprotoExt, Grab, GrabMode, Keycode, ModMask, Window,
};
use xkeysym::Keysym;

/// Dynamically discovered X11 modifier bitmasks for the live server keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct X11ModifierMasks {
    pub shift: u16,
    pub caps_lock: u16,
    pub ctrl: u16,
    pub alt: u16,
    pub super_mod: u16,
    pub level3_mod: u16,
    pub num_lock: u16,
    pub scroll_lock: u16,
}

impl Default for X11ModifierMasks {
    fn default() -> Self {
        Self {
            shift: u16::from(ModMask::SHIFT),
            caps_lock: u16::from(ModMask::LOCK),
            ctrl: u16::from(ModMask::CONTROL),
            alt: u16::from(ModMask::M1),
            super_mod: u16::from(ModMask::M4),
            level3_mod: 0,
            num_lock: u16::from(ModMask::M2),
            scroll_lock: 0,
        }
    }
}

impl X11ModifierMasks {
    /// Converts canonical cross-platform [`KeyModifiers`] to X11 modifier bits.
    #[must_use]
    pub const fn to_x11_mask(self, mods: KeyModifiers) -> u16 {
        let mut mask = 0u16;
        if mods.contains(KeyModifiers::SHIFT) {
            mask |= self.shift;
        }
        if mods.contains(KeyModifiers::CTRL) {
            mask |= self.ctrl;
        }
        if mods.contains(KeyModifiers::ALT) {
            mask |= self.alt;
        }
        if mods.contains(KeyModifiers::SUPER) {
            mask |= self.super_mod;
        }
        mask
    }

    /// Returns all unique lock-mask permutations (`CapsLock`, `NumLock`, `ScrollLock`) that must
    /// be grabbed alongside each passive `XGrabKey`.
    #[must_use]
    pub fn lock_permutations(self) -> SmallVec<[u16; 8]> {
        let mut perms: SmallVec<[u16; 8]> = SmallVec::new();
        perms.push(0);
        for lock_bit in [self.caps_lock, self.num_lock, self.scroll_lock] {
            if lock_bit == 0 {
                continue;
            }
            let existing = perms.len();
            for i in 0..existing {
                let combined = perms[i] | lock_bit;
                if !perms.contains(&combined) {
                    perms.push(combined);
                }
            }
        }
        perms
    }

    /// Strips lock bits and mouse button bits from an X11 `KeyPress.state` mask so hotkey lookup
    /// matches only the 4 logical modifier keys (`Shift`, `Ctrl`, `Alt`, `Super`) plus Level-3
    /// shift (`ISO_Level3_Shift`, e.g., `Mod5` on European layouts).
    #[must_use]
    pub const fn normalize_event_state(self, state: u16) -> u16 {
        let relevant = self.shift | self.ctrl | self.alt | self.super_mod | self.level3_mod;
        state & relevant
    }
}

/// Decoded Group-0 X11 server keymap + live modifier masks.
#[derive(Debug, Clone, Default)]
pub struct X11Keymap {
    /// `keycode -> Vec<(keysym, extra_non_lock_mods)>` decoded from XKB `KEY_SYMS` + `KEY_TYPES`.
    group0_entries: BTreeMap<Keycode, Vec<(u32, u16)>>,
    pub modifiers: X11ModifierMasks,
}

impl X11Keymap {
    /// Loads the live X server keymap using `xkb::get_map(KEY_SYMS | KEY_TYPES)` first, falling
    /// back to core `xproto::get_keyboard_mapping` when XKB is unavailable.
    pub fn load_live<C: Connection>(conn: &C) -> Self {
        if let Some((raw_syms, key_types, kt_indices)) = load_xkb_raw_map(conn) {
            let modifiers = discover_modifier_masks(conn, &raw_syms);
            let group0_entries =
                build_entries_from_xkb(&raw_syms, &key_types, &kt_indices, modifiers);
            return Self {
                group0_entries,
                modifiers,
            };
        }
        let raw_syms = load_core_keyboard_mapping(conn).unwrap_or_default();
        let modifiers = discover_modifier_masks(conn, &raw_syms);
        let group0_entries = raw_syms
            .into_iter()
            .map(|(kc, syms)| {
                let entries = syms
                    .into_iter()
                    .enumerate()
                    .take(2)
                    .map(|(lvl, sym)| (sym, if lvl == 0 { 0 } else { modifiers.shift }))
                    .collect();
                (kc, entries)
            })
            .collect();
        Self {
            group0_entries,
            modifiers,
        }
    }

    /// Resolves all Group-0 `(keycode, extra_mods)` pairs matching `keysym`.
    ///
    /// Prefers zero-extra-mod matches (Level 0 or `NumLock`-only keypad Level 1); only falls back
    /// to shifted / Level-3 keycodes when no unshifted keycode produces `keysym` (`M1`).
    #[must_use]
    pub fn keycodes_for_keysym(&self, keysym: u32) -> Vec<(Keycode, u16)> {
        if keysym == 0 {
            return Vec::new();
        }
        let mut exact = Vec::new();
        let mut modified = Vec::new();
        for (&keycode, entries) in &self.group0_entries {
            if let Some(&(_, extra)) = entries.iter().find(|&&(s, _)| s == keysym) {
                if extra == 0 {
                    exact.push((keycode, 0));
                } else {
                    modified.push((keycode, extra));
                }
            }
        }
        if !exact.is_empty() {
            return exact;
        }
        if let Some(min_bits) = modified.iter().map(|&(_, m)| m.count_ones()).min() {
            modified.retain(|&(_, m)| m.count_ones() == min_bits);
        }
        modified
    }
}

/// Active grabbed-hotkey dispatch table mapping `(keycode, normalized_mods)` -> `(binding_id, repeatable)`.
#[derive(Debug, Clone, Default)]
pub struct ActiveX11Grabs {
    lookup: HashMap<(Keycode, u16), (u32, bool)>,
    pub modifiers: X11ModifierMasks,
}

impl ActiveX11Grabs {
    /// Ungrabs all previous passive key grabs on `root` and installs `keymap` using `live_keymap`.
    ///
    /// Resolves bindings from `CompiledBinding.logical_key` by default (`use_physical_preset == false`)
    /// to eliminate Dvorak/Colemak double-remapping (`AGENTS.md §4`, `TDD.md §8.1`), and verifies
    /// async `XGrabKey` cookies against a single sync barrier so `BadAccess` conflicts surface in
    /// `warnings` (`M1`).
    pub fn apply<C: Connection>(
        conn: &C,
        root: Window,
        live_keymap: &X11Keymap,
        keymap: &CompiledKeymap,
        use_physical_preset: bool,
    ) -> (Self, Vec<String>) {
        let _ = conn.ungrab_key(Grab::ANY, root, ModMask::ANY);
        let mut lookup: HashMap<(Keycode, u16), (u32, bool, bool)> = HashMap::new();
        let mut warnings = Vec::new();
        let lock_perms = live_keymap.modifiers.lock_permutations();
        let mut grab_cookies = Vec::new();

        for binding in &keymap.bindings {
            let Some(keysym) = binding_to_keysym(binding, use_physical_preset) else {
                warnings.push(format!(
                    "Unmapped X11 keysym for binding '{}' (logical='{}')",
                    binding.raw_notation, binding.logical_key.0
                ));
                continue;
            };
            let keycodes = live_keymap.keycodes_for_keysym(keysym.raw());
            if keycodes.is_empty() {
                warnings.push(format!(
                    "No X11 keycode in active Group-0 keymap for '{}' (keysym=0x{:x})",
                    binding.raw_notation,
                    keysym.raw()
                ));
                continue;
            }
            let base_mods = live_keymap.modifiers.to_x11_mask(binding.modifiers);
            for (keycode, extra_mods) in keycodes {
                let effective_mods = base_mods | extra_mods;
                let is_exact = extra_mods == 0;
                if let Some(&(_, _, prev_exact)) = lookup.get(&(keycode, effective_mods))
                    && prev_exact
                    && !is_exact
                {
                    warnings.push(format!(
                            "Skipping fallback grab for '{}' (collides with explicit binding on keycode {keycode})",
                            binding.raw_notation
                        ));
                    continue;
                }
                for &lock_mask in &lock_perms {
                    let grab_mods = ModMask::from(effective_mods | lock_mask);
                    match conn.grab_key(
                        false,
                        root,
                        grab_mods,
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    ) {
                        Ok(cookie) => {
                            if lock_mask == 0 {
                                grab_cookies.push((binding.raw_notation.as_str(), cookie));
                            }
                        }
                        Err(err) => {
                            warnings.push(format!(
                                "XGrabKey send failed for '{}': {err}",
                                binding.raw_notation
                            ));
                        }
                    }
                }
                lookup.insert(
                    (keycode, effective_mods),
                    (binding.id, binding.repeatable, is_exact),
                );
            }
        }
        let _ = conn.flush();
        // Single X11 sync barrier so every `.check()` below resolves instantaneously from memory
        // and reports genuine `BadAccess` hotkey conflicts (`M1`).
        let _ = conn.get_input_focus().ok().and_then(|c| c.reply().ok());
        for (notation, cookie) in grab_cookies {
            if let Err(err) = cookie.check() {
                warnings.push(format!(
                    "XGrabKey conflict for '{notation}' (another client may hold this shortcut): {err}"
                ));
            }
        }

        let flat_lookup = lookup
            .into_iter()
            .map(|(k, (id, rep, _))| (k, (id, rep)))
            .collect();
        (
            Self {
                lookup: flat_lookup,
                modifiers: live_keymap.modifiers,
            },
            warnings,
        )
    }

    /// Looks up a triggered binding from a raw X11 `KeyPress` `(detail, state)`.
    #[must_use]
    pub fn resolve_keypress(&self, keycode: Keycode, state: u16) -> Option<(u32, bool)> {
        let norm = self.modifiers.normalize_event_state(state);
        self.lookup.get(&(keycode, norm)).copied()
    }
}

/// Initializes XKB extension, enables `DETECTABLE_AUTO_REPEAT` (`M1`), and subscribes to live
/// keymap-change events on `conn`.
pub fn enable_xkb_events<C: Connection>(conn: &C) -> bool {
    let Ok(cookie) = conn.xkb_use_extension(1, 0) else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    if !reply.supported {
        return false;
    }
    let _ = conn.xkb_per_client_flags(
        u16::from(ID::USE_CORE_KBD),
        PerClientFlag::DETECTABLE_AUTO_REPEAT,
        PerClientFlag::DETECTABLE_AUTO_REPEAT,
        xkb::BoolCtrl::default(),
        xkb::BoolCtrl::default(),
        xkb::BoolCtrl::default(),
    );
    let affect = xkb::EventType::NEW_KEYBOARD_NOTIFY | xkb::EventType::MAP_NOTIFY;
    let map_parts = MapPart::KEY_SYMS | MapPart::KEY_TYPES | MapPart::MODIFIER_MAP;
    let details = xkb::SelectEventsAux::new();
    let _ = conn.xkb_select_events(
        u16::from(ID::USE_CORE_KBD),
        xkb::EventType::default(),
        affect,
        map_parts,
        map_parts,
        &details,
    );
    true
}

type RawXkbMap = (
    BTreeMap<Keycode, Vec<u32>>,
    Vec<xkb::KeyType>,
    BTreeMap<Keycode, u8>,
);

fn load_xkb_raw_map<C: Connection>(conn: &C) -> Option<RawXkbMap> {
    let ext = conn.xkb_use_extension(1, 0).ok()?.reply().ok()?;
    if !ext.supported {
        return None;
    }
    let reply = conn
        .xkb_get_map(
            u16::from(ID::USE_CORE_KBD),
            MapPart::KEY_SYMS | MapPart::KEY_TYPES,
            MapPart::default(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            xkb::VMod::default(),
            0,
            0,
            0,
            0,
            0,
            0,
        )
        .ok()?
        .reply()
        .ok()?;
    let syms_rtrn = reply.map.syms_rtrn?;
    let types_rtrn = reply.map.types_rtrn.unwrap_or_default();
    let mut raw_syms = BTreeMap::new();
    let mut kt_indices = BTreeMap::new();
    for (idx, map) in syms_rtrn.iter().enumerate() {
        let Ok(offset) = u8::try_from(idx) else {
            break;
        };
        let Some(keycode) = reply.first_key_sym.checked_add(offset) else {
            break;
        };
        let width = usize::from(map.width).max(1);
        let g0_len = width.min(map.syms.len());
        if g0_len > 0 {
            raw_syms.insert(keycode, map.syms[..g0_len].to_vec());
            kt_indices.insert(keycode, map.kt_index[0]);
        }
    }
    if raw_syms.is_empty() {
        return None;
    }
    Some((raw_syms, types_rtrn, kt_indices))
}

fn build_entries_from_xkb(
    raw_syms: &BTreeMap<Keycode, Vec<u32>>,
    key_types: &[xkb::KeyType],
    kt_indices: &BTreeMap<Keycode, u8>,
    modifiers: X11ModifierMasks,
) -> BTreeMap<Keycode, Vec<(u32, u16)>> {
    let mut out = BTreeMap::new();
    for (&kc, syms) in raw_syms {
        let kt = kt_indices
            .get(&kc)
            .and_then(|&idx| key_types.get(usize::from(idx)));
        let mut entries = Vec::with_capacity(syms.len());
        for (lvl, &sym) in syms.iter().enumerate() {
            if sym == 0 {
                continue;
            }
            if let Some(extra_mods) = resolve_level_extra_mods(kt, lvl, modifiers) {
                entries.push((sym, extra_mods));
            }
        }
        out.insert(kc, entries);
    }
    out
}

fn resolve_level_extra_mods(
    key_type: Option<&xkb::KeyType>,
    level: usize,
    modifiers: X11ModifierMasks,
) -> Option<u16> {
    if level == 0 {
        return Some(0);
    }
    let lock_mask = modifiers.caps_lock | modifiers.num_lock | modifiers.scroll_lock;
    if let Some(kt) = key_type {
        let mut best: Option<u16> = None;
        for entry in &kt.map {
            if !entry.active || usize::from(entry.level) != level {
                continue;
            }
            let non_lock = u16::from(entry.mods_mask) & !lock_mask;
            best = match best {
                None => Some(non_lock),
                Some(prev) if non_lock.count_ones() < prev.count_ones() => Some(non_lock),
                Some(prev) => Some(prev),
            };
        }
        if best.is_some() {
            return best;
        }
    }
    if level == 1 {
        Some(modifiers.shift)
    } else {
        None
    }
}

fn load_core_keyboard_mapping<C: Connection>(conn: &C) -> Option<BTreeMap<Keycode, Vec<u32>>> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    if max_kc < min_kc {
        return None;
    }
    let count_u16 = u16::from(max_kc) - u16::from(min_kc) + 1;
    let count = u8::try_from(count_u16.min(255)).ok()?;
    let reply = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()?
        .reply()
        .ok()?;
    let per_kc = usize::from(reply.keysyms_per_keycode);
    if per_kc == 0 {
        return None;
    }
    let mut out = BTreeMap::new();
    for (i, chunk) in reply.keysyms.chunks(per_kc).enumerate() {
        let Ok(offset) = u8::try_from(i) else {
            break;
        };
        let Some(keycode) = min_kc.checked_add(offset) else {
            break;
        };
        out.insert(keycode, chunk.to_vec());
    }
    Some(out)
}

fn discover_modifier_masks<C: Connection>(
    conn: &C,
    group0_syms: &BTreeMap<Keycode, Vec<u32>>,
) -> X11ModifierMasks {
    let mut masks = X11ModifierMasks::default();
    let Ok(cookie) = conn.get_modifier_mapping() else {
        return masks;
    };
    let Ok(reply) = cookie.reply() else {
        return masks;
    };
    let per_mod = usize::from(reply.keycodes_per_modifier());
    if per_mod == 0 {
        return masks;
    }

    let mod_bits: [u16; 8] = [
        u16::from(ModMask::SHIFT),
        u16::from(ModMask::LOCK),
        u16::from(ModMask::CONTROL),
        u16::from(ModMask::M1),
        u16::from(ModMask::M2),
        u16::from(ModMask::M3),
        u16::from(ModMask::M4),
        u16::from(ModMask::M5),
    ];

    let mut found_alt = None;
    let mut found_super = None;
    let mut found_level3 = None;
    let mut found_num_lock = None;
    let mut found_scroll_lock = None;

    for (mod_idx, &bit) in mod_bits.iter().enumerate() {
        let start = mod_idx * per_mod;
        let end = (start + per_mod).min(reply.keycodes.len());
        for &kc in &reply.keycodes[start..end] {
            if kc == 0 {
                continue;
            }
            let Some(syms) = group0_syms.get(&kc) else {
                continue;
            };
            for &raw_sym in syms {
                match raw_sym {
                    xkeysym::key::Alt_L | xkeysym::key::Alt_R => {
                        found_alt.get_or_insert(bit);
                    }
                    xkeysym::key::Super_L | xkeysym::key::Super_R => {
                        found_super.get_or_insert(bit);
                    }
                    xkeysym::key::ISO_Level3_Shift => {
                        found_level3.get_or_insert(bit);
                    }
                    xkeysym::key::Num_Lock => {
                        found_num_lock.get_or_insert(bit);
                    }
                    xkeysym::key::Scroll_Lock => {
                        found_scroll_lock.get_or_insert(bit);
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(alt) = found_alt {
        masks.alt = alt;
    }
    if let Some(sup) = found_super {
        masks.super_mod = sup;
    }
    masks.level3_mod = found_level3.unwrap_or(0);
    masks.num_lock = found_num_lock.unwrap_or(0);
    masks.scroll_lock = found_scroll_lock.unwrap_or(0);
    masks
}

/// Converts a [`CompiledBinding`] to an X11 [`Keysym`], choosing `logical_key` (default) or
/// `ansi_physical_key` (`use_physical_preset == true`).
#[must_use]
pub fn binding_to_keysym(binding: &CompiledBinding, use_physical_preset: bool) -> Option<Keysym> {
    if use_physical_preset {
        physical_key_to_keysym(binding.ansi_physical_key)
    } else {
        logical_key_to_keysym(&binding.logical_key)
            .or_else(|| physical_key_to_keysym(binding.ansi_physical_key))
    }
}

/// Maps an `AeroSpace` logical key notation string to its X11 [`Keysym`].
#[must_use]
pub fn logical_key_to_keysym(key: &LogicalKey) -> Option<Keysym> {
    use xkeysym::key as k;

    let s = key.0.as_str();
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if b.is_ascii_alphabetic() {
            return Some(Keysym::new(u32::from(b.to_ascii_lowercase())));
        }
        if b.is_ascii_digit() {
            return Some(Keysym::new(u32::from(b)));
        }
    }
    let sym = match s {
        "minus" => k::minus,
        "equal" => k::equal,
        "period" => k::period,
        "comma" => k::comma,
        "slash" => k::slash,
        "backslash" => k::backslash,
        "quote" => k::apostrophe,
        "semicolon" => k::semicolon,
        "backtick" => k::grave,
        "leftSquareBracket" => k::bracketleft,
        "rightSquareBracket" => k::bracketright,
        "section" | "isoSection" => k::section,
        "space" => k::space,
        "enter" => k::Return,
        "esc" => k::Escape,
        "backspace" => k::BackSpace,
        "tab" => k::Tab,
        "left" => k::Left,
        "down" => k::Down,
        "up" => k::Up,
        "right" => k::Right,
        "pageUp" => k::Page_Up,
        "pageDown" => k::Page_Down,
        "home" => k::Home,
        "end" => k::End,
        "forwardDelete" => k::Delete,
        "f1" => k::F1,
        "f2" => k::F2,
        "f3" => k::F3,
        "f4" => k::F4,
        "f5" => k::F5,
        "f6" => k::F6,
        "f7" => k::F7,
        "f8" => k::F8,
        "f9" => k::F9,
        "f10" => k::F10,
        "f11" => k::F11,
        "f12" => k::F12,
        "f13" => k::F13,
        "f14" => k::F14,
        "f15" => k::F15,
        "f16" => k::F16,
        "f17" => k::F17,
        "f18" => k::F18,
        "f19" => k::F19,
        "f20" => k::F20,
        "keypad0" => k::KP_0,
        "keypad1" => k::KP_1,
        "keypad2" => k::KP_2,
        "keypad3" => k::KP_3,
        "keypad4" => k::KP_4,
        "keypad5" => k::KP_5,
        "keypad6" => k::KP_6,
        "keypad7" => k::KP_7,
        "keypad8" => k::KP_8,
        "keypad9" => k::KP_9,
        "keypadClear" => k::Clear,
        "keypadDecimalMark" => k::KP_Decimal,
        "keypadDivide" => k::KP_Divide,
        "keypadEnter" => k::KP_Enter,
        "keypadEqual" => k::KP_Equal,
        "keypadMinus" => k::KP_Subtract,
        "keypadMultiply" => k::KP_Multiply,
        "keypadPlus" => k::KP_Add,
        _ => return None,
    };
    Some(Keysym::new(sym))
}

/// Maps a [`PhysicalKey`] directly to its US-ANSI X11 [`Keysym`].
#[must_use]
pub fn physical_key_to_keysym(key: PhysicalKey) -> Option<Keysym> {
    logical_key_to_keysym(&LogicalKey(physical_key_notation(key).to_owned()))
}

#[allow(clippy::too_many_lines)]
const fn physical_key_notation(key: PhysicalKey) -> &'static str {
    match key {
        PhysicalKey::A => "a",
        PhysicalKey::B => "b",
        PhysicalKey::C => "c",
        PhysicalKey::D => "d",
        PhysicalKey::E => "e",
        PhysicalKey::F => "f",
        PhysicalKey::G => "g",
        PhysicalKey::H => "h",
        PhysicalKey::I => "i",
        PhysicalKey::J => "j",
        PhysicalKey::K => "k",
        PhysicalKey::L => "l",
        PhysicalKey::M => "m",
        PhysicalKey::N => "n",
        PhysicalKey::O => "o",
        PhysicalKey::P => "p",
        PhysicalKey::Q => "q",
        PhysicalKey::R => "r",
        PhysicalKey::S => "s",
        PhysicalKey::T => "t",
        PhysicalKey::U => "u",
        PhysicalKey::V => "v",
        PhysicalKey::W => "w",
        PhysicalKey::X => "x",
        PhysicalKey::Y => "y",
        PhysicalKey::Z => "z",
        PhysicalKey::Digit0 => "0",
        PhysicalKey::Digit1 => "1",
        PhysicalKey::Digit2 => "2",
        PhysicalKey::Digit3 => "3",
        PhysicalKey::Digit4 => "4",
        PhysicalKey::Digit5 => "5",
        PhysicalKey::Digit6 => "6",
        PhysicalKey::Digit7 => "7",
        PhysicalKey::Digit8 => "8",
        PhysicalKey::Digit9 => "9",
        PhysicalKey::Minus => "minus",
        PhysicalKey::Equal => "equal",
        PhysicalKey::Period => "period",
        PhysicalKey::Comma => "comma",
        PhysicalKey::Slash => "slash",
        PhysicalKey::Backslash => "backslash",
        PhysicalKey::Quote => "quote",
        PhysicalKey::Semicolon => "semicolon",
        PhysicalKey::Backtick => "backtick",
        PhysicalKey::LeftSquareBracket => "leftSquareBracket",
        PhysicalKey::RightSquareBracket => "rightSquareBracket",
        PhysicalKey::IsoSection => "section",
        PhysicalKey::Space => "space",
        PhysicalKey::Enter => "enter",
        PhysicalKey::Esc => "esc",
        PhysicalKey::Backspace => "backspace",
        PhysicalKey::Tab => "tab",
        PhysicalKey::Left => "left",
        PhysicalKey::Down => "down",
        PhysicalKey::Up => "up",
        PhysicalKey::Right => "right",
        PhysicalKey::PageUp => "pageUp",
        PhysicalKey::PageDown => "pageDown",
        PhysicalKey::Home => "home",
        PhysicalKey::End => "end",
        PhysicalKey::ForwardDelete => "forwardDelete",
        PhysicalKey::F1 => "f1",
        PhysicalKey::F2 => "f2",
        PhysicalKey::F3 => "f3",
        PhysicalKey::F4 => "f4",
        PhysicalKey::F5 => "f5",
        PhysicalKey::F6 => "f6",
        PhysicalKey::F7 => "f7",
        PhysicalKey::F8 => "f8",
        PhysicalKey::F9 => "f9",
        PhysicalKey::F10 => "f10",
        PhysicalKey::F11 => "f11",
        PhysicalKey::F12 => "f12",
        PhysicalKey::F13 => "f13",
        PhysicalKey::F14 => "f14",
        PhysicalKey::F15 => "f15",
        PhysicalKey::F16 => "f16",
        PhysicalKey::F17 => "f17",
        PhysicalKey::F18 => "f18",
        PhysicalKey::F19 => "f19",
        PhysicalKey::F20 => "f20",
        PhysicalKey::Keypad0 => "keypad0",
        PhysicalKey::Keypad1 => "keypad1",
        PhysicalKey::Keypad2 => "keypad2",
        PhysicalKey::Keypad3 => "keypad3",
        PhysicalKey::Keypad4 => "keypad4",
        PhysicalKey::Keypad5 => "keypad5",
        PhysicalKey::Keypad6 => "keypad6",
        PhysicalKey::Keypad7 => "keypad7",
        PhysicalKey::Keypad8 => "keypad8",
        PhysicalKey::Keypad9 => "keypad9",
        PhysicalKey::KeypadClear => "keypadClear",
        PhysicalKey::KeypadDecimalMark => "keypadDecimalMark",
        PhysicalKey::KeypadDivide => "keypadDivide",
        PhysicalKey::KeypadEnter => "keypadEnter",
        PhysicalKey::KeypadEqual => "keypadEqual",
        PhysicalKey::KeypadMinus => "keypadMinus",
        PhysicalKey::KeypadMultiply => "keypadMultiply",
        PhysicalKey::KeypadPlus => "keypadPlus",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_vs_physical_keysym_avoids_dvorak_double_remap() {
        // Under `[key-mapping] preset = 'dvorak'`, `alt-h` has logical_key = "h" and
        // ansi_physical_key = J (QWERTY J key produces Dvorak 'h').
        let binding = CompiledBinding {
            id: 1,
            raw_notation: "alt-h".to_owned(),
            modifiers: KeyModifiers::ALT,
            logical_key: LogicalKey("h".to_owned()),
            ansi_physical_key: PhysicalKey::J,
            repeatable: false,
        };
        assert_eq!(
            binding_to_keysym(&binding, false),
            Some(Keysym::new(xkeysym::key::h))
        );
        assert_eq!(
            binding_to_keysym(&binding, true),
            Some(Keysym::new(xkeysym::key::j))
        );
    }

    #[test]
    fn lock_permutations_cover_all_eight_subsets_and_normalize_strips_locks() {
        let masks = X11ModifierMasks {
            scroll_lock: u16::from(ModMask::M5),
            ..X11ModifierMasks::default()
        };
        let perms = masks.lock_permutations();
        assert_eq!(perms.len(), 8);
        let state = masks.alt | masks.caps_lock | masks.num_lock | masks.scroll_lock | 0x0100;
        assert_eq!(masks.normalize_event_state(state), masks.alt);
    }

    #[test]
    fn xkb_keypad_and_level3_key_types_resolve_exact_extra_mods() {
        let masks = X11ModifierMasks {
            level3_mod: u16::from(ModMask::M5),
            ..X11ModifierMasks::default()
        };
        let keypad_type = xkb::KeyType {
            mods_mask: ModMask::SHIFT | ModMask::M2,
            mods_mods: ModMask::SHIFT | ModMask::M2,
            mods_vmods: xkb::VMod::default(),
            num_levels: 2,
            has_preserve: false,
            map: vec![
                xkb::KTMapEntry {
                    active: true,
                    mods_mask: ModMask::SHIFT,
                    level: 1,
                    mods_mods: ModMask::SHIFT,
                    mods_vmods: xkb::VMod::default(),
                },
                xkb::KTMapEntry {
                    active: true,
                    mods_mask: ModMask::M2, // NumLock
                    level: 1,
                    mods_mods: ModMask::M2,
                    mods_vmods: xkb::VMod::default(),
                },
            ],
            preserve: Vec::new(),
        };
        let four_level_type = xkb::KeyType {
            mods_mask: ModMask::SHIFT | ModMask::M5,
            mods_mods: ModMask::SHIFT | ModMask::M5,
            mods_vmods: xkb::VMod::default(),
            num_levels: 4,
            has_preserve: false,
            map: vec![
                xkb::KTMapEntry {
                    active: true,
                    mods_mask: ModMask::SHIFT,
                    level: 1,
                    mods_mods: ModMask::SHIFT,
                    mods_vmods: xkb::VMod::default(),
                },
                xkb::KTMapEntry {
                    active: true,
                    mods_mask: ModMask::M5,
                    level: 2,
                    mods_mods: ModMask::M5,
                    mods_vmods: xkb::VMod::default(),
                },
            ],
            preserve: Vec::new(),
        };
        let mut raw_syms = BTreeMap::new();
        raw_syms.insert(90, vec![xkeysym::key::KP_Insert, xkeysym::key::KP_0]);
        raw_syms.insert(
            17,
            vec![
                xkeysym::key::_8,
                xkeysym::key::parenleft,
                xkeysym::key::bracketleft,
            ],
        );
        let mut kt_indices = BTreeMap::new();
        kt_indices.insert(90, 0);
        kt_indices.insert(17, 1);

        let entries = build_entries_from_xkb(
            &raw_syms,
            &[keypad_type, four_level_type],
            &kt_indices,
            masks,
        );
        let km = X11Keymap {
            group0_entries: entries,
            modifiers: masks,
        };
        // Keypad 0 uses NumLock-gated Level 1 -> extra_mods MUST be 0 (not Shift)!
        assert_eq!(km.keycodes_for_keysym(xkeysym::key::KP_0), vec![(90, 0)]);
        // German `[` on Level 3 -> extra_mods MUST be Mod5 (`level3_mod`)!
        assert_eq!(
            km.keycodes_for_keysym(xkeysym::key::bracketleft),
            vec![(17, masks.level3_mod)]
        );
    }
}
