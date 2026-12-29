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
    AgentEventKind, AssertSpec, BatchStep, ClipboardEntry, ColorMatch, ColorQuery, DaemonRequest,
    DaemonResponse, ENV_PROMPT_SPEC, HumanControlAction, HumanRequestInfo, ImageFormat, InputPace,
    KeyOp, MarkSpec, PointerOp, PopupInfo, Rect, RegionCropMeta, SampleColor, ScreenshotMeta,
    WaitKind, WatchControl, WatchInput, WatchMessage, WindowInfo, WindowOp,
};
pub use session::{RegisteredSession, SessionPaths, SessionState};
