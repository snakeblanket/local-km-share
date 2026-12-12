#![allow(dead_code)] // each OS uses only part of the tables

//! Windows virtual-key <-> macOS hardware keycode mapping.
//!
//! The wire format carries Windows VK codes. A macOS receiver converts them with
//! `vk_to_mac`, applying the configurable modifier remap (`ModMap`). `mac_to_vk` is the
//! positional inverse (Command -> Win, Option -> Alt, Control -> Ctrl) used when a macOS
//! machine reports its own keys.

use serde::{Deserialize, Serialize};

/// A macOS modifier that a Windows modifier key is swapped with.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacMod {
    #[serde(rename = "command")]
    Command,
    #[serde(rename = "option", alias = "alt")]
    Option,
    #[serde(rename = "control", alias = "ctrl")]
    Control,
    #[serde(rename = "shift")]
    Shift,
}

impl MacMod {
    pub const ALL: [MacMod; 4] = [MacMod::Command, MacMod::Option, MacMod::Control, MacMod::Shift];

    pub fn name(self) -> &'static str {
        match self {
            MacMod::Command => "command",
            MacMod::Option => "option",
            MacMod::Control => "control",
            MacMod::Shift => "shift",
        }
    }

    /// Positional VK name of this macOS modifier (Command=Win, Option=Alt, Control=Ctrl),
    /// which is how a macOS keyboard is reported on the wire.
    pub fn pos_vk(self, right: bool) -> u16 {
        match (self, right) {
            (MacMod::Command, false) => 0x5B,
            (MacMod::Command, true) => 0x5C,
            (MacMod::Option, false) => 0xA4,
            (MacMod::Option, true) => 0xA5,
            (MacMod::Control, false) => 0xA2,
            (MacMod::Control, true) => 0xA3,
            (MacMod::Shift, false) => 0xA0,
            (MacMod::Shift, true) => 0xA1,
        }
    }
}

/// What the Korean 한/영 key (Windows `VK_HANGUL`) does on a Mac, and which Mac key
/// becomes 한/영 on Windows.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LangKey {
    /// Control+Space: macOS's default "select previous input source" shortcut.
    #[default]
    #[serde(rename = "ctrl_space")]
    CtrlSpace,
    /// Caps Lock: for Macs set to "use Caps Lock to switch input source".
    /// A Mac Caps Lock press also becomes 한/영 on a Windows client.
    #[serde(rename = "capslock")]
    CapsLock,
    /// F18: bind it to the input-source shortcut in System Settings > Keyboard.
    #[serde(rename = "f18")]
    F18,
    /// Ignore the key.
    #[serde(rename = "none")]
    None,
}

impl LangKey {
    pub const ALL: [LangKey; 4] = [LangKey::CtrlSpace, LangKey::CapsLock, LangKey::F18, LangKey::None];

    pub fn name(self) -> &'static str {
        match self {
            LangKey::CtrlSpace => "ctrl_space",
            LangKey::CapsLock => "capslock",
            LangKey::F18 => "f18",
            LangKey::None => "none",
        }
    }
}

pub const VK_HANGUL: u16 = 0x15;
pub const VK_HANJA: u16 = 0x19;
const VK_CAPITAL: u16 = 0x14;

/// Modifier swap table between a Windows keyboard and a Mac keyboard.
/// Each entry says which macOS modifier a Windows modifier key becomes (and vice versa).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ModMap {
    pub lctrl: MacMod,
    pub rctrl: MacMod,
    pub lalt: MacMod,
    pub ralt: MacMod,
    pub lwin: MacMod,
    pub rwin: MacMod,
    /// Korean 한/영 key handling (Windows keyboards on the Korean layout report it as
    /// `VK_HANGUL`, often in place of Right Alt).
    pub hangul: LangKey,
}

impl Default for ModMap {
    fn default() -> Self {
        // Same physical position on both keyboards: Ctrl=Control, Alt=Option, Win=Command.
        ModMap {
            lctrl: MacMod::Control,
            rctrl: MacMod::Control,
            lalt: MacMod::Option,
            ralt: MacMod::Option,
            lwin: MacMod::Command,
            rwin: MacMod::Command,
            hangul: LangKey::default(),
        }
    }
}

impl ModMap {
    fn entries(&self) -> [(u16, MacMod, bool); 6] {
        [
            (0xA2, self.lctrl, false),
            (0xA3, self.rctrl, true),
            (0xA4, self.lalt, false),
            (0xA5, self.ralt, true),
            (0x5B, self.lwin, false),
            (0x5C, self.rwin, true),
        ]
    }
}

