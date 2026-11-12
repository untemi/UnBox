//! Session lifecycle and state.
//!
//! The controller records the bubblewrap monitor and the sandbox child. The
//! child pid is the one whose namespaces live grants join. The state file is
//! the source of truth for a running session and is always written under a
//! lock.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use command_fds::{CommandFdExt, FdMapping};
use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process_group};
use unbox_core::{Error, Grant, Resolution, Result, SessionPaths, SessionState};

use crate::bwrap::{self, SandboxSpec};
use crate::requests;
use crate::seccomp;
use crate::sway::SwayClient;

pub struct StartOptions {
    pub base: PathBuf,
    pub resolution: Resolution,
    pub grants: Vec<Grant>,
    pub gpu: bool,
    pub net: bool,
    pub allow_32bit: bool,
    pub pass_env: Vec<String>,
    pub strict_home: bool,
    pub hide_system_paths: bool,
}

pub struct RestartOptions {
    pub resolution: Option<Resolution>,
    pub gpu: Option<bool>,
    pub net: Option<bool>,
    pub allow_32bit: Option<bool>,
    pub strict_home: Option<bool>,
    pub hide_system_paths: Option<bool>,
}

pub struct SessionLock {
    file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

pub fn lock(base: &Path) -> Result<SessionLock> {
    let path = base.join("session.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| io_error(&path, source))?;
    flock(&file, FlockOperation::LockExclusive).map_err(|source| io_error(&path, source.into()))?;
    Ok(SessionLock { file })
}

pub fn start(options: &StartOptions) -> Result<SessionState> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| Error::InvalidArgument("HOME is not set".into()))?;
    if !options.base.is_absolute() {
        return Err(Error::InvalidArgument(
            "AGENT_SANDBOX_BASE must be absolute".into(),
        ));
    }
    if options.base.starts_with(&home) {
        return Err(Error::InvalidArgument(
            "AGENT_SANDBOX_BASE must be outside HOME".into(),
        ));
    }

    ensure_private_dir(&options.base)?;
    let _lock = lock(&options.base)?;
    if let Some(previous) = load(&options.base)? {
        if is_alive(&previous) {
            return Err(Error::InvalidArgument(
                "session already running; stop it first".into(),
            ));
        }
        cleanup(&options.base, &previous);
    }
    if let Err(error) =
        requests::expire_pending_unlocked(&options.base, "a new sandbox session started")
    {
        eprintln!("warning: could not expire pending access requests: {error}");
    }

    let out_root = options.base.join("out");
    let in_root = options.base.join("in");
    let shots = options.base.join("shots");
    for path in [&out_root, &in_root, &shots] {
        ensure_private_dir(path)?;
    }

    let session_id = new_session_id(&options.base)?;
    let work = options.base.join(&session_id);
    let run = work.join("run");
    let harness = work.join("harness");
    let out = out_root.join(&session_id);
    for path in [&work, &run, &harness, &out] {
        ensure_private_dir(path)?;
    }

    write_file(
        &harness.join("asound.conf"),
        b"pcm.!default { type null }\nctl.!default { type null }\n",
    )?;
    write_file(
        &harness.join("sway.conf"),
        format!("output * resolution {} position 0 0\n", options.resolution).as_bytes(),
    )?;

    let mut grants = Vec::with_capacity(options.grants.len());
    for grant in &options.grants {
        let canonical =
            fs::canonicalize(&grant.path).map_err(|source| io_error(&grant.path, source))?;
        grants.push(
            Grant::new(canonical, grant.mode)?
                .with_guards(grant.guards)
                .with_tmpfs_size_mb(grant.tmpfs_size_mb),
        );
    }

    let filter = seccomp::filter_bytes(options.allow_32bit)?;
    let (filter_reader, mut filter_writer) =
        UnixStream::pair().map_err(|source| io_error(options.base.join("session.json"), source))?;
    filter_writer
        .write_all(&filter)
        .map_err(|source| io_error(&options.base, source))?;
    filter_writer
        .shutdown(std::net::Shutdown::Both)
        .map_err(|source| io_error(&options.base, source))?;
    drop(filter_writer);

