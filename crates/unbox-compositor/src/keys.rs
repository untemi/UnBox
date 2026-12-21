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
pub const EVDEV_LEFTSHIFT: u32 = 42;
pub const EVDEV_LEFTALT: u32 = 56;
pub const EVDEV_LEFTMETA: u32 = 125;

pub fn modifier_evdev(name: &str) -> Result<u32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "control_l" => Ok(EVDEV_LEFTCTRL),
        "shift" | "shift_l" => Ok(EVDEV_LEFTSHIFT),
        "alt" | "alt_l" => Ok(EVDEV_LEFTALT),
        "super" | "meta" | "logo" | "win" | "super_l" => Ok(EVDEV_LEFTMETA),
        other => Err(Error::InvalidArgument(format!("unknown modifier: {other}"))),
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
    let trimmed = name.trim();
    if trimmed.chars().count() == 1
        && let Some(ch) = trimmed.chars().next()
        && let Some(kp) = lookup_char(ch)
    {
        return Ok(kp);
    }

    let evdev = match trimmed.to_ascii_lowercase().as_str() {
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
        "ctrl" | "control" | "control_l" => EVDEV_LEFTCTRL,
        "shift" | "shift_l" => EVDEV_LEFTSHIFT,
        "alt" | "alt_l" => EVDEV_LEFTALT,
        "super" | "meta" | "logo" | "win" | "super_l" => EVDEV_LEFTMETA,
        other => return Err(Error::InvalidArgument(format!("unknown key: {other}"))),
    };
    Ok(KeyPress {
        evdev,
        shift: false,
    })
}

/// Parse a hotkey combo like `"ctrl+shift+c"` into `(modifier_evdevs, main_key)`.
pub fn parse_combo(combo: &str) -> Result<(Vec<u32>, KeyPress)> {
    let parts: Vec<&str> = combo
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(Error::InvalidArgument("hotkey combo is empty".into()));
    }
    let key = lookup_key(parts[parts.len() - 1])?;
    let mut mods = Vec::new();
    for &part in &parts[..parts.len() - 1] {
        let m = modifier_evdev(part)?;
        if !mods.contains(&m) {
            mods.push(m);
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
}
