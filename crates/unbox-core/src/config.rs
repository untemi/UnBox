use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub const DEFAULT: Self = Self {
        width: 1280,
        height: 720,
    };

    pub const MIN_WIDTH: u32 = 320;
    pub const MIN_HEIGHT: u32 = 240;
    pub const MAX_WIDTH: u32 = 3840;
    pub const MAX_HEIGHT: u32 = 2160;

    pub fn new(width: u32, height: u32) -> Result<Self> {
        if !(Self::MIN_WIDTH..=Self::MAX_WIDTH).contains(&width)
            || !(Self::MIN_HEIGHT..=Self::MAX_HEIGHT).contains(&height)
        {
            return Err(Error::InvalidArgument(format!(
                "resolution {width}x{height} out of range ({}x{} to {}x{})",
                Self::MIN_WIDTH,
                Self::MIN_HEIGHT,
                Self::MAX_WIDTH,
                Self::MAX_HEIGHT
            )));
        }
        Ok(Self { width, height })
    }
}

impl Default for Resolution {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl FromStr for Resolution {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let (w, h) = s
            .split_once('x')
            .or_else(|| s.split_once('X'))
            .ok_or_else(|| Error::InvalidArgument(format!("expected WIDTHxHEIGHT, got {s}")))?;
        let width: u32 = w
            .parse()
            .map_err(|_| Error::InvalidArgument(format!("invalid width in {s}")))?;
        let height: u32 = h
            .parse()
            .map_err(|_| Error::InvalidArgument(format!("invalid height in {s}")))?;
        Self::new(width, height)
    }
}

/// How a host path is exposed inside the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountMode {
    /// Read-only bind mount. Writes fail with EROFS.
    Ro,
    /// Copy-on-write kernel overlayfs. Writes go to ephemeral session upperdir
    /// and never modify host files.
    Cow,
    /// Persistent read-write bind mount. Protected by write guards by default.
    Rw,
}

impl MountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Cow => "cow",
            Self::Rw => "rw",
        }
    }
}

impl fmt::Display for MountMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MountMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "ro" | "read" => Ok(Self::Ro),
            "cow" | "tmpfs" | "overlay" => Ok(Self::Cow),
            "rw" | "write" => Ok(Self::Rw),
            other => Err(Error::InvalidArgument(format!(
                "unknown mount mode '{other}' (expected ro, cow, or rw)"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub source: PathBuf,
    pub target: PathBuf,
    pub mode: MountMode,
    #[serde(default = "default_true")]
    pub guards: bool,
}

fn default_true() -> bool {
    true
}

impl MountSpec {
    pub fn new(source: impl Into<PathBuf>, mode: MountMode) -> Result<Self> {
        let source = source.into();
        validate_mount_path(&source)?;
        Ok(Self {
            target: source.clone(),
            source,
            mode,
            guards: true,
        })
    }

    pub fn with_target(mut self, target: impl Into<PathBuf>) -> Result<Self> {
        let target = target.into();
        validate_mount_path(&target)?;
        self.target = target;
        Ok(self)
    }

    pub fn with_guards(mut self, guards: bool) -> Self {
        self.guards = guards;
        self
    }

    /// Parse `PATH[:MODE]` (defaults to `default_mode` if mode omitted).
    pub fn parse_cli(raw: &str, default_mode: MountMode) -> Result<Self> {
        let (path_str, mode) = match raw.rsplit_once(':') {
            Some((p, m))
                if matches!(
                    m.to_ascii_lowercase().as_str(),
                    "ro" | "read" | "cow" | "tmpfs" | "overlay" | "rw" | "write"
                ) =>
            {
                (p, m.parse::<MountMode>()?)
            }
            _ => (raw, default_mode),
        };
        let expanded = expand_tilde(path_str)?;
        Self::new(expanded, mode)
    }

    /// Parse `PATH[:MODE]` while rejecting an explicit `:MODE` suffix that
    /// conflicts with `expected_mode`.
    pub fn parse_cli_strict(raw: &str, expected_mode: MountMode) -> Result<Self> {
        let (path_str, mode) = match raw.rsplit_once(':') {
            Some((p, m))
                if matches!(
                    m.to_ascii_lowercase().as_str(),
                    "ro" | "read" | "cow" | "tmpfs" | "overlay" | "rw" | "write"
                ) =>
            {
                let parsed = m.parse::<MountMode>()?;
                if parsed != expected_mode {
                    return Err(Error::InvalidArgument(format!(
                        "mount mode ':{m}' conflicts with --{} flag for '{raw}'",
                        expected_mode.as_str()
                    )));
                }
                (p, parsed)
            }
            _ => (raw, expected_mode),
        };
        let expanded = expand_tilde(path_str)?;
        Self::new(expanded, mode)
    }
}

pub fn expand_tilde(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(Error::InvalidArgument("path cannot be empty".into()));
    }
    if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| Error::InvalidArgument("HOME is not set".into()))?;
        if raw == "~" {
            return Ok(home);
        }
        return Ok(home.join(&raw[2..]));
    }
    Ok(PathBuf::from(raw))
}

