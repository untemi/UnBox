use std::path::PathBuf;

use crate::{Result, WindowId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowEvent {
    New(WindowId),
    Close(WindowId),
    Focus(WindowId),
    Title(WindowId),
}

pub struct SwayEvents {
    socket: PathBuf,
}

impl SwayEvents {
    pub fn subscribe(path: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            socket: path.into(),
        })
    }

    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket
    }

    pub fn next_window_event(&mut self) -> Result<WindowEvent> {
        Err(crate::Error::NotImplemented("sway window events"))
    }
}