/// Windows-keyboard key -> key a Mac should press (both as positional VK names).
pub fn remap_win_to_mac(vk: u16, map: &ModMap) -> u16 {
    let vk = match vk {
        0x11 => 0xA2,
        0x12 => 0xA4,
        0x10 => 0xA0,
        v => v,
    };
    map.entries().iter().find(|(src, _, _)| *src == vk).map(|(_, m, right)| m.pos_vk(*right)).unwrap_or(vk)
}

/// Key sequence (positional VKs, down flags) a Mac should type for a Windows IME key that
/// has no Mac equivalent. Played on the key's DOWN; its UP is ignored.
pub fn win_ime_key_to_mac(vk: u16, map: &ModMap) -> Option<&'static [(u16, bool)]> {
    const CTRL_SPACE: &[(u16, bool)] = &[(0xA2, true), (0x20, true), (0x20, false), (0xA2, false)];
    const CAPS: &[(u16, bool)] = &[(VK_CAPITAL, true), (VK_CAPITAL, false)];
    const F18: &[(u16, bool)] = &[(0x81, true), (0x81, false)];
    // 한자 -> Option+Return, the Hanja conversion key of the macOS Korean input method.
    const OPT_RETURN: &[(u16, bool)] = &[(0xA4, true), (0x0D, true), (0x0D, false), (0xA4, false)];
    match vk {
        VK_HANGUL => match map.hangul {
            LangKey::CtrlSpace => Some(CTRL_SPACE),
            LangKey::CapsLock => Some(CAPS),
            LangKey::F18 => Some(F18),
            LangKey::None => Some(&[]),
        },
        VK_HANJA => Some(OPT_RETURN),
        _ => None,
    }
}

/// Mac-keyboard key (positional VK) -> key a Windows machine should press. Inverse of the above.
pub fn remap_mac_to_win(vk: u16, map: &ModMap) -> u16 {
    if vk == VK_CAPITAL && map.hangul == LangKey::CapsLock {
        return VK_HANGUL;
    }
    map.entries().iter().find(|(_, m, right)| m.pos_vk(*right) == vk).map(|(src, _, _)| *src).unwrap_or(vk)
}

/// Longest gap between a Caps Lock press and its release for the pair to count as one press.
pub const CAPS_RELEASE_WINDOW_MS: u64 = 1000;

/// Decides whether a Caps Lock `FLAGS_CHANGED` event is a new press.
///
/// With "Use Caps Lock to switch input source" macOS reports a press and its release as two
/// events (`alpha_shift` true then false); otherwise it reports a single event per press.
/// The two cannot be told apart from one event, so an event that flips the previous state
/// within `CAPS_RELEASE_WINDOW_MS` is treated as the release of that press. `prev` is the last
/// *accepted* press as `(alpha_shift, time_ms)`.
pub fn caps_is_new_press(prev: Option<(bool, u64)>, alpha_shift: bool, now_ms: u64) -> bool {
    match prev {
        Some((was, at)) => !(was != alpha_shift && now_ms.saturating_sub(at) <= CAPS_RELEASE_WINDOW_MS),
        None => true,
    }
}

