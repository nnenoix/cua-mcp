//! Key definitions for CDP Input.dispatchKeyEvent, Win32 SendInput, and vfocus (US layout).

use crate::steps::{Chord, Mods};

#[derive(Clone, Debug, PartialEq)]
pub struct KeyDef {
    pub key: String,
    pub code: String,
    pub vk: i32,
    /// Text the key types when no command modifier is held.
    pub text: Option<String>,
    /// True for extended Win32 scan-code keys (arrows/nav, NumpadEnter, NumpadDivide, RControl, RAlt, Win, Media/Browser).
    pub extended: bool,
    /// DOM KeyboardEvent.location: 0 standard, 1 left, 2 right, 3 numpad.
    pub location: i64,
}

pub fn mod_mask(m: Mods) -> i64 {
    (m.alt as i64) | (m.ctrl as i64) << 1 | (m.meta as i64) << 2 | (m.shift as i64) << 3
}

pub fn modifiers(c: &Chord) -> i64 {
    mod_mask(c.mods)
}

/// CDP modifier flag contributed by a standalone modifier key itself (0 for non-modifiers).
pub fn modifier_bit(key: &str) -> i64 {
    match key {
        "Alt" | "AltLeft" | "AltRight" => 1,
        "Control" | "ControlLeft" | "ControlRight" => 2,
        "Meta" | "MetaLeft" | "MetaRight" => 4,
        "Shift" | "ShiftLeft" | "ShiftRight" => 8,
        _ => 0,
    }
}

