use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPaths {
    pub base: PathBuf,
    pub work: PathBuf,
    pub out: PathBuf,
    pub input: PathBuf,
    pub shots: PathBuf,
}
