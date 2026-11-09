use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

pub trait Pointer {
    fn move_to(&mut self, x: i32, y: i32) -> Result<()>;
    fn click(&mut self, button: u8, hold_ms: u64) -> Result<()>;
    fn scroll(&mut self, direction: ScrollDirection, count: u32) -> Result<()>;
    fn drag(&mut self, from: (i32, i32), to: (i32, i32), button: u8) -> Result<()>;
}

pub struct WaylandPointer;

impl WaylandPointer {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WaylandPointer {
    fn default() -> Self {
        Self::new()
    }
}

impl Pointer for WaylandPointer {
    fn move_to(&mut self, _x: i32, _y: i32) -> Result<()> {
        Err(Error::NotImplemented("wayland pointer move"))
    }

    fn click(&mut self, _button: u8, _hold_ms: u64) -> Result<()> {
        Err(Error::NotImplemented("wayland pointer click"))
    }

    fn scroll(&mut self, _direction: ScrollDirection, _count: u32) -> Result<()> {
        Err(Error::NotImplemented("wayland pointer scroll"))
    }

    fn drag(&mut self, _from: (i32, i32), _to: (i32, i32), _button: u8) -> Result<()> {
        Err(Error::NotImplemented("wayland pointer drag"))
    }
}
