//! Pure-Rust evdev keycode and modifier mapping (zero `xkbcli`).
//!
//! Smithay's `KeyboardHandle::input` expects XKB keycodes, which are Linux
//! evdev keycodes + 8.

use unbox_core::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPress {
    pub evdev: u32,
    pub shift: bool,
}

impl KeyPress {
    pub fn xkb_keycode(self) -> u32 {
        self.evdev + 8
    }
}

pub const EVDEV_LEFTCTRL: u32 = 29;
pub const EVDEV_RIGHTCTRL: u32 = 97;
pub const EVDEV_LEFTSHIFT: u32 = 42;
pub const EVDEV_RIGHTSHIFT: u32 = 54;
pub const EVDEV_LEFTALT: u32 = 56;
pub const EVDEV_RIGHTALT: u32 = 100;
pub const EVDEV_LEFTMETA: u32 = 125;
pub const EVDEV_RIGHTMETA: u32 = 126;

pub fn modifier_evdev(name: &str) -> Result<u32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "control_l" | "ctrl_l" | "leftctrl" => Ok(EVDEV_LEFTCTRL),
        "control_r" | "ctrl_r" | "rightctrl" => Ok(EVDEV_RIGHTCTRL),
        "shift" | "shift_l" | "leftshift" => Ok(EVDEV_LEFTSHIFT),
        "shift_r" | "rightshift" => Ok(EVDEV_RIGHTSHIFT),
        "alt" | "alt_l" | "leftalt" => Ok(EVDEV_LEFTALT),
        "alt_r" | "altgr" | "rightalt" | "iso_level3_shift" => Ok(EVDEV_RIGHTALT),
        "super" | "meta" | "logo" | "win" | "super_l" | "meta_l" => Ok(EVDEV_LEFTMETA),
        "super_r" | "meta_r" => Ok(EVDEV_RIGHTMETA),
        other => Err(Error::InvalidArgument(format!(
            "unknown modifier: {other} (valid: ctrl, shift, alt, super, control_r, shift_r, alt_r, super_r)"
        ))),
    }
}

pub fn lookup_char(ch: char) -> Option<KeyPress> {
    let (evdev, shift) = match ch {
        '1'..='9' => (2 + (ch as u32 - '1' as u32), false),
        '0' => (11, false),
        'a'..='z' => (
            match ch {
                'q' => 16,
                'w' => 17,
                'e' => 18,
                'r' => 19,
                't' => 20,
                'y' => 21,
                'u' => 22,
                'i' => 23,
                'o' => 24,
                'p' => 25,
                'a' => 30,
                's' => 31,
                'd' => 32,
                'f' => 33,
                'g' => 34,
                'h' => 35,
                'j' => 36,
                'k' => 37,
                'l' => 38,
                'z' => 44,
                'x' => 45,
                'c' => 46,
                'v' => 47,
                'b' => 48,
                'n' => 49,
                'm' => 50,
                _ => return None,
            },
            false,
        ),
        'A'..='Z' => {
            let lower = ch.to_ascii_lowercase();
            return lookup_char(lower).map(|kp| KeyPress {
                evdev: kp.evdev,
                shift: true,
            });
        }
        ' ' => (57, false),
        '\n' | '\r' => (28, false),
        '\t' => (15, false),
        '-' => (12, false),
        '=' => (13, false),
        '[' => (26, false),
        ']' => (27, false),
        ';' => (39, false),
        '\'' => (40, false),
        '`' => (41, false),
        '\\' => (43, false),
        ',' => (51, false),
        '.' => (52, false),
        '/' => (53, false),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        '_' => (12, true),
        '+' => (13, true),
        '{' => (26, true),
        '}' => (27, true),
        ':' => (39, true),
        '"' => (40, true),
        '~' => (41, true),
        '|' => (43, true),
        '<' => (51, true),
        '>' => (52, true),
        '?' => (53, true),
        _ => return None,
    };
    Some(KeyPress { evdev, shift })
}