    let gpu = options.gpu && crate::gpu::available();
    if options.gpu && !gpu {
        eprintln!("warning: /dev/dri is not usable; starting with the CPU renderer");
    }

    let args = bwrap::build(&SandboxSpec {
        home: &home,
        run: &run,
        out: &out,
        input: &in_root,
        harness: &harness,
        resolution: options.resolution,
        gpu,
        net: options.net,
        pass_env: &options.pass_env,
        grants: &grants,
        strict_home: options.strict_home,
        hide_system_paths: options.hide_system_paths,
        seccomp: true,
    })?;

    let log_path = work.join("sandbox.log");
    let log = File::create(&log_path).map_err(|source| io_error(&log_path, source))?;
    let stdout = log
        .try_clone()
        .map_err(|source| io_error(&log_path, source))?;
    let stderr = log
        .try_clone()
        .map_err(|source| io_error(&log_path, source))?;

    let info_path = work.join("bwrap-info.json");
    let info = File::create(&info_path).map_err(|source| io_error(&info_path, source))?;

    let mut command = Command::new("bwrap");
    command.args(&args);
    command
        .fd_mappings(vec![
            FdMapping {
                parent_fd: filter_reader.into(),
                child_fd: 3,
            },
            FdMapping {
                parent_fd: info.into(),
                child_fd: 4,
            },
        ])
        .map_err(|error| Error::Protocol(format!("could not map startup fds: {error}")))?;
    command.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    command.process_group(0);

    let child = match command.spawn() {
        Ok(child) => child,
        Err(source) => {
            let _ = fs::remove_dir_all(&work);
            return Err(io_error(work, source));
        }
    };
    let pid = child.id();
    let pid_start = read_start_time(pid)
        .ok_or_else(|| Error::Protocol("could not read the sandbox start time".into()))?;

    let sandbox_pid = match wait_for_child_pid(&info_path, pid, pid_start) {
        Ok(child_pid) => child_pid,
        Err(error) => {
            hard_kill(pid);
            let _ = fs::remove_dir_all(&work);
            return Err(error);
        }
    };
    let sandbox_pid_start = read_start_time(sandbox_pid)
        .ok_or_else(|| Error::Protocol("could not read the sandbox child start time".into()))?;

    let (wayland, sway_sock) = match wait_for_sockets(&run, pid, pid_start) {
        Ok(sockets) => sockets,
        Err(error) => {
            hard_kill(pid);
            let _ = fs::remove_dir_all(&work);
            return Err(error);
        }
    };

    let state = SessionState {
        running: true,
        boot_id: boot_id(),
        session_id: session_id.clone(),
        pid: Some(pid),
        pid_start: Some(pid_start),
        pgid: Some(pid),
        sandbox_pid: Some(sandbox_pid),
        sandbox_pid_start: Some(sandbox_pid_start),
        cgroup: None,
        resolution: options.resolution,
        gpu,
        net: options.net,
        allow_32bit: options.allow_32bit,
        strict_home: options.strict_home,
        hide_system_paths: options.hide_system_paths,
        pass_env: options.pass_env.clone(),
        grants,
        paths: SessionPaths {
            base: options.base.clone(),
            work: work.clone(),
            out,
            input: in_root,
            shots,
        },
        run,
        sway_sock: Some(sway_sock),
        wayland: Some(wayland),
        log: log_path,
    };

    if let Err(error) = write_state(&options.base, &state) {
        hard_kill(pid);
        let _ = fs::remove_dir_all(&work);
        return Err(error);
    }
    // Start the AX bridge before user applications. Some toolkits only embed
    // their accessibility tree if the AT-SPI registry is already present.
    if let Err(error) = crate::ax::ensure(&state) {
        eprintln!("warning: accessibility bridge did not start: {error}");
    }
    Ok(state)
}

