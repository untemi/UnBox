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
    #[serde(default = "default_guards")]
    pub guards: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmpfs_size_mb: Option<u64>,
}

fn default_guards() -> bool {
    true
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
        Ok(Self {
            path,
            mode,
            guards: true,
            tmpfs_size_mb: None,
        })
    }

    pub fn with_guards(mut self, guards: bool) -> Self {
        self.guards = guards;
        self
    }

    pub fn with_tmpfs_size_mb(mut self, size_mb: Option<u64>) -> Self {
        self.tmpfs_size_mb = size_mb;
        self
    }

    pub fn contains(&self, path: &Path) -> bool {
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return false;
        }

        let mut grant_components = self.path.components();
        for component in path.components() {
            match grant_components.next() {
                Some(expected) if expected == component => {}
                Some(_) => return false,
                None => return true,
            }
        }
        grant_components.next().is_none()
    }
}

impl GrantMode {
    pub fn writes_allowed(self) -> bool {
        matches!(self, Self::Write | Self::Tmpfs)
    }

    pub fn persists_to_host(self) -> bool {
        matches!(self, Self::Write)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Tmpfs => "tmpfs",
        }
    }
}

impl std::str::FromStr for GrantMode {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "read" => Ok(Self::Read),
            "write" => Ok(Self::Write),
            "tmpfs" => Ok(Self::Tmpfs),
            other => Err(Error::InvalidArgument(format!(
                "unknown grant mode: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Grant, GrantMode};
    use std::path::Path;

    #[test]
    fn contains_is_component_wise() {
        let grant = Grant::new("/home/u/project", GrantMode::Read).unwrap();
        assert!(grant.contains(Path::new("/home/u/project")));
        assert!(grant.contains(Path::new("/home/u/project/src/main.rs")));
        assert!(!grant.contains(Path::new("/home/u/project-secrets")));
        assert!(!grant.contains(Path::new("/home/u/other")));
    }

    #[test]
    fn parent_traversal_never_matches() {
        let grant = Grant::new("/home/u/project", GrantMode::Read).unwrap();
        assert!(!grant.contains(Path::new("/home/u/project/../.ssh/id")));
    }

    #[test]
    fn modes_have_the_expected_write_behavior() {
        assert!(!GrantMode::Read.writes_allowed());
        assert!(!GrantMode::Read.persists_to_host());
        assert!(GrantMode::Tmpfs.writes_allowed());
        assert!(!GrantMode::Tmpfs.persists_to_host());
        assert!(GrantMode::Write.writes_allowed());
        assert!(GrantMode::Write.persists_to_host());
    }

    #[test]
    fn modes_round_trip_through_text() {
        for mode in [GrantMode::Read, GrantMode::Write, GrantMode::Tmpfs] {
            assert_eq!(mode.as_str().parse::<GrantMode>().unwrap(), mode);
        }
        assert!("root".parse::<GrantMode>().is_err());
    }
}
