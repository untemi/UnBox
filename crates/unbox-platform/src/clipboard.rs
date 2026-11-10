//! Sandbox clipboard through wl-clipboard.
//!
//! These commands connect to the sandbox compositor. The host clipboard is
//! untouched.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use unbox_core::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Regular,
    Primary,
}

impl Selection {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "regular" | "clipboard" => Ok(Self::Regular),
            "primary" => Ok(Self::Primary),
            other => Err(Error::InvalidArgument(format!(
                "unknown clipboard selection: {other}"
            ))),
        }
    }
}

pub fn read(
    runtime_dir: &Path,
    display: &str,
    selection: Selection,
    mime: Option<&str>,
) -> Result<String> {
    let mut command = Command::new("/usr/bin/wl-paste");
    command
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", display)
        .arg("--no-newline");
    if selection == Selection::Primary {
        command.arg("--primary");
    }
    if let Some(mime) = mime {
        command.arg("--type").arg(mime);
    }
    let output = command.output().map_err(|source| Error::Io {
        path: runtime_dir.join(display),
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Protocol(format!(
            "wl-paste exited with {}",
            output.status
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| Error::Protocol("clipboard is not valid UTF-8".into()))
}

pub fn write(
    runtime_dir: &Path,
    display: &str,
    selection: Selection,
    mime: Option<&str>,
    text: &str,
) -> Result<()> {
    let mut command = Command::new("/usr/bin/wl-copy");
    command
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", display)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if selection == Selection::Primary {
        command.arg("--primary");
    }
    if let Some(mime) = mime {
        command.arg("--type").arg(mime);
    }
    let mut child = command.spawn().map_err(|source| Error::Io {
        path: runtime_dir.join(display),
        source,
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|source| Error::Io {
                path: runtime_dir.join(display),
                source,
            })?;
    }
    let status = child.wait().map_err(|source| Error::Io {
        path: runtime_dir.join(display),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Protocol(format!("wl-copy exited with {status}")))
    }
}

pub fn types(runtime_dir: &Path, display: &str, selection: Selection) -> Result<Vec<String>> {
    let mut command = Command::new("/usr/bin/wl-paste");
    command
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", display)
        .arg("--list-types");
    if selection == Selection::Primary {
        command.arg("--primary");
    }
    let output = command.output().map_err(|source| Error::Io {
        path: runtime_dir.join(display),
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Protocol(format!(
            "wl-paste --list-types exited with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}
