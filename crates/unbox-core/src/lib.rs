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
    AccessPromptDecision, AccessPromptResult, AccessPromptSpec, AfterAction, AgentEvent,
    AgentEventKind, AssertSpec, BatchStep, DaemonRequest, DaemonResponse, ENV_PROMPT_SPEC,
    ImageFormat, InputPace, KeyOp, MarkSpec, PointerOp, PopupInfo, Rect, SampleColor,
    ScreenshotMeta, WaitKind, WatchControl, WatchMessage, WindowInfo, WindowOp,
};
pub use session::{RegisteredSession, SessionPaths, SessionState};
