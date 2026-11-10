//! Sandbox clipboard through wl-clipboard.
//!
//! These commands connect to the sandbox compositor. The host clipboard is
//! untouched.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use unbox_core::{Error, Result};

pub fn read(runtime_dir: &Path, display: &str) -> Result<String> {
    let output = Command::new("/usr/bin/wl-paste")
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", display)
        .arg("--no-newline")
        .output()
        .map_err(|source| Error::Io {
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

pub fn write(runtime_dir: &Path, display: &str, text: &str) -> Result<()> {
    let mut child = Command::new("/usr/bin/wl-copy")
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", display)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| Error::Io {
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