pub fn validate_mount_path(path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return Err(Error::InvalidArgument("path must be non-empty".into()));
    }
    if !path.is_absolute() {
        return Err(Error::InvalidArgument(format!(
            "mount path must be absolute: {}",
            path.display()
        )));
    }
    if path == Path::new("/") {
        return Err(Error::InvalidArgument("cannot mount '/' directly".into()));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(Error::InvalidArgument(format!(
                "mount path must not contain '..': {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Immutable policy set by the host user at session start.
///
/// The MCP server has no tools to mutate this policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
    #[serde(default)]
    pub net: bool,
    #[serde(default)]
    pub gpu: bool,
    #[serde(default)]
    pub xwayland: bool,
    #[serde(default)]
    pub allow_32bit: bool,
    #[serde(default)]
    pub allow_type_file_dirs: Vec<PathBuf>,
    #[serde(default = "default_max_procs")]
    pub max_procs: u64,
    #[serde(default = "default_tmp_mb")]
    pub tmp_size_mb: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_max_procs() -> u64 {
    512
}

fn default_tmp_mb() -> u64 {
    2048
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            mounts: Vec::new(),
            net: false,
            gpu: false,
            xwayland: false,
            allow_32bit: false,
            allow_type_file_dirs: Vec::new(),
            max_procs: default_max_procs(),
            tmp_size_mb: default_tmp_mb(),
            enabled: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_parses_and_validates() {
        assert_eq!(
            "1920x1080".parse::<Resolution>().unwrap(),
            Resolution {
                width: 1920,
                height: 1080
            }
        );
        assert!("100x100".parse::<Resolution>().is_err());
        assert!("9999x1080".parse::<Resolution>().is_err());
    }

    #[test]
    fn mount_rejects_root_and_parent_traversal() {
        assert!(MountSpec::new("/", MountMode::Ro).is_err());
        assert!(MountSpec::new("/tmp/../etc", MountMode::Ro).is_err());
        assert!(MountSpec::new("relative/path", MountMode::Cow).is_err());
        let ok = MountSpec::new("/tmp/project", MountMode::Cow).unwrap();
        assert_eq!(ok.mode, MountMode::Cow);
        assert!(ok.guards);
    }

    #[test]
    fn parse_cli_handles_overlay_and_case_and_strict_rejects_conflicts() {
        let ov = MountSpec::parse_cli("/tmp/project:overlay", MountMode::Ro).unwrap();
        assert_eq!(ov.mode, MountMode::Cow);
        assert_eq!(ov.source, Path::new("/tmp/project"));

        let upper = MountSpec::parse_cli("/tmp/project:RO", MountMode::Cow).unwrap();
        assert_eq!(upper.mode, MountMode::Ro);

        let strict_ok = MountSpec::parse_cli_strict("/tmp/project:RO", MountMode::Ro).unwrap();
        assert_eq!(strict_ok.mode, MountMode::Ro);
        assert!(MountSpec::parse_cli_strict("/tmp/project:rw", MountMode::Ro).is_err());
        assert!(MountSpec::parse_cli_strict("/tmp/project:overlay", MountMode::Ro).is_err());
        let strict_def = MountSpec::parse_cli_strict("/tmp/project", MountMode::Cow).unwrap();
        assert_eq!(strict_def.mode, MountMode::Cow);
    }
}