// (Windows VK, macOS keycode). Modifier rows are positional; `vk_to_mac` overrides them via ModMap.
const PAIRS: &[(u16, u16)] = &[
    // letters
    (0x41, 0x00),
    (0x53, 0x01),
    (0x44, 0x02),
    (0x46, 0x03),
    (0x48, 0x04),
    (0x47, 0x05),
    (0x5A, 0x06),
    (0x58, 0x07),
    (0x43, 0x08),
    (0x56, 0x09),
    (0x42, 0x0B),
    (0x51, 0x0C),
    (0x57, 0x0D),
    (0x45, 0x0E),
    (0x52, 0x0F),
    (0x59, 0x10),
    (0x54, 0x11),
    (0x4F, 0x1F),
    (0x55, 0x20),
    (0x49, 0x22),
    (0x50, 0x23),
    (0x4C, 0x25),
    (0x4A, 0x26),
    (0x4B, 0x28),
    (0x4E, 0x2D),
    (0x4D, 0x2E),
    // digits
    (0x31, 0x12),
    (0x32, 0x13),
    (0x33, 0x14),
    (0x34, 0x15),
    (0x36, 0x16),
    (0x35, 0x17),
    (0x39, 0x19),
    (0x37, 0x1A),
    (0x38, 0x1C),
    (0x30, 0x1D),
    // punctuation (OEM keys, US layout)
    (0xBB, 0x18),
    (0xBD, 0x1B),
    (0xDD, 0x1E),
    (0xDB, 0x21),
    (0xDE, 0x27),
    (0xBA, 0x29),
    (0xDC, 0x2A),
    (0xBC, 0x2B),
    (0xBF, 0x2C),
    (0xBE, 0x2F),
    (0xC0, 0x32),
    // editing / whitespace
    (0x0D, 0x24),
    (0x09, 0x30),
    (0x20, 0x31),
    (0x08, 0x33),
    (0x1B, 0x35),
    (0x2E, 0x75),
    (0x2D, 0x72), // Insert -> Help
    // navigation
    (0x24, 0x73),
    (0x21, 0x74),
    (0x23, 0x77),
    (0x22, 0x79),
    (0x25, 0x7B),
    (0x27, 0x7C),
    (0x28, 0x7D),
    (0x26, 0x7E),
    // function keys
    (0x70, 0x7A),
    (0x71, 0x78),
    (0x72, 0x63),
    (0x73, 0x76),
    (0x74, 0x60),
    (0x75, 0x61),
    (0x76, 0x62),
    (0x77, 0x64),
    (0x78, 0x65),
    (0x79, 0x6D),
    (0x7A, 0x67),
    (0x7B, 0x6F),
    (0x7C, 0x69),
    (0x7D, 0x6B),
    (0x7E, 0x71),
    (0x7F, 0x6A),
    (0x80, 0x40),
    (0x81, 0x4F),
    (0x82, 0x50),
    (0x83, 0x5A),
    // keypad
    (0x60, 0x52),
    (0x61, 0x53),
    (0x62, 0x54),
    (0x63, 0x55),
    (0x64, 0x56),
    (0x65, 0x57),
    (0x66, 0x58),
    (0x67, 0x59),
    (0x68, 0x5B),
    (0x69, 0x5C),
    (0x6A, 0x43),
    (0x6B, 0x45),
    (0x6D, 0x4E),
    (0x6E, 0x41),
    (0x6F, 0x4B),
    (0x90, 0x47),
    (VK_NUMPAD_ENTER, 0x4C),
    // media
    (0xAD, 0x4A),
    (0xAE, 0x49),
    (0xAF, 0x48),
    // locks
    (0x14, 0x39),
    // modifiers (positional)
    (0xA0, 0x38),
    (0xA1, 0x3C),
    (0xA2, 0x3B),
    (0xA3, 0x3E),
    (0xA4, 0x3A),
    (0xA5, 0x3D),
    (0x5B, 0x37),
    (0x5C, 0x36),
];

/// The keypad Enter key on the wire. Windows has no VK of its own for it: it reports
/// `VK_RETURN` with the extended-key flag, so the wire carries that as `VK_RETURN | 0x100`
/// (0x100 is the extended-key bit of the usual E0-prefixed key codes). A receiver that does
/// not know the code ignores the key.
pub const VK_NUMPAD_ENTER: u16 = 0x10D;

/// The wire code of a key a Windows keyboard hook reported: `vk_code` and the hook's `flags`
/// (`LLKHF_EXTENDED` is bit 0). Only the keypad Enter key is told apart from its main twin;
/// every other key keeps its VK.
pub fn hook_vk(vk_code: u32, flags: u32) -> u16 {
    const LLKHF_EXTENDED: u32 = 0x01;
    if vk_code == 0x0D && flags & LLKHF_EXTENDED != 0 {
        VK_NUMPAD_ENTER
    } else {
        vk_code as u16
    }
}

/// Splits a wire code into the VK to inject on Windows and whether the key needs
/// `KEYEVENTF_EXTENDEDKEY`.
pub fn win_key(vk: u16) -> (u16, bool) {
    let real = vk & 0xFF;
    (real, vk & 0x100 != 0 || is_extended_vk(real))
}

/// Converts a (positional) VK into a macOS hardware keycode.
pub fn vk_to_mac(vk: u16) -> Option<u16> {
    PAIRS.iter().find(|(v, _)| *v == vk).map(|(_, m)| *m)
}

/// Converts a macOS keycode into a Windows VK (positional, no remap).
pub fn mac_to_vk(code: u16) -> Option<u16> {
    PAIRS.iter().find(|(_, m)| *m == code).map(|(v, _)| *v)
}

