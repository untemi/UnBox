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
            out: base.join("out"),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub boot_id: String,
    pub daemon_pid: u32,
    pub daemon_start: u64,
    pub resolution: Resolution,
    pub policy: SandboxPolicy,
    pub paths: SessionPaths,
}

impl SessionState {
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.session_id)
    }
}

/// Entry stored in the user-private host session registry so CLI tools such as
/// `unbox watch` and `unbox sessions` can discover all active sessions across
/// custom `--base` / `UNBOX_BASE` directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredSession {
    pub state: SessionState,
    pub started_at_ms: u64,
}
