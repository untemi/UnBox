use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid_args: {0}")]
    InvalidArgument(String),

    #[error("no_session: {0}")]
    NoSession(String),

    #[error("window_not_found: {0}")]
    WindowNotFound(String),

    #[error("timed_out: {0}")]
    Timeout(String),

    #[error("no_change: {0}")]
    NoChange(String),

    #[error("assertion_failed: {0}")]
    AssertionFailed(String),

    #[error("human_in_control: {0}")]
    HumanInControl(String),

    #[error("sandbox_error: {0}")]
    Sandbox(String),

    #[error("protocol_error: {0}")]
    Protocol(String),

    #[error("io_error: {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArgument(_) => "invalid_args",
            Self::NoSession(_) => "no_session",
            Self::WindowNotFound(_) => "window_not_found",
            Self::Timeout(_) => "timed_out",
            Self::NoChange(_) => "no_change",
            Self::AssertionFailed(_) => "assertion_failed",
            Self::HumanInControl(_) => "human_in_control",
            Self::Sandbox(_) => "sandbox_error",
            Self::Protocol(_) => "protocol_error",
            Self::Io { .. } => "io_error",
        }
    }
}
