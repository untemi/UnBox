//! Wayland virtual keyboard.
//!
//! This is a small, self-contained client for `zwp_virtual_keyboard_v1`. It
//! uploads a static US keymap, sends real evdev keycodes, and keeps pressed
//! keys in memory so `key down`, `key up`, and `releasekeys` can span tool
//! calls.

use std::collections::BTreeSet;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Error;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

use super::Result;

const KEYMAP: &str = include_str!("us.xkb");
const KEYMAP_FORMAT_XKB_V1: u32 = 1;

const SHIFT: u32 = 1;
const CONTROL: u32 = 4;
const ALT: u32 = 8;
const LOGO: u32 = 64;

const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_LEFTALT: u32 = 56;
const KEY_LEFTMETA: u32 = 125;

pub mod protocol {
    //! Generated client bindings for the virtual keyboard protocol.
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocol/virtual-keyboard-unstable-v1.xml");
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocol/virtual-keyboard-unstable-v1.xml");
}

use protocol::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use protocol::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardManagerV1,
        _: <ZwpVirtualKeyboardManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardV1,
        _: <ZwpVirtualKeyboardV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[derive(Debug, Clone, Copy)]
pub struct KeyPress {
    pub code: u32,
    pub shift: bool,
}

pub struct WaylandKeyboard {
    connection: Connection,
    queue: EventQueue<State>,
    keyboard: ZwpVirtualKeyboardV1,
    pressed: BTreeSet<u32>,
    modifier_mask: u32,
}