/// VK codes that need `KEYEVENTF_EXTENDEDKEY` when injected on Windows.
pub fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0xA3 | 0xA5 | 0x2D | 0x2E | 0x24 | 0x23 | 0x21 | 0x22 | 0x25 | 0x26 | 0x27 | 0x28 | 0x6F | 0x90 | 0x5B | 0x5C
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_remap_both_directions() {
        let m = ModMap::default();
        // Windows keyboard -> Mac: LCtrl=Control, LAlt=Option, LWin=Command
        assert_eq!(vk_to_mac(remap_win_to_mac(0xA2, &m)), Some(0x3B));
        assert_eq!(vk_to_mac(remap_win_to_mac(0xA4, &m)), Some(0x3A));
        assert_eq!(vk_to_mac(remap_win_to_mac(0x5B, &m)), Some(0x37));
        assert_eq!(vk_to_mac(remap_win_to_mac(0xA0, &m)), Some(0x38));
        // Mac keyboard -> Windows: Control=LCtrl, Option=LAlt, Command=LWin
        assert_eq!(remap_mac_to_win(mac_to_vk(0x3B).unwrap(), &m), 0xA2);
        assert_eq!(remap_mac_to_win(mac_to_vk(0x3A).unwrap(), &m), 0xA4);
        assert_eq!(remap_mac_to_win(mac_to_vk(0x37).unwrap(), &m), 0x5B);
        assert_eq!(remap_mac_to_win(mac_to_vk(0x36).unwrap(), &m), 0x5C); // right Command = right Win
        assert_eq!(remap_mac_to_win(0x41, &m), 0x41);
    }

    #[test]
    fn custom_remap() {
        let m = ModMap { lctrl: MacMod::Command, ..ModMap::default() };
        assert_eq!(vk_to_mac(remap_win_to_mac(0xA2, &m)), Some(0x37));
    }

    #[test]
    fn korean_ime_keys() {
        let m = ModMap::default();
        // 한/영 -> Control+Space by default, every step has a Mac keycode.
        let seq = win_ime_key_to_mac(VK_HANGUL, &m).unwrap();
        assert_eq!(seq.first(), Some(&(0xA2, true)));
        assert!(seq.iter().all(|(vk, _)| vk_to_mac(*vk).is_some()));
        assert!(win_ime_key_to_mac(VK_HANJA, &m).unwrap().iter().all(|(vk, _)| vk_to_mac(*vk).is_some()));
        assert_eq!(win_ime_key_to_mac(0x41, &m), None);
        // Mac Caps Lock becomes 한/영 on Windows only in capslock mode.
        assert_eq!(remap_mac_to_win(VK_CAPITAL, &m), VK_CAPITAL);
        let caps = ModMap { hangul: LangKey::CapsLock, ..ModMap::default() };
        assert_eq!(remap_mac_to_win(VK_CAPITAL, &caps), VK_HANGUL);
    }

    #[test]
    fn caps_press_and_release_pair_is_one_press() {
        // switch-input-source mode: down (true) then up (false) 116 ms later
        assert!(caps_is_new_press(None, true, 1000));
        assert!(!caps_is_new_press(Some((true, 1000)), false, 1116));
        // the next press, long after, counts again
        assert!(caps_is_new_press(Some((true, 1000)), true, 5000));
        assert!(caps_is_new_press(Some((true, 1000)), false, 5000));
    }

    #[test]
    fn letters_roundtrip() {
        for vk in (0x41u16..=0x5A).chain(0x30..=0x39) {
            let mac = vk_to_mac(vk).unwrap_or_else(|| panic!("no mapping for {vk:#x}"));
            assert_eq!(mac_to_vk(mac), Some(vk));
        }
    }

    #[test]
    fn no_duplicate_entries() {
        for (i, a) in PAIRS.iter().enumerate() {
            for b in &PAIRS[i + 1..] {
                assert_ne!(a.0, b.0, "duplicate vk {:#x}", a.0);
                assert_ne!(a.1, b.1, "duplicate mac code {:#x}", a.1);
            }
        }
    }

    #[test]
    fn numpad_enter_has_its_own_code_both_ways() {
        assert_eq!(vk_to_mac(VK_NUMPAD_ENTER), Some(0x4C));
        assert_eq!(mac_to_vk(0x4C), Some(VK_NUMPAD_ENTER));
        // The main Return key is untouched.
        assert_eq!(vk_to_mac(0x0D), Some(0x24));
        assert_eq!(mac_to_vk(0x24), Some(0x0D));
    }

    #[test]
    fn windows_numpad_enter_is_return_with_the_extended_flag() {
        const EXTENDED: u32 = 0x01;
        assert_eq!(hook_vk(0x0D, EXTENDED), VK_NUMPAD_ENTER);
        assert_eq!(hook_vk(0x0D, 0), 0x0D, "the main Enter key");
        assert_eq!(hook_vk(0x25, EXTENDED), 0x25, "other extended keys keep their code");
        assert_eq!(hook_vk(0x41, 0), 0x41);
    }

    #[test]
    fn injected_keys_split_into_vk_and_extended_flag() {
        assert_eq!(win_key(VK_NUMPAD_ENTER), (0x0D, true));
        assert_eq!(win_key(0x0D), (0x0D, false));
        assert_eq!(win_key(0x25), (0x25, true), "arrows are extended by their own table");
        assert_eq!(win_key(0x41), (0x41, false));
    }
}
