//! Maps the talk-key setting (a `KeyboardEvent.code` name such as `Backquote`) to the keyboard
//! scan code the low-level hook reports.
//!
//! `KeyboardEvent.code` names a physical key position, not a character, and so does a scan code:
//! on a German layout `Backquote` is the `^` key, on French AZERTY the `²` key. Matching on scan
//! codes keeps that meaning whatever layout is active.
//!
//! Scan codes are PS/2 set 1, as Windows reports them. Extended keys (the navigation cluster,
//! right-hand modifiers, some numpad keys) are written `0xE0xx`, the same packing Chromium uses.

/// A physical key: set-1 scan code with `0xE000` added for extended keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanKey(pub u32);

/// The default talk key, `` ` ``.
pub const BACKQUOTE: ScanKey = ScanKey(0x29);

impl ScanKey {
    /// Looks up a `KeyboardEvent.code` name. Modifier keys and keys Windows reserves are not
    /// offered as talk keys and return `None`.
    pub fn from_code(code: &str) -> Option<Self> {
        TABLE
            .iter()
            .find(|(name, _)| *name == code)
            .map(|&(_, scan)| ScanKey(scan))
    }

    /// Builds the packed form from what the hook reports.
    pub fn from_parts(scan_code: u32, extended: bool) -> Self {
        ScanKey((scan_code & 0xFF) | if extended { 0xE000 } else { 0 })
    }
}

/// Every `KeyboardEvent.code` name that can be the talk key (for the settings screen).
pub fn codes() -> impl Iterator<Item = &'static str> {
    TABLE.iter().map(|&(name, _)| name)
}

const TABLE: &[(&str, u32)] = &[
    ("Backquote", 0x29),
    ("Escape", 0x01),
    ("Digit1", 0x02),
    ("Digit2", 0x03),
    ("Digit3", 0x04),
    ("Digit4", 0x05),
    ("Digit5", 0x06),
    ("Digit6", 0x07),
    ("Digit7", 0x08),
    ("Digit8", 0x09),
    ("Digit9", 0x0A),
    ("Digit0", 0x0B),
    ("Minus", 0x0C),
    ("Equal", 0x0D),
    ("Backspace", 0x0E),
    ("Tab", 0x0F),
    ("KeyQ", 0x10),
    ("KeyW", 0x11),
    ("KeyE", 0x12),
    ("KeyR", 0x13),
    ("KeyT", 0x14),
    ("KeyY", 0x15),
    ("KeyU", 0x16),
    ("KeyI", 0x17),
    ("KeyO", 0x18),
    ("KeyP", 0x19),
    ("BracketLeft", 0x1A),
    ("BracketRight", 0x1B),
    ("Enter", 0x1C),
    ("KeyA", 0x1E),
    ("KeyS", 0x1F),
    ("KeyD", 0x20),
    ("KeyF", 0x21),
    ("KeyG", 0x22),
    ("KeyH", 0x23),
    ("KeyJ", 0x24),
    ("KeyK", 0x25),
    ("KeyL", 0x26),
    ("Semicolon", 0x27),
    ("Quote", 0x28),
    ("Backslash", 0x2B),
    ("KeyZ", 0x2C),
    ("KeyX", 0x2D),
    ("KeyC", 0x2E),
    ("KeyV", 0x2F),
    ("KeyB", 0x30),
    ("KeyN", 0x31),
    ("KeyM", 0x32),
    ("Comma", 0x33),
    ("Period", 0x34),
    ("Slash", 0x35),
    ("NumpadMultiply", 0x37),
    ("Space", 0x39),
    ("CapsLock", 0x3A),
    ("F1", 0x3B),
    ("F2", 0x3C),
    ("F3", 0x3D),
    ("F4", 0x3E),
    ("F5", 0x3F),
    ("F6", 0x40),
    ("F7", 0x41),
    ("F8", 0x42),
    ("F9", 0x43),
    ("F10", 0x44),
    ("ScrollLock", 0x46),
    ("Numpad7", 0x47),
    ("Numpad8", 0x48),
    ("Numpad9", 0x49),
    ("NumpadSubtract", 0x4A),
    ("Numpad4", 0x4B),
    ("Numpad5", 0x4C),
    ("Numpad6", 0x4D),
    ("NumpadAdd", 0x4E),
    ("Numpad1", 0x4F),
    ("Numpad2", 0x50),
    ("Numpad3", 0x51),
    ("Numpad0", 0x52),
    ("NumpadDecimal", 0x53),
    ("IntlBackslash", 0x56),
    ("F11", 0x57),
    ("F12", 0x58),
    ("F13", 0x64),
    ("F14", 0x65),
    ("F15", 0x66),
    ("F16", 0x67),
    ("F17", 0x68),
    ("F18", 0x69),
    ("F19", 0x6A),
    ("F20", 0x6B),
    ("F21", 0x6C),
    ("F22", 0x6D),
    ("F23", 0x6E),
    ("F24", 0x76),
    ("NumpadEnter", 0xE01C),
    ("NumpadDivide", 0xE035),
    ("Home", 0xE047),
    ("ArrowUp", 0xE048),
    ("PageUp", 0xE049),
    ("ArrowLeft", 0xE04B),
    ("ArrowRight", 0xE04D),
    ("End", 0xE04F),
    ("ArrowDown", 0xE050),
    ("PageDown", 0xE051),
    ("Insert", 0xE052),
    ("Delete", 0xE053),
    ("ContextMenu", 0xE05D),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hotkey_is_backquote() {
        let default = wikihelp_core::Settings::default().hotkey;
        assert_eq!(ScanKey::from_code(&default), Some(BACKQUOTE));
    }

    #[test]
    fn extended_keys_are_told_apart() {
        // Enter and NumpadEnter share scan code 0x1C; only the extended flag differs.
        assert_eq!(
            ScanKey::from_code("Enter"),
            Some(ScanKey::from_parts(0x1C, false))
        );
        assert_eq!(
            ScanKey::from_code("NumpadEnter"),
            Some(ScanKey::from_parts(0x1C, true))
        );
        assert_ne!(ScanKey::from_parts(0x29, true), BACKQUOTE);
    }

    #[test]
    fn unknown_and_modifier_names_are_rejected() {
        for name in [
            "",
            "backquote",
            "`",
            "ShiftLeft",
            "ControlLeft",
            "MetaLeft",
            "AltRight",
        ] {
            assert_eq!(ScanKey::from_code(name), None, "{name:?}");
        }
    }

    #[test]
    fn table_has_no_duplicates() {
        for (i, (a, sa)) in TABLE.iter().enumerate() {
            for (b, sb) in &TABLE[i + 1..] {
                assert_ne!(a, b, "duplicate name");
                assert_ne!(sa, sb, "{a} and {b} share a scan code");
            }
        }
    }
}
