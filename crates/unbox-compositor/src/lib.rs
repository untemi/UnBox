#![forbid(unsafe_code)]

//! Embedded headless Wayland compositor and session controller for UnBox 2.0.
//!
//! Powered by Smithay with hardware headless GLES + `zwp_linux_dmabuf_v1`
//! (automatically falling back to Pixman software rendering):
//! - Zero external display binaries (no sway, grim, convert, import, wl-copy, xdotool, xkbcli)
//! - Direct in-memory framebuffer capture with pure-Rust PNG/JPEG + grid/mark overlays
//! - Direct pointer, keyboard, and clipboard delivery
//! - Exact client PID tracking via Wayland `SO_PEERCRED`
//! - Host-only Unix RPC socket (`ctl.sock`, mode 0600) never exposed inside the sandbox

use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

pub mod access;
pub mod capture;
pub mod daemon;
pub mod keys;
pub mod session;
pub mod state;
pub mod watch;

/// Probe whether the host has a usable DRM GPU device node under `/dev/dri`.
pub fn gpu_available() -> bool {
    gpu_available_at(Path::new("/dev/dri"))
}

fn gpu_available_at(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("renderD") || name.starts_with("card")) {
            return false;
        }
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if !file_type.is_char_device() {
            return false;
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path())
            .is_ok()
    })
}

/// Verify the embedded Smithay Pixman software renderer initializes cleanly.
pub fn probe_renderer() -> unbox_core::Result<()> {
    smithay::backend::renderer::pixman::PixmanRenderer::new()
        .map(|_| ())
        .map_err(|err| unbox_core::Error::Protocol(format!("PixmanRenderer init failed: {err}")))
}

/// Verify headless hardware GLES (`EGL_EXT_platform_device`) initializes cleanly.
pub fn probe_gles_renderer() -> std::result::Result<Option<PathBuf>, String> {
    unbox_sys::create_headless_gles_renderer().map(|g| g.render_node)
}