impl WaylandKeyboard {
    pub fn connect(runtime_dir: &Path, display: &str) -> Result<Self> {
        let socket = UnixStream::connect(runtime_dir.join(display))?;
        let connection =
            Connection::from_socket(socket).map_err(|error| Error::Protocol(error.to_string()))?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let qh = queue.handle();
        let manager: ZwpVirtualKeyboardManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=7, ())
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        queue
            .roundtrip(&mut State)
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let mut state = Self {
            connection,
            queue,
            keyboard,
            pressed: BTreeSet::new(),
            modifier_mask: 0,
        };
        state.upload_keymap()?;
        Ok(state)
    }

    fn upload_keymap(&mut self) -> Result<()> {
        let fd = rustix::fs::memfd_create("unbox-keymap", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(|error| Error::Protocol(format!("could not create keymap: {error}")))?;
        let mut file = std::fs::File::from(fd);
        file.write_all(KEYMAP.as_bytes())?;
        file.seek(SeekFrom::Start(0))?;
        self.keyboard
            .keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), KEYMAP.len() as u32);
        self.roundtrip()
    }

    fn roundtrip(&mut self) -> Result<()> {
        self.connection
            .flush()
            .map_err(|error| Error::Protocol(error.to_string()))?;
        self.queue
            .roundtrip(&mut State)
            .map(|_| ())
            .map_err(|error| Error::Protocol(error.to_string()))
    }

    fn press_code(&mut self, code: u32) -> Result<()> {
        self.keyboard.key(now_ms(), code, 1);
        self.pressed.insert(code);
        self.roundtrip()
    }

    fn release_code(&mut self, code: u32) -> Result<()> {
        self.keyboard.key(now_ms(), code, 0);
        self.pressed.remove(&code);
        self.roundtrip()
    }

    fn set_modifiers(&mut self, mask: u32) -> Result<()> {
        self.modifier_mask = mask;
        self.keyboard.modifiers(mask, 0, 0, 0);
        self.roundtrip()
    }

    fn tap_code(&mut self, code: u32) -> Result<()> {
        self.press_code(code)?;
        std::thread::sleep(Duration::from_millis(2));
        self.release_code(code)
    }

    fn tap_keysym(&mut self, keysym: &str) -> Result<()> {
        let press = lookup(keysym)?;
        if press.shift {
            self.press_code(KEY_LEFTSHIFT)?;
            self.set_modifiers(self.modifier_mask | SHIFT)?;
        }
        self.tap_code(press.code)?;
        if press.shift {
            self.release_code(KEY_LEFTSHIFT)?;
            self.set_modifiers(self.modifier_mask & !SHIFT)?;
        }
        Ok(())
    }

    pub fn tap(&mut self, key: &str) -> Result<()> {
        if key.is_empty() {
            return Err(Error::Protocol("key is empty".into()));
        }
        self.tap_keysym(key)
    }

    pub fn key_down(&mut self, key: &str) -> Result<()> {
        let press = lookup(key)?;
        if press.shift && !self.pressed.contains(&KEY_LEFTSHIFT) {
            self.press_code(KEY_LEFTSHIFT)?;
            self.set_modifiers(self.modifier_mask | SHIFT)?;
        }
        self.press_code(press.code)
    }

    pub fn key_up(&mut self, key: &str) -> Result<()> {
        let press = lookup(key)?;
        self.release_code(press.code)?;
        if press.shift && self.pressed.contains(&KEY_LEFTSHIFT) {
            self.release_code(KEY_LEFTSHIFT)?;
            self.set_modifiers(self.modifier_mask & !SHIFT)?;
        }
        Ok(())
    }

    pub fn hotkey(&mut self, combo: &str) -> Result<()> {
        let mut parts = combo
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let key = parts
            .pop()
            .ok_or_else(|| Error::Protocol("hotkey has no key".into()))?;
        let mut mask = 0;
        let mut codes = Vec::new();
        for part in parts {
            let (modifier, code) = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => (CONTROL, KEY_LEFTCTRL),
                "shift" => (SHIFT, KEY_LEFTSHIFT),
                "alt" | "mod1" => (ALT, KEY_LEFTALT),
                "super" | "meta" | "logo" | "win" | "mod4" => (LOGO, KEY_LEFTMETA),
                other => {
                    return Err(Error::Protocol(format!(
                        "unsupported hotkey modifier: {other}"
                    )));
                }
            };
            if !codes.contains(&code) {
                codes.push(code);
            }
            mask |= modifier;
        }
        if codes.is_empty() {
            return Err(Error::Protocol("hotkey needs at least one modifier".into()));
        }
        let press = lookup(key)?;
        if press.shift {
            mask |= SHIFT;
            if !codes.contains(&KEY_LEFTSHIFT) {
                codes.push(KEY_LEFTSHIFT);
            }
        }
        for code in &codes {
            self.press_code(*code)?;
        }
        self.set_modifiers(mask)?;
        std::thread::sleep(Duration::from_millis(12));
        self.tap_code(press.code)?;
        std::thread::sleep(Duration::from_millis(8));
        for code in codes.iter().rev() {
            self.release_code(*code)?;
        }
        self.set_modifiers(0)
    }

    pub fn type_text(&mut self, text: &str, delay_ms: u64) -> Result<()> {
        let mut shift_held = false;
        for character in text.chars() {
            let Some((code, shift)) = ascii_key(character) else {
                return Err(Error::Protocol(format!(
                    "keyboard cannot type non-ASCII character {character:?}"
                )));
            };
            if shift != shift_held {
                if shift {
                    self.press_code(KEY_LEFTSHIFT)?;
                    self.set_modifiers(self.modifier_mask | SHIFT)?;
                } else {
                    self.release_code(KEY_LEFTSHIFT)?;
                    self.set_modifiers(self.modifier_mask & !SHIFT)?;
                }
                shift_held = shift;
            }
            self.tap_code(code)?;
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
        if shift_held {
            self.release_code(KEY_LEFTSHIFT)?;
            self.set_modifiers(self.modifier_mask & !SHIFT)?;
        }
        Ok(())
    }

    pub fn press_modifiers(&mut self, modifiers: &[&str]) -> Result<()> {
        let mut mask = 0;
        let mut codes = Vec::new();
        for modifier in modifiers {
            let (bit, code) = modifier_key(modifier)?;
            mask |= bit;
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
        if codes.is_empty() {
            return Err(Error::Protocol("no modifiers".into()));
        }
        for code in &codes {
            self.press_code(*code)?;
        }
        self.set_modifiers(self.modifier_mask | mask)
    }

    pub fn release_modifiers(&mut self, modifiers: &[&str]) -> Result<()> {
        let mut mask = 0;
        for modifier in modifiers {
            let (bit, code) = modifier_key(modifier)?;
            mask |= bit;
            if self.pressed.contains(&code) {
                self.release_code(code)?;
            }
        }
        self.set_modifiers(self.modifier_mask & !mask)
    }

    pub fn pressed_count(&self) -> usize {
        self.pressed.len()
    }

    pub fn release_all(&mut self) -> Result<()> {
        let pressed: Vec<u32> = self.pressed.iter().copied().collect();
        for code in pressed {
            self.release_code(code)?;
        }
        self.set_modifiers(0)
    }
}

fn modifier_key(modifier: &str) -> Result<(u32, u32)> {
    match modifier {
        "ctrl" | "control" => Ok((CONTROL, KEY_LEFTCTRL)),
        "shift" => Ok((SHIFT, KEY_LEFTSHIFT)),
        "alt" => Ok((ALT, KEY_LEFTALT)),
        "logo" | "super" | "meta" | "win" => Ok((LOGO, KEY_LEFTMETA)),
        other => Err(Error::Protocol(format!("unsupported modifier: {other}"))),
    }
}

fn lookup(name: &str) -> Result<KeyPress> {
    if let Some((code, shift)) = ascii_key(name.chars().next().unwrap_or('\0'))
        && name.chars().count() == 1
    {
        return Ok(KeyPress { code, shift });
    }
    if let Some(press) = fallback_named(name) {
        return Ok(press);
    }
    let output = Command::new("xkbcli")
        .args(["how-to-type", "--keysym", name])
        .output()
        .map_err(|error| Error::Protocol(format!("could not run xkbcli: {error}")))?;
    if !output.status.success() {
        return Err(Error::Protocol(format!("unknown key: {name}")));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut direct = false;
    for line in text.lines() {
        if line.contains("=== Direct access ===") {
            direct = true;
            continue;
        }
        if !direct {
            continue;
        }
        if line.starts_with("===") || line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if line.starts_with("KEYCODE") {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let Some(code) = tokens.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let shift = line
            .split_once('[')
            .and_then(|(_, rest)| rest.split_once(']'))
            .is_some_and(|(modifiers, _)| modifiers.split_whitespace().any(|word| word == "Shift"));
        return Ok(KeyPress { code, shift });
    }
    Err(Error::Protocol(format!("unknown key: {name}")))
}

fn ascii_key(character: char) -> Option<(u32, bool)> {
    let (code, shift) = match character {
        '1'..='9' => (2 + (character as u32 - '1' as u32), false),
        '0' => (11, false),
        'a'..='z' => (
            match character {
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
            let lower = character.to_ascii_lowercase();
            return ascii_key(lower).map(|(code, _)| (code, true));
        }
        ' ' => (57, false),
        '\n' => (28, false),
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
    Some((code, shift))
}

fn fallback_named(name: &str) -> Option<KeyPress> {
    let code = match name {
        "Return" | "Enter" => 28,
        "Escape" | "Esc" => 1,
        "BackSpace" => 14,
        "Tab" => 15,
        "space" => 57,
        "Delete" => 111,
        "Home" => 102,
        "End" => 107,
        "Page_Up" | "Prior" => 104,
        "Page_Down" | "Next" => 109,
        "Left" => 105,
        "Right" => 106,
        "Up" => 103,
        "Down" => 108,
        "Insert" => 110,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "F11" => 87,
        "F12" => 88,
        _ => return None,
    };
    Some(KeyPress { code, shift: false })
}

fn now_ms() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u32)
        .unwrap_or(0)
}
