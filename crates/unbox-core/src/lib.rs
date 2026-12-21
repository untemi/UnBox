#![forbid(unsafe_code)]

//! Pure domain types for UnBox.
//!
//! No processes, mounts, Wayland sockets, or MCP I/O live here.

pub mod config;
pub mod error;
pub mod rpc;
pub mod session;

pub use config::{MountMode, MountSpec, Resolution, SandboxPolicy};
pub use error::{Error, Result};
pub use rpc::{
    BatchStep, DaemonRequest, DaemonResponse, ImageFormat, KeyOp, MarkSpec, PointerOp, Rect,
    SampleColor, ScreenshotMeta, WaitKind, WindowInfo, WindowOp,
};
pub use session::{SessionPaths, SessionState};
