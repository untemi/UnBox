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

pub struct WaylandKeyboard;

impl WaylandKeyboard {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WaylandKeyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Keyboard for WaylandKeyboard {
    fn tap(&mut self, _key: &str) -> Result<()> {
        Err(Error::NotImplemented("wayland key tap"))
    }

    fn key_down(&mut self, _key: &str) -> Result<()> {
        Err(Error::NotImplemented("wayland key down"))
    }

    fn key_up(&mut self, _key: &str) -> Result<()> {
        Err(Error::NotImplemented("wayland key up"))
    }

    fn hotkey(&mut self, _combo: &str) -> Result<()> {
        Err(Error::NotImplemented("wayland hotkey"))
    }

    fn type_text(&mut self, _text: &str, _method: TextMethod) -> Result<()> {
        Err(Error::NotImplemented("wayland text"))
    }

    fn release_all(&mut self) -> Result<()> {
        Err(Error::NotImplemented("wayland release all"))
    }
}
