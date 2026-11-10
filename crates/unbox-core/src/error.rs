use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("no session: {0}")]
    NoSession(String),
    #[error("session already running: {0}")]
    AlreadyRunning(String),
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("the user denied the access request")]
    ApprovalDenied { reason: Option<String> },
    #[error("the access request timed out")]
    ApprovalTimedOut,
    #[error("another approval dialog is already open")]
    ApprovalBusy,
    #[error("the approval dialog is unavailable: {0}")]
    ApprovalUnavailable(String),
}

pub type Result<T> = std::result::Result<T, Error>;
