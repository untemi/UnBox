use serde::{Deserialize, Serialize};

use crate::{Grant, Resolution, SessionPaths};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub running: bool,
    pub pid: Option<u32>,
    pub resolution: Resolution,
    pub gpu: bool,
    pub net: bool,
    pub pass_env: Vec<String>,
    pub grants: Vec<Grant>,
    pub paths: SessionPaths,
}
