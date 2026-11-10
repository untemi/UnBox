//! Screenshot capture through grim.
//!
//! The sandbox compositor owns a Wayland socket under the session run
//! directory. The host runs grim with that display, so the image is the
//! sandbox output, not the host desktop.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use unbox_core::{Error, Result, SessionState};

pub fn shot_path(state: &SessionState, format: &str) -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    state.paths.shots.join(format!("shot-{millis}.{format}"))
}

pub fn screenshot(state: &SessionState, path: &Path, format: &str, scale: f32) -> Result<()> {
    if format != "png" && format != "jpeg" {
        return Err(Error::InvalidArgument(
            "screenshot format must be png or jpeg".into(),
        ));
    }
    if !(0.1..=4.0).contains(&scale) || !scale.is_finite() {
        return Err(Error::InvalidArgument(
            "screenshot scale must be between 0.1 and 4.0".into(),
        ));
    }
    let wayland = state
        .wayland
        .as_deref()
        .ok_or_else(|| Error::Protocol("state has no Wayland display".into()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let status = Command::new("grim")
        .env("XDG_RUNTIME_DIR", &state.run)
        .env("WAYLAND_DISPLAY", wayland)
        .arg("-t")
        .arg(format)
        .arg("-s")
        .arg(scale.to_string())
        .arg(path)
        .status()
        .map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if !status.success() {
        return Err(Error::Protocol(format!(
            "screenshot failed: grim exited with {status}"
        )));
    }
    Ok(())
}
