use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Grant, Resolution, SessionPaths};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub running: bool,
    pub boot_id: String,
    pub session_id: String,
    pub pid: Option<u32>,
    pub pid_start: Option<u64>,
    pub pgid: Option<u32>,
    pub sandbox_pid: Option<u32>,
    pub sandbox_pid_start: Option<u64>,
    pub cgroup: Option<String>,
    pub resolution: Resolution,
    pub gpu: bool,
    pub net: bool,
    #[serde(default)]
    pub allow_32bit: bool,
    #[serde(default)]
    pub strict_home: bool,
    #[serde(default)]
    pub hide_system_paths: bool,
    pub pass_env: Vec<String>,
    pub grants: Vec<Grant>,
    pub paths: SessionPaths,
    pub run: PathBuf,
    pub sway_sock: Option<PathBuf>,
    pub wayland: Option<String>,
    pub log: PathBuf,
}