pub fn lookup_key(name: &str) -> Result<KeyPress> {
    if name.chars().count() == 1
        && let Some(ch) = name.chars().next()
        && let Some(kp) = lookup_char(ch)
    {
        return Ok(kp);
    }
    let trimmed = name.trim();
    if trimmed.chars().count() == 1
        && let Some(ch) = trimmed.chars().next()
        && let Some(kp) = lookup_char(ch)
    {
        return Ok(kp);
    }

    let lower = trimmed.to_ascii_lowercase();
    // Common X11/XKB punctuation symbol names mapped to ASCII characters.
    let xkb_char = match lower.as_str() {
        "period" | "dot" => Some('.'),
        "comma" => Some(','),
        "minus" | "hyphen" => Some('-'),
        "plus" => Some('+'),
        "equal" | "equals" => Some('='),
        "slash" => Some('/'),
        "backslash" => Some('\\'),
        "grave" | "backtick" => Some('`'),
        "asciitilde" | "tilde" => Some('~'),
        "semicolon" => Some(';'),
        "colon" => Some(':'),
        "apostrophe" | "quoteright" | "singlequote" => Some('\''),
        "quotedbl" | "doublequote" => Some('"'),
        "bracketleft" | "lbracket" => Some('['),
        "bracketright" | "rbracket" => Some(']'),
        "braceleft" | "lbrace" => Some('{'),
        "braceright" | "rbrace" => Some('}'),
        "bar" | "pipe" => Some('|'),
        "underscore" => Some('_'),
        "less" => Some('<'),
        "greater" => Some('>'),
        "question" => Some('?'),
        "exclam" => Some('!'),
        "at" => Some('@'),
        "numbersign" | "hash" => Some('#'),
        "dollar" => Some('$'),
        "percent" => Some('%'),
        "asciicircum" | "caret" => Some('^'),
        "ampersand" => Some('&'),
        "asterisk" => Some('*'),
        "parenleft" => Some('('),
        "parenright" => Some(')'),
        _ => None,
    };
    if let Some(ch) = xkb_char
        && let Some(kp) = lookup_char(ch)
    {
        return Ok(kp);
    }

    let evdev = match lower.as_str() {
        "return" | "enter" => 28,
        "escape" | "esc" => 1,
        "backspace" => 14,
        "tab" => 15,
        "space" => 57,
        "delete" | "del" => 111,
        "home" => 102,
        "end" => 107,
        "page_up" | "pageup" | "prior" => 104,
        "page_down" | "pagedown" | "next" => 109,
        "left" => 105,
        "right" => 106,
        "up" => 103,
        "down" => 108,
        "insert" | "ins" => 110,
        "capslock" | "caps_lock" => 58,
        "numlock" | "num_lock" => 69,
        "scrolllock" | "scroll_lock" => 70,
        "print" | "printscreen" | "sysrq" | "sys_req" => 99,
        "pause" | "break" => 119,
        "menu" | "compose" => 127,
        // Function keys
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "f13" => 183,
        "f14" => 184,
        "f15" => 185,
        "f16" => 186,
        "f17" => 187,
        "f18" => 188,
        "f19" => 189,
        "f20" => 190,
        "f21" => 191,
        "f22" => 192,
        "f23" => 193,
        "f24" => 194,
        // Numpad / Keypad (XKB KP_* and numpad* aliases)
        "kp_0" | "kp0" | "numpad0" | "numpad_0" | "kp_insert" => 82,
        "kp_1" | "kp1" | "numpad1" | "numpad_1" | "kp_end" => 79,
        "kp_2" | "kp2" | "numpad2" | "numpad_2" | "kp_down" => 80,
        "kp_3" | "kp3" | "numpad3" | "numpad_3" | "kp_next" | "kp_page_down" => 81,
        "kp_4" | "kp4" | "numpad4" | "numpad_4" | "kp_left" => 75,
        "kp_5" | "kp5" | "numpad5" | "numpad_5" | "kp_begin" => 76,
        "kp_6" | "kp6" | "numpad6" | "numpad_6" | "kp_right" => 77,
        "kp_7" | "kp7" | "numpad7" | "numpad_7" | "kp_home" => 71,
        "kp_8" | "kp8" | "numpad8" | "numpad_8" | "kp_up" => 72,
        "kp_9" | "kp9" | "numpad9" | "numpad_9" | "kp_prior" | "kp_page_up" => 73,
        "kp_decimal" | "kp_period" | "kp_dot" | "kp_delete" | "numpad_decimal" | "numpad_dot" => 83,
        "kp_enter" | "kp_return" | "numpad_enter" => 96,
        "kp_add" | "kp_plus" | "numpad_add" | "numpad_plus" => 78,
        "kp_subtract" | "kp_minus" | "numpad_subtract" | "numpad_minus" => 74,
        "kp_multiply" | "kp_asterisk" | "numpad_multiply" => 55,
        "kp_divide" | "kp_slash" | "numpad_divide" => 98,
        "kp_equal" | "numpad_equal" => 117,
        "kp_comma" | "kp_separator" => 121,
        // Modifiers
        "ctrl" | "control" | "control_l" | "ctrl_l" | "leftctrl" => EVDEV_LEFTCTRL,
        "control_r" | "ctrl_r" | "rightctrl" => EVDEV_RIGHTCTRL,
        "shift" | "shift_l" | "leftshift" => EVDEV_LEFTSHIFT,
        "shift_r" | "rightshift" => EVDEV_RIGHTSHIFT,
        "alt" | "alt_l" | "leftalt" => EVDEV_LEFTALT,
        "alt_r" | "altgr" | "rightalt" | "iso_level3_shift" => EVDEV_RIGHTALT,
        "super" | "meta" | "logo" | "win" | "super_l" | "meta_l" => EVDEV_LEFTMETA,
        "super_r" | "meta_r" => EVDEV_RIGHTMETA,
        other => {
            return Err(Error::InvalidArgument(format!(
                "unknown key: {other} (examples: Return, Escape, Tab, Space, BackSpace, Delete, Home, End, Page_Up, Page_Down, Up/Down/Left/Right, F1-F24, KP_0-KP_9, KP_Decimal, KP_Enter, KP_Add, KP_Subtract, KP_Multiply, KP_Divide, or single ASCII characters)"
            )));
        }
    };
    Ok(KeyPress {
        evdev,
        shift: false,
    })
}

