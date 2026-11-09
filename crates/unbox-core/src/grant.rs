use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrantMode {
    Read,
    Write,
    Tmpfs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub path: PathBuf,
    pub mode: GrantMode,
}

impl Grant {
    pub fn new(path: impl Into<PathBuf>, mode: GrantMode) -> Result<Self> {
        let path = path.into();
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidArgument("grant path is empty".into()));
        }
        if !path.is_absolute() {
            return Err(Error::InvalidArgument(format!(
                "grant path must be absolute: {}",
                path.display()
            )));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(Error::InvalidArgument(format!(
                "grant path must not contain ..: {}",
                path.display()
            )));
        }
        if path.to_string_lossy().contains('\0') {
            return Err(Error::InvalidArgument("grant path contains NUL".into()));
        }
        Ok(Self { path, mode })
    }

    pub fn is_writable(&self) -> bool {
        matches!(self.mode, GrantMode::Write | GrantMode::Tmpfs)
    }

    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.path)
    }
}
