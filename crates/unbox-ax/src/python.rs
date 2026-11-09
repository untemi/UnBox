use std::path::{Path, PathBuf};

use crate::{Error, Result};

use super::bridge::AxBridge;

pub struct PythonBridge {
    script: PathBuf,
}

impl PythonBridge {
    pub fn new(script: impl Into<PathBuf>) -> Self {
        Self {
            script: script.into(),
        }
    }

    pub fn script_path(&self) -> &Path {
        &self.script
    }
}

impl AxBridge for PythonBridge {
    fn snapshot(&mut self, _window: Option<&str>) -> Result<String> {
        Err(Error::NotImplemented("python ax snapshot"))
    }

    fn action(&mut self, _reference: &str, _action: &str, _text: Option<&str>) -> Result<()> {
        Err(Error::NotImplemented("python ax action"))
    }

    fn wait_text(&mut self, _text: &str, _timeout_ms: u64) -> Result<()> {
        Err(Error::NotImplemented("python ax wait"))
    }
}