/// Parse and deduplicate a list of modifier names into Linux evdev keycodes.
pub fn parse_modifiers(names: &[String]) -> Result<Vec<u32>> {
    let mut mods = Vec::with_capacity(names.len());
    for name in names {
        let code = modifier_evdev(name)?;
        if !mods.contains(&code) {
            mods.push(code);
        }
    }
    Ok(mods)
}

/// Parse a hotkey combo like `"ctrl+shift+c"` into `(modifier_evdevs, main_key)`.
pub fn parse_combo(combo: &str) -> Result<(Vec<u32>, KeyPress)> {
    if combo.is_empty() {
        return Err(Error::InvalidArgument("hotkey combo is empty".into()));
    }
    if combo == "+" || combo.trim() == "+" {
        return Ok((Vec::new(), lookup_key("+")?));
    }
    if combo.trim().is_empty() {
        if combo.chars().count() == 1
            && let Ok(kp) = lookup_key(combo)
        {
            return Ok((Vec::new(), kp));
        }
        return Err(Error::InvalidArgument("hotkey combo is empty".into()));
    }

    // Split into (modifier segment, main key), preserving a literal trailing
    // '+' key (e.g. "ctrl++", "ctrl+shift++") and a single whitespace main key
    // (e.g. "ctrl+ ").
    let (mod_part, key_part): (Option<&str>, &str) = if let Some(prefix) = combo.strip_suffix('+') {
        let trimmed_prefix = prefix.trim_end();
        if let Some(before_sep) = trimmed_prefix.strip_suffix('+') {
            (Some(before_sep), "+")
        } else {
            return Err(Error::InvalidArgument(format!(
                "invalid hotkey combo '{combo}': missing key after '+'"
            )));
        }
    } else if let Some((head, tail)) = combo.rsplit_once('+') {
        (Some(head), tail)
    } else {
        (None, combo)
    };

    let key = lookup_key(key_part)?;
    let mut mods = Vec::new();
    if let Some(mod_str) = mod_part {
        for raw_part in mod_str.split('+') {
            let part = raw_part.trim();
            if part.is_empty() {
                return Err(Error::InvalidArgument(format!(
                    "invalid hotkey combo '{combo}': empty modifier segment"
                )));
            }
            let m = modifier_evdev(part)?;
            if m != key.evdev && !mods.contains(&m) {
                mods.push(m);
            }
        }
    }
    Ok((mods, key))
}

