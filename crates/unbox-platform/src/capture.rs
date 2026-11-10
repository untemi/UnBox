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

#[derive(Debug, Clone, Copy)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub fn shot_path(state: &SessionState, format: &str) -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    state.paths.shots.join(format!("shot-{millis}.{format}"))
}

pub fn capture(
    state: &SessionState,
    format: &str,
    scale: f32,
    quality: u8,
    region: Option<Region>,
) -> Result<Vec<u8>> {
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
    if !(1..=100).contains(&quality) {
        return Err(Error::InvalidArgument(
            "screenshot quality must be between 1 and 100".into(),
        ));
    }
    if let Some(region) = region {
        if region.width == 0 || region.height == 0 || region.x < 0 || region.y < 0 {
            return Err(Error::InvalidArgument(
                "screenshot region must have a positive size".into(),
            ));
        }
        if region.x as u64 + region.width as u64 > state.resolution.width as u64
            || region.y as u64 + region.height as u64 > state.resolution.height as u64
        {
            return Err(Error::InvalidArgument(
                "screenshot region must be inside the screen".into(),
            ));
        }
    }
    let wayland = state
        .wayland
        .as_deref()
        .ok_or_else(|| Error::Protocol("state has no Wayland display".into()))?;
    let mut command = Command::new("grim");
    command
        .env("XDG_RUNTIME_DIR", &state.run)
        .env("WAYLAND_DISPLAY", wayland)
        .arg("-t")
        .arg(format)
        .arg("-s")
        .arg(scale.to_string());
    if format == "jpeg" {
        command.arg("-q").arg(quality.to_string());
    }
    if let Some(region) = region {
        command.arg("-g").arg(format!(
            "{},{} {}x{}",
            region.x, region.y, region.width, region.height
        ));
    }
    command.arg("-");
    let output = command.output().map_err(|source| Error::Io {
        path: state.paths.shots.clone(),
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Protocol(format!(
            "screenshot failed: grim exited with {}",
            output.status
        )));
    }
    if output.stdout.is_empty() {
        return Err(Error::Protocol(
            "screenshot failed: grim returned no data".into(),
        ));
    }
    Ok(output.stdout)
}

pub fn screenshot(
    state: &SessionState,
    path: &Path,
    format: &str,
    scale: f32,
    quality: u8,
    region: Option<Region>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let bytes = capture(state, format, scale, quality, region)?;
    fs::write(path, bytes).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}
