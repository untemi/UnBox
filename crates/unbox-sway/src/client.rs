use std::path::{Path, PathBuf};

use crate::{Error, Result, Window};

pub struct SwayClient {
    socket: PathBuf,
}

impl SwayClient {
    pub fn connect(path: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            socket: path.into(),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    pub fn windows(&self) -> Result<Vec<Window>> {
        Err(Error::NotImplemented("sway windows"))
    }

    pub fn focused(&self) -> Result<Option<Window>> {
        Err(Error::NotImplemented("sway focused window"))
    }

    pub fn run(&self, _command: &str) -> Result<()> {
        Err(Error::NotImplemented("sway command"))
    }

    pub fn exec(&self, _command: &str) -> Result<()> {
        Err(Error::NotImplemented("sway exec"))
    }

    pub fn output_resolution(&self, _width: u32, _height: u32) -> Result<()> {
        Err(Error::NotImplemented("sway output resolution"))
    }
}
