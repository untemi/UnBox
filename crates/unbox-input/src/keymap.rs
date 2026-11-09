use crate::{Error, Result};

pub struct Keymap;

impl Keymap {
    pub fn us() -> Self {
        Self
    }

    pub fn keysym(&self, _name: &str) -> Result<u32> {
        Err(Error::NotImplemented("xkb keymap lookup"))
    }
}