/// Map mouse button number (1=left, 2=middle, 3=right, 4=side, 5=extra) to Linux BTN_*.
pub fn mouse_button_code(button: u8) -> Result<u32> {
    match button {
        1 => Ok(0x110), // BTN_LEFT
        2 => Ok(0x112), // BTN_MIDDLE
        3 => Ok(0x111), // BTN_RIGHT
        4 => Ok(0x113), // BTN_SIDE
        5 => Ok(0x114), // BTN_EXTRA
        other => Err(Error::InvalidArgument(format!(
            "unsupported mouse button: {other} (expected 1..=5)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ascii_and_combos() {
        let kp = lookup_char('A').unwrap();
        assert_eq!(kp.evdev, 30);
        assert!(kp.shift);
        assert_eq!(kp.xkb_keycode(), 38);

        let (mods, key) = parse_combo("ctrl+shift+v").unwrap();
        assert_eq!(mods, vec![EVDEV_LEFTCTRL, EVDEV_LEFTSHIFT]);
        assert_eq!(key.evdev, 47);
    }

    #[test]
    fn supports_numpad_xkb_aliases_and_helpful_errors() {
        assert_eq!(lookup_key("KP_Decimal").unwrap().evdev, 83);
        assert_eq!(lookup_key("kp_0").unwrap().evdev, 82);
        assert_eq!(lookup_key("numpad7").unwrap().evdev, 71);
        assert_eq!(lookup_key("KP_Enter").unwrap().evdev, 96);
        assert_eq!(lookup_key("KP_Add").unwrap().evdev, 78);
        assert_eq!(lookup_key("KP_Subtract").unwrap().evdev, 74);
        assert_eq!(lookup_key("KP_Multiply").unwrap().evdev, 55);
        assert_eq!(lookup_key("KP_Divide").unwrap().evdev, 98);
        assert_eq!(lookup_key("Control_R").unwrap().evdev, EVDEV_RIGHTCTRL);
        assert_eq!(lookup_key("period").unwrap().evdev, 52);
        assert_eq!(lookup_key("F13").unwrap().evdev, 183);

        let err = lookup_key("NotARealKey").unwrap_err().to_string();
        assert!(err.contains("KP_Decimal") && err.contains("Return"));
    }

    #[test]
    fn deduplicates_modifiers_in_combo_and_list() {
        let (mods, key) = parse_combo("ctrl+control+shift+shift_l+n").unwrap();
        assert_eq!(mods, vec![EVDEV_LEFTCTRL, EVDEV_LEFTSHIFT]);
        assert_eq!(key.evdev, 49);

        // Main key matching a modifier is not duplicated into mods.
        let (mods2, key2) = parse_combo("shift+shift").unwrap();
        assert!(mods2.is_empty());
        assert_eq!(key2.evdev, EVDEV_LEFTSHIFT);

        let parsed = parse_modifiers(&[
            "shift".into(),
            "shift_l".into(),
            "ctrl".into(),
            "control".into(),
        ])
        .unwrap();
        assert_eq!(parsed, vec![EVDEV_LEFTSHIFT, EVDEV_LEFTCTRL]);
    }

    #[test]
    fn parses_plus_and_whitespace_keys_and_combos() {
        assert_eq!(
            lookup_key(" ").unwrap(),
            KeyPress {
                evdev: 57,
                shift: false
            }
        );
        assert_eq!(
            lookup_key("\t").unwrap(),
            KeyPress {
                evdev: 15,
                shift: false
            }
        );
        assert_eq!(
            lookup_key("\n").unwrap(),
            KeyPress {
                evdev: 28,
                shift: false
            }
        );

        let (mods, key) = parse_combo("+").unwrap();
        assert!(mods.is_empty());
        assert_eq!(
            key,
            KeyPress {
                evdev: 13,
                shift: true
            }
        );

        let (mods, key) = parse_combo("ctrl++").unwrap();
        assert_eq!(mods, vec![EVDEV_LEFTCTRL]);
        assert_eq!(
            key,
            KeyPress {
                evdev: 13,
                shift: true
            }
        );

        let (mods, key) = parse_combo("ctrl+shift++").unwrap();
        assert_eq!(mods, vec![EVDEV_LEFTCTRL, EVDEV_LEFTSHIFT]);
        assert_eq!(
            key,
            KeyPress {
                evdev: 13,
                shift: true
            }
        );

        let (mods, key) = parse_combo("ctrl+ ").unwrap();
        assert_eq!(mods, vec![EVDEV_LEFTCTRL]);
        assert_eq!(
            key,
            KeyPress {
                evdev: 57,
                shift: false
            }
        );

        assert!(parse_combo("ctrl+").is_err());
        assert!(parse_combo("ctrl++a").is_err());
        assert!(parse_combo("+a").is_err());
        assert!(parse_combo("").is_err());
        assert!(parse_combo("   ").is_err());
    }
}
