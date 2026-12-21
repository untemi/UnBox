use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Resolution, SandboxPolicy};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPaths {
    pub base: PathBuf,
    pub work: PathBuf,
    pub home: PathBuf,
    pub tmp: PathBuf,
    pub cow: PathBuf,
    pub input: PathBuf,
    pub out: PathBuf,
    pub shots: PathBuf,
    pub ctl_sock: PathBuf,
    pub wayland_sock: PathBuf,
    pub state_file: PathBuf,
    pub log_file: PathBuf,
}

impl SessionPaths {
    pub fn for_session(base: &Path, session_id: &str) -> Self {
        let work = base.join(session_id);
        Self {
            base: base.to_path_buf(),
            home: work.join("home"),
            tmp: work.join("tmp"),
            cow: work.join("cow"),
            input: base.join("in"),
            out: work.join("out"),
            shots: base.join("shots"),
            ctl_sock: work.join("ctl.sock"),
            wayland_sock: work.join("wayland-0"),
            state_file: base.join("session.json"),
            log_file: work.join("daemon.log"),
            work,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    pub session_id: String,
    pub boot_id: String,
    pub daemon_pid: u32,
    pub daemon_start: u64,
    pub resolution: Resolution,
    pub policy: SandboxPolicy,
    pub paths: SessionPaths,
}