fn named(name: &str, command: bool) -> Option<KeyDef> {
    let (key, code, vk, text, extended, location): (&str, &str, i32, Option<&str>, bool, i64) = match name {
        // Core & navigation
        "Enter" => ("Enter", "Enter", 13, if command { None } else { Some("\r") }, false, 0),
        "Tab" => ("Tab", "Tab", 9, None, false, 0),
        "Escape" => ("Escape", "Escape", 27, None, false, 0),
        "Backspace" => ("Backspace", "Backspace", 8, None, false, 0),
        "Delete" => ("Delete", "Delete", 46, None, true, 0),
        "Insert" => ("Insert", "Insert", 45, None, true, 0),
        "Space" => (" ", "Space", 32, if command { None } else { Some(" ") }, false, 0),
        "Home" => ("Home", "Home", 36, None, true, 0),
        "End" => ("End", "End", 35, None, true, 0),
        "PageUp" => ("PageUp", "PageUp", 33, None, true, 0),
        "PageDown" => ("PageDown", "PageDown", 34, None, true, 0),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, None, true, 0),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, None, true, 0),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, None, true, 0),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, None, true, 0),
        "ContextMenu" => ("ContextMenu", "ContextMenu", 93, None, true, 0),
        "CapsLock" => ("CapsLock", "CapsLock", 20, None, false, 0),
        "PrintScreen" => ("PrintScreen", "PrintScreen", 44, None, true, 0),
        "Pause" => ("Pause", "Pause", 19, None, false, 0),
        "NumLock" => ("NumLock", "NumLock", 144, None, true, 0),
        "ScrollLock" => ("ScrollLock", "ScrollLock", 145, None, false, 0),

        // Standalone & Left/Right modifiers
        "Control" | "ControlLeft" => ("Control", "ControlLeft", 162, None, false, 1),
        "ControlRight" => ("Control", "ControlRight", 163, None, true, 2),
        "Shift" | "ShiftLeft" => ("Shift", "ShiftLeft", 160, None, false, 1),
        "ShiftRight" => ("Shift", "ShiftRight", 161, None, false, 2),
        "Alt" | "AltLeft" => ("Alt", "AltLeft", 164, None, false, 1),
        "AltRight" => ("Alt", "AltRight", 165, None, true, 2),
        "Meta" | "MetaLeft" => ("Meta", "MetaLeft", 91, None, true, 1),
        "MetaRight" => ("Meta", "MetaRight", 92, None, true, 2),

        // Numpad
        "Numpad0" => ("0", "Numpad0", 96, if command { None } else { Some("0") }, false, 3),
        "Numpad1" => ("1", "Numpad1", 97, if command { None } else { Some("1") }, false, 3),
        "Numpad2" => ("2", "Numpad2", 98, if command { None } else { Some("2") }, false, 3),
        "Numpad3" => ("3", "Numpad3", 99, if command { None } else { Some("3") }, false, 3),
        "Numpad4" => ("4", "Numpad4", 100, if command { None } else { Some("4") }, false, 3),
        "Numpad5" => ("5", "Numpad5", 101, if command { None } else { Some("5") }, false, 3),
        "Numpad6" => ("6", "Numpad6", 102, if command { None } else { Some("6") }, false, 3),
        "Numpad7" => ("7", "Numpad7", 103, if command { None } else { Some("7") }, false, 3),
        "Numpad8" => ("8", "Numpad8", 104, if command { None } else { Some("8") }, false, 3),
        "Numpad9" => ("9", "Numpad9", 105, if command { None } else { Some("9") }, false, 3),
        "NumpadMultiply" => ("*", "NumpadMultiply", 106, if command { None } else { Some("*") }, false, 3),
        "NumpadAdd" => ("+", "NumpadAdd", 107, if command { None } else { Some("+") }, false, 3),
        "NumpadSubtract" => ("-", "NumpadSubtract", 109, if command { None } else { Some("-") }, false, 3),
        "NumpadDecimal" => (".", "NumpadDecimal", 110, if command { None } else { Some(".") }, false, 3),
        "NumpadDivide" => ("/", "NumpadDivide", 111, if command { None } else { Some("/") }, true, 3),
        "NumpadEnter" => ("Enter", "NumpadEnter", 13, if command { None } else { Some("\r") }, true, 3),

        // Media, Volume, and Browser keys
        "AudioVolumeMute" => ("AudioVolumeMute", "AudioVolumeMute", 173, None, true, 0),
        "AudioVolumeDown" => ("AudioVolumeDown", "AudioVolumeDown", 174, None, true, 0),
        "AudioVolumeUp" => ("AudioVolumeUp", "AudioVolumeUp", 175, None, true, 0),
        "MediaTrackNext" => ("MediaTrackNext", "MediaTrackNext", 176, None, true, 0),
        "MediaTrackPrevious" => ("MediaTrackPrevious", "MediaTrackPrevious", 177, None, true, 0),
        "MediaStop" => ("MediaStop", "MediaStop", 178, None, true, 0),
        "MediaPlayPause" => ("MediaPlayPause", "MediaPlayPause", 179, None, true, 0),
        "BrowserBack" => ("BrowserBack", "BrowserBack", 166, None, true, 0),
        "BrowserForward" => ("BrowserForward", "BrowserForward", 167, None, true, 0),
        "BrowserRefresh" => ("BrowserRefresh", "BrowserRefresh", 168, None, true, 0),
        "BrowserStop" => ("BrowserStop", "BrowserStop", 169, None, true, 0),
        "BrowserSearch" => ("BrowserSearch", "BrowserSearch", 170, None, true, 0),
        "BrowserHome" => ("BrowserHome", "BrowserHome", 172, None, true, 0),

        // Function keys F1..F24
        f if f.starts_with('F') && f.len() <= 3 => {
            let n: i32 = f[1..].parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            return Some(KeyDef { key: f.to_string(), code: f.to_string(), vk: 111 + n, text: None, extended: false, location: 0 });
        }
        _ => return None,
    };
    Some(KeyDef { key: key.into(), code: code.into(), vk, text: text.map(str::to_string), extended, location })
}

