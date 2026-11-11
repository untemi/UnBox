//! Sandbox process inspection.
//!
//! These helpers only act on pids whose pid namespace matches the recorded
//! sandbox. Host processes in other namespaces are ignored.

use std::fs::{self, File};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{CWD, Mode, OFlags, openat};
use rustix::process::{Pid, Signal, kill_process};
use unbox_core::{Error, Result, SessionState};

pub fn sandbox_namespace(state: &SessionState) -> Option<PathBuf> {
    let pid = state.sandbox_pid?;
    fs::read_link(format!("/proc/{pid}/ns/pid")).ok()
}

pub fn pid_namespace(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/ns/pid")).ok()
}

pub fn is_sandbox_pid(state: &SessionState, pid: u32) -> bool {
    sandbox_namespace(state)
        .is_some_and(|namespace| pid_namespace(pid).as_ref() == Some(&namespace))
}

pub fn sandbox_processes(state: &SessionState) -> Vec<u32> {
    let Some(namespace) = sandbox_namespace(state) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid_namespace(pid).as_ref() == Some(&namespace) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

pub fn terminate(state: &SessionState, pid: u32) -> Result<bool> {
    if pid <= 1 || state.pid == Some(pid) || state.sandbox_pid == Some(pid) {
        return Err(Error::InvalidArgument(
            "refusing to signal the session controller or sandbox init".into(),
        ));
    }
    if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
        return Ok(false);
    }
    if !is_sandbox_pid(state, pid) {
        return Err(Error::InvalidArgument(format!(
            "pid {pid} is not in this sandbox"
        )));
    }
    let target = Pid::from_raw(pid as i32)
        .ok_or_else(|| Error::InvalidArgument("pid is out of range".into()))?;
    let _ = kill_process(target, Signal::TERM);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = kill_process(target, Signal::KILL);
    Ok(true)
}

pub fn host_pid(state: &SessionState, ns_pid: u32) -> Option<u32> {
    if ns_pid == 0 {
        return None;
    }
    sandbox_processes(state)
        .into_iter()
        .find(|pid| ns_pids(*pid).contains(&ns_pid))
}

pub fn read_cmdline(pid: u32) -> String {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .replace('\0', " ")
                .trim()
                .to_string()
        })
        .unwrap_or_default()
}

pub fn is_infrastructure(pid: u32) -> bool {
    let command = read_cmdline(pid).to_lowercase();
    command.is_empty()
        || command.contains("sway")
        || command.contains("dbus-daemon")
        || command.contains("dbus-run-session")
        || command.contains("internal-axbridge")
        || command.contains("xdg-dbus-proxy")
}

pub fn open_in_root(pid: u32, path: &str) -> Option<File> {
    if !path.starts_with('/') || path == "/" || path.split('/').any(|part| part == "..") {
        return None;
    }
    let full = format!("/proc/{pid}/root{path}");
    let fd = openat(
        CWD,
        full.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(fd);
    file.metadata().ok()?.is_file().then_some(file)
}

pub fn ns_pids(pid: u32) -> Vec<u32> {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return Vec::new();
    };
    for line in status.lines() {
        if let Some(values) = line.strip_prefix("NSpid:") {
            return values
                .split_whitespace()
                .filter_map(|value| value.parse().ok())
                .collect();
        }
    }
    Vec::new()
}
