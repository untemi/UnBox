#![forbid(unsafe_code)]

//! Built-in Linux kernel sandbox for UnBox 2.0.
//!
//! Zero external binaries (no `bwrap`). Combines:
//! - Linux namespaces: user, mount, PID, IPC, UTS, and (by default) network
//! - `pivot_root` into a fresh read-only root view with invisible host `$HOME`
//! - Declarative `--ro`, `--cow` (overlayfs), and `--rw` (with write guards)
//! - Landlock LSM filesystem allowlist
//! - Hand-built cBPF seccomp filter (kills non-native ABIs and x32)
//! - Resource limits (`RLIMIT_NPROC`, `RLIMIT_CORE=0`) and `PR_SET_PDEATHSIG`

pub mod flatpak;
pub mod landlock_policy;
pub mod ns;
pub mod seccomp;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use unbox_core::{SandboxPolicy, SessionPaths};

pub const ENV_SPEC: &str = "UNBOX_SANDBOX_SPEC";

/// Paths guarded read-only inside `--rw` host mounts by default so a model
/// cannot plant persistent git hooks, direnv scripts, or IDE tasks.
pub const WRITE_GUARDS: &[&str] = &[".git/hooks", ".git/config", ".envrc", ".vscode", ".idea"];

/// Full specification passed from the host daemon into `unbox internal-sandbox`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub command: String,
    pub cwd: Option<String>,
    pub host_home: PathBuf,
    pub paths: SessionPaths,
    pub policy: SandboxPolicy,
    #[serde(default)]
    pub x11_display: Option<u32>,
    #[serde(default)]
    pub x11_socket: Option<PathBuf>,
}
