#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ax_unavailable: {0}")]
    Unavailable(String),
    #[error("ax protocol: {0}")]
    Protocol(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
