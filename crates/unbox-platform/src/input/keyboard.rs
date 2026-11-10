//! Keyboard input through wtype.
//!
//! wtype speaks the Wayland virtual-keyboard protocol. It connects to the
//! sandbox compositor, not the host session, so typing only reaches the
//! sandbox. Each call is a short-lived process; wtype releases its modifiers
//! when it exits.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextMethod {
    Auto,
    Keys,
    Paste,
}

pub trait Keyboard {
    fn tap(&mut self, key: &str) -> Result<()>;
    fn key_down(&mut self, key: &str) -> Result<()>;
    fn key_up(&mut self, key: &str) -> Result<()>;
    fn hotkey(&mut self, combo: &str) -> Result<()>;
    fn type_text(&mut self, text: &str, method: TextMethod) -> Result<()>;
    fn release_all(&mut self) -> Result<()>;
}

pub struct WaylandKeyboard {
    runtime_dir: PathBuf,
    display: String,
}

impl WaylandKeyboard {
    pub fn connect(runtime_dir: &Path, display: &str) -> Self {
        Self {
            runtime_dir: runtime_dir.to_path_buf(),
            display: display.to_string(),
        }
    }

    fn run(&self, args: &[&str]) -> Result<()> {
        let status = Command::new("/usr/bin/wtype")
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("WAYLAND_DISPLAY", &self.display)
            .args(args)
            .status()
            .map_err(|error| Error::Protocol(format!("could not run /usr/bin/wtype: {error}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Protocol(format!("wtype exited with {status}")))
        }
    }
}

impl Keyboard for WaylandKeyboard {
    fn tap(&mut self, key: &str) -> Result<()> {
        if key.is_empty() {
            return Err(Error::Protocol("key is empty".into()));
        }
        self.run(&["-k", key])
    }

    fn key_down(&mut self, key: &str) -> Result<()> {
        if key.is_empty() {
            return Err(Error::Protocol("key is empty".into()));
        }
        self.run(&["-P", key])
    }

    fn key_up(&mut self, key: &str) -> Result<()> {
        if key.is_empty() {
            return Err(Error::Protocol("key is empty".into()));
        }
        self.run(&["-p", key])
    }

    fn hotkey(&mut self, combo: &str) -> Result<()> {
        let mut parts = combo
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty());
        let mut modifiers = Vec::new();
        let mut key = None;
        for part in parts.by_ref() {
            let lower = part.to_ascii_lowercase();
            let modifier = match lower.as_str() {
                "ctrl" | "control" => Some("ctrl"),
                "shift" => Some("shift"),
                "alt" => Some("alt"),
                "super" | "meta" | "logo" | "win" => Some("logo"),
                "altgr" => Some("altgr"),
                _ => None,
            };
            if let Some(modifier) = modifier {
                modifiers.push(modifier);
            } else {
                key = Some(part.to_string());
                break;
            }
        }
        let key = key.ok_or_else(|| Error::Protocol("hotkey has no key".into()))?;
        if modifiers.is_empty() {
            return Err(Error::Protocol("hotkey needs at least one modifier".into()));
        }
        let mut args = Vec::new();
        for modifier in &modifiers {
            args.push("-M");
            args.push(modifier);
        }
        args.push("-k");
        args.push(&key);
        self.run(&args)
    }

    fn type_text(&mut self, text: &str, method: TextMethod) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if method == TextMethod::Paste {
            return Err(Error::Protocol(
                "clipboard paste is not implemented for keyboard input".into(),
            ));
        }
        self.run(&["--", text])
    }

    fn release_all(&mut self) -> Result<()> {
        // wtype releases its modifiers when the process exits. There is no
        // persistent keyboard state to release here.
        Ok(())
    }
}