pub fn restart(base: &Path, options: &RestartOptions) -> Result<SessionState> {
    let previous = load(base)?.ok_or_else(|| Error::NoSession("run unbox start".into()))?;
    if !is_alive(&previous) {
        return Err(Error::NoSession(
            "the recorded session is not running".into(),
        ));
    }
    let grants = previous.grants.clone();
    let pass_env = previous.pass_env.clone();
    stop(base)?;
    start(&StartOptions {
        base: base.to_path_buf(),
        resolution: options.resolution.unwrap_or(previous.resolution),
        grants,
        gpu: options.gpu.unwrap_or(previous.gpu),
        net: options.net.unwrap_or(previous.net),
        allow_32bit: options.allow_32bit.unwrap_or(previous.allow_32bit),
        pass_env,
        strict_home: options.strict_home.unwrap_or(previous.strict_home),
        hide_system_paths: options
            .hide_system_paths
            .unwrap_or(previous.hide_system_paths),
    })
}

pub fn load(base: &Path) -> Result<Option<SessionState>> {
    let path = state_path(base);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(path, source)),
    };
    let state = serde_json::from_slice(&bytes)
        .map_err(|error| Error::Protocol(format!("state file is invalid: {error}")))?;
    Ok(Some(state))
}

pub fn stop(base: &Path) -> Result<bool> {
    if !base.exists() {
        return Ok(false);
    }
    let _lock = lock(base)?;
    if let Err(error) = requests::expire_pending_unlocked(base, "sandbox stopped before approval") {
        eprintln!("warning: could not expire pending access requests: {error}");
    }
    let Some(state) = load(base)? else {
        return Ok(false);
    };
    if state.boot_id == boot_id() && session_alive(&state) {
        if let Some(pgid) = state.pgid
            && let Some(group) = Pid::from_raw(pgid as i32)
        {
            let _ = kill_process_group(group, Signal::TERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && session_alive(&state) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if session_alive(&state) {
            hard_kill_known(&state);
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && session_alive(&state) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if session_alive(&state) {
            return Err(Error::Protocol(
                "sandbox processes did not exit; state kept for recovery".into(),
            ));
        }
    }
    cleanup(base, &state);
    Ok(true)
}

pub fn set_resolution(base: &Path, resolution: Resolution) -> Result<SessionState> {
    let _lock = lock(base)?;
    let Some(mut state) = load(base)? else {
        return Err(Error::NoSession("run unbox start".into()));
    };
    if !is_alive(&state) {
        return Err(Error::NoSession(
            "the recorded session is not running".into(),
        ));
    }
    let socket = state
        .sway_sock
        .clone()
        .ok_or_else(|| Error::Protocol("state has no Sway socket".into()))?;
    SwayClient::connect(socket)
        .map_err(|error| Error::Protocol(error.to_string()))?
        .output_resolution(resolution.width, resolution.height)
        .map_err(|error| Error::Protocol(error.to_string()))?;
    state.resolution = resolution;
    write_state(base, &state)?;
    Ok(state)
}

pub fn is_alive(state: &SessionState) -> bool {
    state.boot_id == boot_id() && session_alive(state)
}

fn session_alive(state: &SessionState) -> bool {
    pid_alive(state.pid, state.pid_start) || pid_alive(state.sandbox_pid, state.sandbox_pid_start)
}

fn pid_alive(pid: Option<u32>, start: Option<u64>) -> bool {
    match (pid, start) {
        (Some(pid), Some(start)) => process_alive(pid, start),
        _ => false,
    }
}

pub fn state_path(base: &Path) -> PathBuf {
    base.join("session.json")
}

pub(crate) fn write_state(base: &Path, state: &SessionState) -> Result<()> {
    let path = state_path(base);
    let temporary = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|source| io_error(&temporary, source))?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| Error::Protocol(format!("could not encode state: {error}")))?;
    file.write_all(&bytes)
        .map_err(|source| io_error(&temporary, source))?;
    file.sync_all()
        .map_err(|source| io_error(&temporary, source))?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
        .map_err(|source| io_error(&temporary, source))?;
    fs::rename(&temporary, &path).map_err(|source| io_error(&path, source))?;
    Ok(())
}

fn cleanup(base: &Path, state: &SessionState) {
    let _ = fs::remove_dir_all(&state.paths.work);
    let _ = fs::remove_file(state_path(base));
}

fn wait_for_child_pid(info: &Path, pid: u32, start: u64) -> Result<u32> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(bytes) = fs::read(info)
            && !bytes.is_empty()
        {
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
                Error::Protocol(format!("bubblewrap info file is invalid: {error}"))
            })?;
            if let Some(child) = value.get("child-pid").and_then(serde_json::Value::as_u64) {
                return u32::try_from(child)
                    .map_err(|_| Error::Protocol("bubblewrap child pid is out of range".into()));
            }
            return Err(Error::Protocol(
                "bubblewrap info file has no child-pid".into(),
            ));
        }
        if !process_alive(pid, start) {
            return Err(Error::Protocol("sandbox exited during startup".into()));
        }
        if Instant::now() >= deadline {
            return Err(Error::Protocol(
                "timed out waiting for the bubblewrap child pid".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_sockets(run: &Path, pid: u32, start: u64) -> Result<(String, PathBuf)> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(entries) = fs::read_dir(run) {
            let mut wayland = None;
            let mut sway = None;
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if !file_type.is_socket() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("wayland-") {
                    wayland = Some(name);
                } else if name.starts_with("sway-ipc.") && name.ends_with(".sock") {
                    sway = Some(entry.path());
                }
            }
            if let (Some(wayland), Some(sway)) = (wayland, sway) {
                return Ok((wayland, sway));
            }
        }
        if !process_alive(pid, start) {
            return Err(Error::Protocol(
                "sandbox exited before creating its sockets".into(),
            ));
        }
        if Instant::now() >= deadline {
            return Err(Error::Protocol(
                "timed out waiting for the sandbox sockets".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn hard_kill(pgid: u32) {
    if let Some(group) = Pid::from_raw(pgid as i32) {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

fn hard_kill_known(state: &SessionState) {
    if let Some(pgid) = state.pgid
        && let Some(group) = Pid::from_raw(pgid as i32)
        && test_kill_process_group(group).is_ok()
    {
        let _ = kill_process_group(group, Signal::KILL);
    }
    for (pid, start) in [
        (state.pid, state.pid_start),
        (state.sandbox_pid, state.sandbox_pid_start),
    ] {
        if let (Some(pid), Some(start)) = (pid, start)
            && process_alive(pid, start)
            && let Some(pid) = Pid::from_raw(pid as i32)
        {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

pub(crate) fn process_alive(pid: u32, start: u64) -> bool {
    read_start_time(pid).is_some_and(|value| value == start)
}

fn read_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    if matches!(fields.first(), Some(&"Z" | &"X")) {
        return None;
    }
    fields.get(19)?.parse().ok()
}

pub(crate) fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|value| value.trim().to_string())
        .unwrap_or_default()
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(Error::InvalidArgument(format!(
            "path must not be a symlink: {}",
            path.display()
        )));
    }
    fs::create_dir_all(path).map_err(|source| io_error(path, source))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|source| io_error(path, source))?;
    Ok(())
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes).map_err(|source| io_error(path, source))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|source| io_error(path, source))
}

fn new_session_id(base: &Path) -> Result<String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100 {
        let candidate = format!("session-{nanos:x}-{attempt}");
        let path = base.join(&candidate);
        match fs::create_dir(&path) {
            Ok(()) => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                    .map_err(|source| io_error(&path, source))?;
                return Ok(candidate);
            }
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(io_error(path, source)),
        }
    }
    Err(Error::Protocol("could not allocate a session id".into()))
}

fn io_error(path: impl AsRef<Path>, source: io::Error) -> Error {
    Error::Io {
        path: path.as_ref().to_path_buf(),
        source,
    }
}

impl std::fmt::Debug for StartOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartOptions")
            .field("base", &self.base)
            .field("resolution", &self.resolution)
            .field("grants", &self.grants)
            .field("gpu", &self.gpu)
            .field("net", &self.net)
            .field("allow_32bit", &self.allow_32bit)
            .field("pass_env", &self.pass_env)
            .field("strict_home", &self.strict_home)
            .field("hide_system_paths", &self.hide_system_paths)
            .finish()
    }
}
