#![forbid(unsafe_code)]

pub mod approval;
pub mod audit;
pub mod ax;
pub mod bwrap;
pub mod capture;
pub mod clipboard;
pub mod gpu;
pub mod grants;
pub mod input;
pub mod notify;
pub mod process;
pub mod requests;
pub mod seccomp;
pub mod session;
pub mod sway;

pub fn base() -> std::path::PathBuf {
    std::env::var_os("AGENT_SANDBOX_BASE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/opencode/agent-sandbox"))
}