/// (code, vk, shifted?) for printable ASCII on a US keyboard.
pub fn ascii_char_def(ch: char) -> Option<(String, i32, bool)> {
    if ch.is_ascii_lowercase() {
        return Some((format!("Key{}", ch.to_ascii_uppercase()), ch.to_ascii_uppercase() as i32, false));
    }
    if ch.is_ascii_uppercase() {
        return Some((format!("Key{ch}"), ch as i32, true));
    }
    if ch.is_ascii_digit() {
        return Some((format!("Digit{ch}"), ch as i32, false));
    }
    let shifted_digits = ")!@#$%^&*(";
    if let Some(i) = shifted_digits.find(ch) {
        return Some((format!("Digit{i}"), 48 + i as i32, true));
    }
    let table: [(char, char, &str, i32); 11] = [
        ('-', '_', "Minus", 189),
        ('=', '+', "Equal", 187),
        ('[', '{', "BracketLeft", 219),
        (']', '}', "BracketRight", 221),
        ('\\', '|', "Backslash", 220),
        (';', ':', "Semicolon", 186),
        ('\'', '"', "Quote", 222),
        (',', '<', "Comma", 188),
        ('.', '>', "Period", 190),
        ('/', '?', "Slash", 191),
        ('`', '~', "Backquote", 192),
    ];
    for (plain, shift, code, vk) in table {
        if ch == plain {
            return Some((code.into(), vk, false));
        }
        if ch == shift {
            return Some((code.into(), vk, true));
        }
    }
    if ch == ' ' {
        return Some(("Space".into(), 32, false));
    }
    None
}

pub fn key_def(c: &Chord) -> KeyDef {
    let command = c.mods.ctrl || c.mods.alt || c.mods.meta;
    if let Some(d) = named(&c.key, command) {
        return d;
    }
    let ch = c.key.chars().next().unwrap_or(' ');
    match ascii_char_def(ch) {
        Some((code, vk, _)) => {
            let shown = if c.mods.shift && ch.is_ascii_lowercase() { ch.to_ascii_uppercase() } else { ch };
            KeyDef {
                key: shown.to_string(),
                code,
                vk,
                text: if command { None } else { Some(shown.to_string()) },
                extended: false,
                location: 0,
            }
        }
        None => KeyDef {
            key: ch.to_string(),
            code: String::new(),
            vk: 0,
            text: if command { None } else { Some(ch.to_string()) },
            extended: false,
            location: 0,
        },
    }
}

/// Whether the chord types a character that needs Shift held on a US keyboard.
pub fn needs_shift(ch: char) -> bool {
    ascii_char_def(ch).map(|(_, _, s)| s).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defs() {
        let enter = key_def(&Chord::parse("Enter").unwrap());
        assert_eq!((enter.vk, enter.text.as_deref(), enter.extended), (13, Some("\r"), false));
        let num_enter = key_def(&Chord::parse("NumpadEnter").unwrap());
        assert_eq!((num_enter.vk, num_enter.code.as_str(), num_enter.extended, num_enter.location), (13, "NumpadEnter", true, 3));
        let num5 = key_def(&Chord::parse("Numpad5").unwrap());
        assert_eq!((num5.vk, num5.text.as_deref(), num5.location), (101, Some("5"), 3));
        let f20 = key_def(&Chord::parse("F20").unwrap());
        assert_eq!(f20.vk, 131);
        let rctrl = key_def(&Chord::parse("ControlRight").unwrap());
        assert_eq!((rctrl.vk, rctrl.extended, rctrl.location), (163, true, 2));
        assert_eq!(modifier_bit("ControlRight"), 2);
        let vol = key_def(&Chord::parse("AudioVolumeUp").unwrap());
        assert_eq!((vol.vk, vol.extended), (175, true));
        let ctrl_s = key_def(&Chord::parse("Ctrl+s").unwrap());
        assert_eq!((ctrl_s.code.as_str(), ctrl_s.vk, ctrl_s.text.clone()), ("KeyS", 83, None));
        assert_eq!(modifiers(&Chord::parse("Ctrl+Shift+s").unwrap()), 2 | 8);
        let f5 = key_def(&Chord::parse("F5").unwrap());
        assert_eq!(f5.vk, 116);
        let bang = key_def(&Chord::parse("!").unwrap());
        assert_eq!((bang.code.as_str(), bang.vk), ("Digit1", 49));
        assert!(needs_shift('!'));
        let cyr = key_def(&Chord::parse("ж").unwrap());
        assert_eq!((cyr.vk, cyr.text.as_deref()), (0, Some("ж")));
    }
}
