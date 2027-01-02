//! Host-side session lifecycle and daemon RPC client.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use unbox_core::{
    DaemonRequest, DaemonResponse, Error, RegisteredSession, Resolution, Result, SandboxPolicy,
    SessionPaths, SessionState, WaitKind,
};

pub const ENV_DAEMON_CONFIG: &str = "UNBOX_DAEMON_CONFIG";
pub const ENV_REGISTRY_DIR: &str = "UNBOX_REGISTRY_DIR";

pub fn default_base() -> PathBuf {
    if let Some(custom) = std::env::var_os("UNBOX_BASE") {
        return PathBuf::from(custom);
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/unbox-{uid}"))
}

/// Directory storing user-private (`0700`) metadata files for every running
/// UnBox session across the host.
pub fn registry_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os(ENV_REGISTRY_DIR)
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        let p = PathBuf::from(xdg);
        if p.is_absolute() && p.is_dir() {
            return p.join("unbox-sessions");
        }
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/unbox-sessions-{uid}"))
}

/// Register a newly started session in the host-wide user-private registry.
pub fn register_session(state: &SessionState) {
    let dir = registry_dir();
    let _ = register_session_in(&dir, state);
}

fn register_session_in(dir: &Path, state: &SessionState) -> Result<()> {
    ensure_private_dir(dir)?;
    let safe_id = sanitize_registry_filename(&state.session_id);
    let path = dir.join(format!("{safe_id}.json"));
    let started_at_ms = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RegisteredSession>(&bytes).ok())
        .filter(|existing| existing.started_at_ms > 0)
        .map(|existing| existing.started_at_ms)
        .unwrap_or_else(now_epoch_ms);
    let entry = RegisteredSession {
        state: state.clone(),
        started_at_ms,
    };
    let tmp = dir.join(format!(".{safe_id}.{}.tmp", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|source| io_err(&tmp, source))?;
    let bytes = serde_json::to_vec_pretty(&entry)
        .map_err(|err| Error::Protocol(format!("encode registry entry: {err}")))?;
    f.write_all(&bytes).map_err(|source| io_err(&tmp, source))?;
    f.sync_all().map_err(|source| io_err(&tmp, source))?;
    fs::rename(&tmp, &path).map_err(|source| io_err(&path, source))?;
    Ok(())
}

/// Remove a session from the host-wide user-private registry.
pub fn unregister_session(session_id: &str) {
    let dir = registry_dir();
    unregister_session_in(&dir, session_id);
}

fn unregister_session_in(dir: &Path, session_id: &str) {
    let safe_id = sanitize_registry_filename(session_id);
    let _ = fs::remove_file(dir.join(format!("{safe_id}.json")));
}

/// Discover all currently live UnBox sessions across the host, pruning any
/// stale registry entries whose daemon PID is dead or socket is gone.
pub fn discover_sessions(extra_bases: &[PathBuf]) -> Vec<RegisteredSession> {
    let dir = registry_dir();
    let mut bases = Vec::with_capacity(extra_bases.len() + 1);
    bases.extend(extra_bases.iter().cloned());
    bases.push(default_base());
    discover_sessions_in(&dir, &bases)
}

fn discover_sessions_in(dir: &Path, fallback_bases: &[PathBuf]) -> Vec<RegisteredSession> {
    let mut found: Vec<RegisteredSession> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut seen_socks = std::collections::HashSet::new();

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let parsed = serde_json::from_slice::<RegisteredSession>(&bytes).or_else(|_| {
                serde_json::from_slice::<SessionState>(&bytes).map(|state| RegisteredSession {
                    state,
                    started_at_ms: 0,
                })
            });
            let Ok(reg) = parsed else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if is_alive(&reg.state) && reg.state.paths.ctl_sock.exists() {
                if seen_ids.insert(reg.state.session_id.clone())
                    && seen_socks.insert(reg.state.paths.ctl_sock.clone())
                {
                    found.push(reg);
                }
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }

    for base in fallback_bases {
        if let Ok(Some(state)) = load(base)
            && is_alive(&state)
            && state.paths.ctl_sock.exists()
            && seen_ids.insert(state.session_id.clone())
            && seen_socks.insert(state.paths.ctl_sock.clone())
        {
            found.push(RegisteredSession {
                state,
                started_at_ms: 0,
            });
        }
    }

    found.sort_by(|a, b| {
        a.started_at_ms
            .cmp(&b.started_at_ms)
            .then_with(|| a.state.session_id.cmp(&b.state.session_id))
    });
    found
}

fn sanitize_registry_filename(session_id: &str) -> String {
    session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct SessionLock {
    file: File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

/// Exclusive kernel `flock` lease held by one `unbox mcp` process for its
/// lifetime. If another live MCP server already holds the preferred base, a
/// fresh isolated base under `<preferred_base>/agents/mcp-<pid>` is leased so
/// parallel agents never share, hijack, or stop each other's sessions.
pub struct McpLease {
    pub base: PathBuf,
    pub isolated: bool,
    file: File,
}

impl Drop for McpLease {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

fn try_lock_mcp_base(base: &Path) -> Result<Option<File>> {
    ensure_private_dir(base)?;
    let path = base.join("mcp-owner.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| io_err(&path, source))?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(err) => Err(io_err(&path, err.into())),
    }
}

/// Look up a currently live session across the host by exact `session_id`
/// (never prefix or display name). Used for explicit capability-token attach.
pub fn find_live_by_exact_id(
    session_id: &str,
    extra_bases: &[PathBuf],
) -> Option<RegisteredSession> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    discover_sessions(extra_bases)
        .into_iter()
        .find(|reg| reg.state.session_id == trimmed)
}

/// Return true if `base` currently hosts a live UnBox compositor daemon.
pub fn has_live_session(base: &Path) -> bool {
    load(base)
        .ok()
        .flatten()
        .is_some_and(|st| is_alive(&st) && st.paths.ctl_sock.exists())
}

/// Acquire an exclusive MCP lease on `preferred_base`, or automatically
/// allocate a dedicated isolated sub-base if another live MCP server owns
/// `preferred_base`, a live daemon is running there, or `session.lock` is
/// actively held by a concurrent `start`/`stop`.
pub fn acquire_mcp_lease(preferred_base: &Path) -> Result<McpLease> {
    if !has_live_session(preferred_base)
        && let Some(file) = try_lock_mcp_base(preferred_base)?
    {
        if let Some(_session_guard) = try_lock_session(preferred_base)?
            && !has_live_session(preferred_base)
        {
            return Ok(McpLease {
                base: preferred_base.to_path_buf(),
                isolated: false,
                file,
            });
        }
        let _ = flock(&file, FlockOperation::Unlock);
    }
    acquire_isolated_mcp_lease(preferred_base)
}

/// Always allocate and lock a dedicated isolated sub-base under
/// `<preferred_base>/agents/mcp-<pid>[-N]` (or a short `/tmp/unbox-m-<uid>`
/// fallback to stay below Linux `SUN_LEN`). Used both when another MCP server
/// or live daemon occupies `preferred_base` and when a single shared MCP
/// server hosts multiple concurrent agent sessions.
pub fn acquire_isolated_mcp_lease(preferred_base: &Path) -> Result<McpLease> {
    // Keep Unix domain socket paths (<base>/<session_id>/wayland-0) safely
    // under Linux SUN_LEN (107 bytes + NUL). With 26-char `s-<24 hex>` IDs
    // plus `/wayland-0` (10 bytes), capping the base at 66 bytes keeps the
    // full socket path <= 103 bytes.
    const MAX_ISOLATED_BASE_LEN: usize = 66;
    let pid = std::process::id();
    let preferred_agents = preferred_base.join("agents");
    let agents_dir = if preferred_agents
        .join(format!("mcp-{pid}-999"))
        .as_os_str()
        .len()
        <= MAX_ISOLATED_BASE_LEN
    {
        preferred_agents
    } else {
        let uid = rustix::process::getuid().as_raw();
        PathBuf::from(format!("/tmp/unbox-m-{uid}"))
    };
    ensure_private_dir(&agents_dir)?;
    for suffix in 0u32..1024 {
        let name = if suffix == 0 {
            format!("mcp-{pid}")
        } else {
            format!("mcp-{pid}-{suffix}")
        };
        let candidate = agents_dir.join(name);
        if has_live_session(&candidate) {
            continue;
        }
        if let Some(file) = try_lock_mcp_base(&candidate)? {
            if let Some(_session_guard) = try_lock_session(&candidate)?
                && !has_live_session(&candidate)
            {
                return Ok(McpLease {
                    base: candidate,
                    isolated: true,
                    file,
                });
            }
            let _ = flock(&file, FlockOperation::Unlock);
        }
    }
    Err(Error::Protocol(
        "failed to allocate isolated MCP session lease".into(),
    ))
}

static SPAWNED_DAEMONS: OnceLock<Mutex<Vec<Child>>> = OnceLock::new();

fn spawned_daemons() -> &'static Mutex<Vec<Child>> {
    SPAWNED_DAEMONS.get_or_init(|| Mutex::new(Vec::new()))
}

fn track_daemon_child(child: Child) {
    if let Ok(mut list) = spawned_daemons().lock() {
        list.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        list.push(child);
    }
}

/// Non-blockingly reap any exited `internal-daemon` children spawned by this
/// process so long-lived `unbox mcp` servers never accumulate `<defunct>`
/// zombie daemons across session restarts.
pub fn reap_daemon_children() {
    if let Ok(mut list) = spawned_daemons().lock() {
        list.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }
}

pub fn lock(base: &Path) -> Result<SessionLock> {
    ensure_private_dir(base)?;
    let path = base.join("session.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| io_err(&path, source))?;
    flock(&file, FlockOperation::LockExclusive).map_err(|source| io_err(&path, source.into()))?;
    Ok(SessionLock { file })
}

fn try_lock_session(base: &Path) -> Result<Option<SessionLock>> {
    ensure_private_dir(base)?;
    let path = base.join("session.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| io_err(&path, source))?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(SessionLock { file })),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(err) => Err(io_err(&path, err.into())),
    }
}

pub fn start(base: &Path, resolution: Resolution, policy: SandboxPolicy) -> Result<SessionState> {
    start_named(base, resolution, policy, None)
}

pub fn start_named(
    base: &Path,
    resolution: Resolution,
    policy: SandboxPolicy,
    name: Option<&str>,
) -> Result<SessionState> {
    let clean_name = name.and_then(|raw| {
        let s: String = raw
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(32)
            .collect();
        let trimmed = s.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });
    let host_home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| Error::InvalidArgument("HOME is not set".into()))?;
    let host_home = fs::canonicalize(&host_home).map_err(|source| io_err(&host_home, source))?;

    if !base.is_absolute() {
        return Err(Error::InvalidArgument("base path must be absolute".into()));
    }

    let _lock = lock(base)?;

    if let Some(existing) = load(base)? {
        if is_alive(&existing) {
            return Err(Error::InvalidArgument(
                "session already running; stop it first".into(),
            ));
        }
        cleanup(base, &existing);
    }

    // Validate all declared mount sources exist up front.
    let mut validated_policy = policy;
    for m in &mut validated_policy.mounts {
        let canonical = fs::canonicalize(&m.source).map_err(|source| io_err(&m.source, source))?;
        if canonical == Path::new("/") {
            return Err(Error::InvalidArgument("cannot mount '/'".into()));
        }
        if m.mode == unbox_core::MountMode::Rw && canonical == host_home {
            return Err(Error::InvalidArgument(
                "refusing to mount entire $HOME as rw; mount a specific subdirectory instead"
                    .into(),
            ));
        }
        m.source = canonical;
    }

    let session_id = alloc_session_id();
    let paths = SessionPaths::for_session(base, &session_id);
    for dir in [
        &paths.work,
        &paths.home,
        &paths.tmp,
        &paths.cow,
        &paths.input,
        &paths.out,
        &paths.shots,
    ] {
        ensure_private_dir(dir)?;
    }

    let log_file =
        File::create(&paths.log_file).map_err(|source| io_err(&paths.log_file, source))?;
    let log_err = log_file
        .try_clone()
        .map_err(|source| io_err(&paths.log_file, source))?;

    let daemon_payload = serde_json::json!({
        "session_id": session_id,
        "host_home": host_home,
        "resolution": resolution,
        "policy": validated_policy,
        "paths": paths,
    });
    let payload_str = serde_json::to_string(&daemon_payload)
        .map_err(|err| Error::Protocol(format!("encode daemon config: {err}")))?;

    let exe =
        unbox_sandbox::ns::current_exe_path().map_err(|err| Error::Protocol(err.to_string()))?;
    let mut cmd = Command::new(&exe);
    cmd.arg("internal-daemon")
        .env(ENV_DAEMON_CONFIG, payload_str)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .process_group(0);
    let mut child = cmd.spawn().map_err(|source| io_err(&exe, source))?;

    let daemon_pid = child.id();
    let Some(daemon_start) = read_start_time(daemon_pid) else {
        let _ = child.wait();
        let log = fs::read_to_string(&paths.log_file).unwrap_or_default();
        let _ = fs::remove_dir_all(&paths.work);
        let detail = if log.trim().is_empty() {
            "daemon exited immediately during startup".to_string()
        } else {
            format!("daemon exited immediately during startup: {}", log.trim())
        };
        return Err(Error::Protocol(detail));
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = Instant::now();
        let ping_timeout = deadline
            .saturating_duration_since(now)
            .clamp(Duration::from_millis(50), Duration::from_millis(500));
        if paths.ctl_sock.exists()
            && paths.wayland_sock.exists()
            && matches!(
                send_to_socket_with_timeout(
                    &paths.ctl_sock,
                    &DaemonRequest::Ping,
                    ping_timeout,
                    ping_timeout,
                ),
                Ok(DaemonResponse::Ok { .. })
            )
        {
            break;
        }
        if !process_alive(daemon_pid, daemon_start) {
            let _ = child.wait();
            let log = fs::read_to_string(&paths.log_file).unwrap_or_default();
            let _ = fs::remove_dir_all(&paths.work);
            return Err(Error::Protocol(format!(
                "compositor daemon exited during startup: {}",
                log.trim()
            )));
        }
        if Instant::now() >= deadline {
            let _ = kill_process_group_or_pid(daemon_pid, Signal::KILL);
            let _ = child.wait();
            let _ = fs::remove_dir_all(&paths.work);
            return Err(Error::Timeout(
                "timed out waiting for compositor daemon".into(),
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }

    let state = SessionState {
        session_id,
        name: clean_name,
        boot_id: boot_id().to_string(),
        daemon_pid,
        daemon_start,
        resolution,
        policy: validated_policy,
        paths,
    };
    if let Err(err) = write_state(base, &state) {
        let _ = kill_process_group_or_pid(daemon_pid, Signal::KILL);
        let _ = child.wait();
        let _ = fs::remove_dir_all(&state.paths.work);
        return Err(err);
    }
    track_daemon_child(child);
    register_session(&state);
    Ok(state)
}

pub fn stop(base: &Path) -> Result<bool> {
    if !base.exists() {
        return Ok(false);
    }
    let _lock = lock(base)?;
    let Some(state) = load(base)? else {
        return Ok(false);
    };

    if is_alive(&state) {
        let _ = send_to_socket_with_timeout(
            &state.paths.ctl_sock,
            &DaemonRequest::Shutdown,
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && is_alive(&state) {
            reap_daemon_children();
            thread::sleep(Duration::from_millis(10));
        }
        if is_alive(&state) {
            let _ = kill_pid(state.daemon_pid, Signal::TERM);
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && is_alive(&state) {
                reap_daemon_children();
                thread::sleep(Duration::from_millis(10));
            }
        }
        if is_alive(&state) {
            let _ = kill_process_group_or_pid(state.daemon_pid, Signal::KILL);
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline && is_alive(&state) {
                reap_daemon_children();
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    reap_daemon_children();
    cleanup(base, &state);
    Ok(true)
}

pub fn load(base: &Path) -> Result<Option<SessionState>> {
    let path = base.join("session.json");
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err(&path, source)),
    };
    let state: SessionState = serde_json::from_slice(&bytes)
        .map_err(|err| Error::Protocol(format!("invalid session state: {err}")))?;
    Ok(Some(state))
}

/// Persist an updated human-approved policy into `session.json` and refresh the
/// host-wide session registry for a live session.
pub fn update_policy(base: &Path, policy: &SandboxPolicy) -> Result<()> {
    update_policy_inner(base, None, policy)
}

/// Non-blockingly persist an updated human-approved policy for a specific
/// `session_id` from inside the daemon. Never blocks indefinitely on
/// `session.lock`, preventing AB-BA deadlocks with a concurrent `stop()`.
pub fn update_policy_for_session(
    base: &Path,
    expected_session_id: &str,
    policy: &SandboxPolicy,
) -> Result<()> {
    update_policy_inner(base, Some(expected_session_id), policy)
}

fn update_policy_inner(
    base: &Path,
    expected_session_id: Option<&str>,
    policy: &SandboxPolicy,
) -> Result<()> {
    let mut guard = None;
    for attempt in 0..5 {
        if let Some(lock_guard) = try_lock_session(base)? {
            guard = Some(lock_guard);
            break;
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(10));
        }
    }
    let Some(_lock) = guard else {
        // Another lifecycle operation (such as `stop()`) holds `session.lock`.
        // Skip persisting rather than deadlocking the daemon RPC loop.
        return Ok(());
    };
    if let Some(mut state) = load(base)? {
        if let Some(expected) = expected_session_id
            && state.session_id != expected
        {
            return Ok(());
        }
        state.policy = policy.clone();
        write_state(base, &state)?;
        register_session(&state);
    }
    Ok(())
}

pub fn load_live(base: &Path) -> Result<SessionState> {
    let state = load(base)?
        .ok_or_else(|| Error::NoSession("no running session; call session start".into()))?;
    if !is_alive(&state) {
        return Err(Error::NoSession(
            "session daemon is no longer running".into(),
        ));
    }
    Ok(state)
}

pub fn is_alive(state: &SessionState) -> bool {
    state.boot_id == boot_id() && process_alive(state.daemon_pid, state.daemon_start)
}

pub fn send(base: &Path, req: &DaemonRequest) -> Result<DaemonResponse> {
    let state = load_live(base)?;
    send_to_socket(&state.paths.ctl_sock, req)
}

struct CachedRpcConn {
    reader: BufReader<UnixStream>,
}

const MAX_CACHED_RPC_CONNS: usize = 16;
const DEFAULT_RPC_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

thread_local! {
    static RPC_CONNS: RefCell<HashMap<PathBuf, CachedRpcConn>> = RefCell::new(HashMap::new());
}

fn estimate_step_budget_ms(req: &DaemonRequest) -> u64 {
    match req {
        DaemonRequest::Ping
        | DaemonRequest::Status
        | DaemonRequest::ClipboardMimes
        | DaemonRequest::ClipboardClear
        | DaemonRequest::Assert(_)
        | DaemonRequest::Resize { .. }
        | DaemonRequest::WindowAction { .. }
        | DaemonRequest::Screenshot { .. }
        | DaemonRequest::ClipboardWrite { .. }
        | DaemonRequest::ClipboardRead { .. }
        | DaemonRequest::Subscribe { .. } => 10_000,
        DaemonRequest::Shutdown => 2_000,
        DaemonRequest::Pointer { wait_ms, .. } => (*wait_ms).min(15_000) + 15_000,
        DaemonRequest::Keyboard {
            wait_ms, text_file, ..
        } => {
            let prompt_ms = if text_file.is_some() { 65_000 } else { 0 };
            (*wait_ms).min(15_000) + prompt_ms + 15_000
        }
        DaemonRequest::Exec {
            background,
            timeout_ms,
            wait_window_ms,
            ..
        } => {
            if *background {
                (*wait_window_ms).min(15_000) + 15_000
            } else {
                (*timeout_ms).clamp(100, 300_000) + 15_000
            }
        }
        DaemonRequest::Wait {
            kind,
            timeout_ms,
            ms,
            wait_ms,
            ..
        } => {
            let main_ms = match kind {
                WaitKind::Time => (*ms).min(180_000),
                _ => (*timeout_ms).clamp(50, 300_000),
            };
            main_ms + (*wait_ms).min(15_000) + 15_000
        }
        DaemonRequest::RequestHuman { timeout_ms, .. } => {
            (*timeout_ms).clamp(5_000, 600_000) + 30_000
        }
        DaemonRequest::RequestAccess { .. } => 120_000,
        DaemonRequest::Batch {
            steps,
            step_delay_ms,
            ..
        } => {
            let steps_ms: u64 = steps
                .iter()
                .map(|s| estimate_step_budget_ms(&s.request))
                .fold(0u64, u64::saturating_add);
            let delay_ms = (steps.len() as u64).saturating_mul((*step_delay_ms).min(2_000));
            steps_ms.saturating_add(delay_ms)
        }
    }
}

/// Compute a safe client RPC read timeout for `req`, accounting for valid
/// long-running daemon operations (`request_human` up to 600s, `wait` +
/// `wait_ms` up to 315s, `exec`, `batch`, and up to 120s `human_in_control`).
pub fn rpc_read_timeout(req: &DaemonRequest) -> Duration {
    match req {
        DaemonRequest::Shutdown => Duration::from_secs(2),
        DaemonRequest::Ping
        | DaemonRequest::Status
        | DaemonRequest::ClipboardMimes
        | DaemonRequest::ClipboardRead { .. }
        | DaemonRequest::Screenshot { .. }
        | DaemonRequest::Assert(_) => Duration::from_secs(60),
        DaemonRequest::RequestHuman { timeout_ms, .. } => {
            Duration::from_millis((*timeout_ms).clamp(5_000, 600_000) + 30_000)
        }
        DaemonRequest::RequestAccess { .. } => Duration::from_secs(180),
        DaemonRequest::Wait {
            kind,
            timeout_ms,
            ms,
            wait_ms,
            ..
        } => {
            let main_ms = match kind {
                WaitKind::Time => (*ms).min(180_000),
                _ => (*timeout_ms).clamp(50, 300_000),
            };
            Duration::from_millis(main_ms + (*wait_ms).min(15_000) + 30_000)
        }
        DaemonRequest::Exec {
            background,
            timeout_ms,
            wait_window_ms,
            ..
        } => {
            // Mutating requests may wait up to 120s for human [CONTROL] release first.
            let body_ms = if *background {
                (*wait_window_ms).min(15_000)
            } else {
                (*timeout_ms).clamp(100, 300_000)
            };
            Duration::from_millis(body_ms + 150_000)
        }
        DaemonRequest::Batch { .. } => {
            let budget_ms = estimate_step_budget_ms(req).saturating_add(150_000);
            Duration::from_millis(budget_ms.clamp(310_000, 1_800_000))
        }
        DaemonRequest::Pointer { wait_ms, .. } | DaemonRequest::Keyboard { wait_ms, .. } => {
            let extra = if matches!(
                req,
                DaemonRequest::Keyboard {
                    text_file: Some(_),
                    ..
                }
            ) {
                65_000
            } else {
                0
            };
            Duration::from_millis((*wait_ms).min(15_000) + extra + 180_000)
        }
        _ => Duration::from_secs(310),
    }
}

fn connect_rpc(
    sock: &Path,
    read_timeout: Duration,
    write_timeout: Duration,
) -> Result<CachedRpcConn> {
    let stream = UnixStream::connect(sock).map_err(|source| io_err(sock, source))?;
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(|source| io_err(sock, source))?;
    stream
        .set_write_timeout(Some(write_timeout))
        .map_err(|source| io_err(sock, source))?;
    Ok(CachedRpcConn {
        reader: BufReader::new(stream),
    })
}

enum RpcIoErr {
    /// Safe to reconnect and retry because the daemon closed an idle keep-alive
    /// socket before executing the request.
    Stale(Error),
    /// Must never be replayed automatically (e.g. read timeout after request
    /// delivery, decode error, or error on a fresh socket).
    Fatal(Error),
}

impl RpcIoErr {
    fn into_error(self) -> Error {
        match self {
            Self::Stale(e) | Self::Fatal(e) => e,
        }
    }
}

fn is_stale_write_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

fn roundtrip_rpc(
    conn: &mut CachedRpcConn,
    payload: &[u8],
    sock: &Path,
) -> std::result::Result<String, RpcIoErr> {
    if let Err(source) = conn.reader.get_mut().write_all(payload) {
        let err = io_err(sock, source);
        return if let Error::Io { ref source, .. } = err
            && is_stale_write_err(source)
        {
            Err(RpcIoErr::Stale(err))
        } else {
            Err(RpcIoErr::Fatal(err))
        };
    }
    if let Err(source) = conn.reader.get_mut().flush() {
        let err = io_err(sock, source);
        return if let Error::Io { ref source, .. } = err
            && is_stale_write_err(source)
        {
            Err(RpcIoErr::Stale(err))
        } else {
            Err(RpcIoErr::Fatal(err))
        };
    }

    let mut line = String::new();
    match conn.reader.read_line(&mut line) {
        Ok(0) => Err(RpcIoErr::Stale(Error::Protocol(
            "daemon closed connection without response".into(),
        ))),
        Ok(_) => {
            if line.trim().is_empty() {
                Err(RpcIoErr::Fatal(Error::Protocol(
                    "daemon returned empty response".into(),
                )))
            } else {
                Ok(line)
            }
        }
        Err(source) => {
            // Never retry on read timeout or post-write read errors: the daemon
            // may have already started executing a non-idempotent action.
            Err(RpcIoErr::Fatal(io_err(sock, source)))
        }
    }
}

pub fn send_to_socket(sock: &Path, req: &DaemonRequest) -> Result<DaemonResponse> {
    send_to_socket_with_timeout(sock, req, rpc_read_timeout(req), DEFAULT_RPC_WRITE_TIMEOUT)
}

pub fn send_to_socket_with_timeout(
    sock: &Path,
    req: &DaemonRequest,
    read_timeout: Duration,
    write_timeout: Duration,
) -> Result<DaemonResponse> {
    let mut payload =
        serde_json::to_vec(req).map_err(|err| Error::Protocol(format!("encode request: {err}")))?;
    payload.push(b'\n');

    let is_shutdown = matches!(req, DaemonRequest::Shutdown);
    let cached = RPC_CONNS.with(|cell| cell.borrow_mut().remove(sock));

    let (line, conn) = if let Some(mut existing) = cached {
        let _ = existing
            .reader
            .get_ref()
            .set_read_timeout(Some(read_timeout));
        let _ = existing
            .reader
            .get_ref()
            .set_write_timeout(Some(write_timeout));
        match roundtrip_rpc(&mut existing, &payload, sock) {
            Ok(line) => (line, existing),
            Err(RpcIoErr::Stale(_)) => {
                // Reconnect once transparently only when the daemon closed an idle
                // keep-alive socket before processing the request.
                let mut fresh = connect_rpc(sock, read_timeout, write_timeout)?;
                let line =
                    roundtrip_rpc(&mut fresh, &payload, sock).map_err(RpcIoErr::into_error)?;
                (line, fresh)
            }
            Err(RpcIoErr::Fatal(err)) => return Err(err),
        }
    } else {
        let mut fresh = connect_rpc(sock, read_timeout, write_timeout)?;
        let line = roundtrip_rpc(&mut fresh, &payload, sock).map_err(RpcIoErr::into_error)?;
        (line, fresh)
    };

    if !is_shutdown {
        RPC_CONNS.with(|cell| {
            let mut map = cell.borrow_mut();
            if map.len() >= MAX_CACHED_RPC_CONNS
                && let Some(evict) = map.keys().next().cloned()
            {
                map.remove(&evict);
            }
            map.insert(sock.to_path_buf(), conn);
        });
    }

    serde_json::from_str(&line)
        .map_err(|err| Error::Protocol(format!("decode daemon response: {err}")))
}

fn write_state(base: &Path, state: &SessionState) -> Result<()> {
    let path = base.join("session.json");
    let tmp = base.join(format!(".session.{}.tmp", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|source| io_err(&tmp, source))?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| Error::Protocol(format!("encode state: {err}")))?;
    f.write_all(&bytes).map_err(|source| io_err(&tmp, source))?;
    f.sync_all().map_err(|source| io_err(&tmp, source))?;
    fs::rename(&tmp, &path).map_err(|source| io_err(&path, source))?;
    Ok(())
}

fn cleanup(base: &Path, state: &SessionState) {
    unregister_session(&state.session_id);
    let _ = fs::remove_dir_all(&state.paths.work);
    let _ = fs::remove_file(base.join("session.json"));
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|source| io_err(path, source))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|source| io_err(path, source))
}

fn alloc_session_id() -> String {
    use std::io::Read as _;
    let mut buf = [0u8; 12];
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        let mut out = String::with_capacity(2 + buf.len() * 2);
        out.push_str("s-");
        for b in buf {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        return out;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let low48 = (nanos & 0xffff_ffff_ffff) as u64;
    format!("s-{low48:012x}-{}", std::process::id())
}

fn boot_id() -> &'static str {
    static BOOT_ID: OnceLock<String> = OnceLock::new();
    BOOT_ID.get_or_init(|| {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    })
}

fn process_alive(pid: u32, expected_start: u64) -> bool {
    read_start_time(pid).is_some_and(|actual| actual == expected_start)
}

fn read_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next(), Some("Z" | "X")) {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

fn kill_pid(pid: u32, sig: Signal) -> Result<()> {
    if let Some(p) = Pid::from_raw(pid as i32) {
        let _ = kill_process(p, sig);
    }
    Ok(())
}

fn kill_process_group_or_pid(pid: u32, sig: Signal) -> Result<()> {
    if let Some(p) = Pid::from_raw(pid as i32) {
        let _ = kill_process_group(p, sig);
        let _ = kill_process(p, sig);
    }
    Ok(())
}

fn io_err(path: &Path, source: io::Error) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn registry_discovers_live_and_prunes_stale_entries() {
        let reg_dir = temp_test_dir("unbox-reg-test");
        let work_dir = temp_test_dir("unbox-reg-work");

        // Live entry pointing at our own PID + an existing ctl.sock
        let my_pid = std::process::id();
        let my_start = read_start_time(my_pid).unwrap();
        let live_paths = SessionPaths::for_session(&work_dir, "s-live-1");
        fs::create_dir_all(&live_paths.work).unwrap();
        let _sock = UnixListener::bind(&live_paths.ctl_sock).unwrap();
        let live_state = SessionState {
            session_id: "s-live-1".into(),
            name: None,
            boot_id: boot_id().to_string(),
            daemon_pid: my_pid,
            daemon_start: my_start,
            resolution: Resolution::DEFAULT,
            policy: SandboxPolicy::default(),
            paths: live_paths,
        };
        register_session_in(&reg_dir, &live_state).unwrap();

        // Stale entry with wrong daemon_start and missing socket
        let stale_paths = SessionPaths::for_session(&work_dir, "s-stale-2");
        let stale_state = SessionState {
            session_id: "s-stale-2".into(),
            name: None,
            boot_id: boot_id().to_string(),
            daemon_pid: my_pid,
            daemon_start: my_start.wrapping_add(999),
            resolution: Resolution::DEFAULT,
            policy: SandboxPolicy::default(),
            paths: stale_paths,
        };
        register_session_in(&reg_dir, &stale_state).unwrap();
        assert!(reg_dir.join("s-stale-2.json").is_file());

        let found = discover_sessions_in(&reg_dir, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state.session_id, "s-live-1");
        // Stale entry must be pruned from disk
        assert!(!reg_dir.join("s-stale-2.json").exists());

        // Permissions on registry dir must be 0700
        let mode = fs::metadata(&reg_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        unregister_session_in(&reg_dir, "s-live-1");
        assert!(discover_sessions_in(&reg_dir, &[]).is_empty());

        let _ = fs::remove_dir_all(&reg_dir);
        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn mcp_lease_isolates_concurrent_servers_and_reclaims_on_drop() {
        let base = temp_test_dir("unbox-lease-test");

        let lease1 = acquire_mcp_lease(&base).unwrap();
        assert_eq!(lease1.base, base);
        assert!(!lease1.isolated);

        let lease2 = acquire_mcp_lease(&base).unwrap();
        assert!(lease2.isolated);
        assert_ne!(lease2.base, base);
        assert!(lease2.base.as_os_str().len() <= 72);

        let lease3 = acquire_mcp_lease(&base).unwrap();
        assert!(lease3.isolated);
        assert_ne!(lease3.base, lease2.base);

        // Deep preferred_base falls back to a short runtime dir to stay under SUN_LEN.
        let deep = base.join("very-deeply-nested-workspace-directory-for-sun-len-check");
        let deep_primary = acquire_mcp_lease(&deep).unwrap();
        let deep_isolated = acquire_mcp_lease(&deep).unwrap();
        assert!(deep_isolated.isolated);
        assert!(deep_isolated.base.as_os_str().len() <= 72);
        let deep_iso_dir = deep_isolated.base.clone();
        drop(deep_isolated);
        drop(deep_primary);
        let _ = fs::remove_dir_all(&deep_iso_dir);

        // Dropping the primary lease allows the next server to reclaim the preferred base.
        drop(lease1);
        let reclaimed = acquire_mcp_lease(&base).unwrap();
        assert_eq!(reclaimed.base, base);
        assert!(!reclaimed.isolated);

        // acquire_isolated_mcp_lease always allocates a distinct isolated sub-base
        // even if preferred_base itself is unlocked.
        drop(reclaimed);
        let forced_iso = acquire_isolated_mcp_lease(&base).unwrap();
        assert!(forced_iso.isolated);
        assert_ne!(forced_iso.base, base);
        assert_ne!(forced_iso.base, lease2.base);
        assert_ne!(forced_iso.base, lease3.base);

        drop(forced_iso);
        drop(lease3);
        drop(lease2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn acquire_mcp_lease_avoids_base_while_session_lock_is_held() {
        let base = temp_test_dir("unbox-lease-lock-race");
        let _session_guard = lock(&base).unwrap();

        let lease = acquire_mcp_lease(&base).unwrap();
        assert!(
            lease.isolated,
            "lease must fall back to isolated base while session.lock is held"
        );
        assert_ne!(lease.base, base);

        let iso_dir = lease.base.clone();
        drop(lease);
        drop(_session_guard);
        let _ = fs::remove_dir_all(&iso_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn update_policy_for_session_checks_id_and_never_deadlocks_on_session_lock() {
        let base = temp_test_dir("unbox-policy-lock-test");
        let paths = SessionPaths::for_session(&base, "s-active-1");
        let state = SessionState {
            session_id: "s-active-1".into(),
            name: None,
            boot_id: boot_id().to_string(),
            daemon_pid: std::process::id(),
            daemon_start: read_start_time(std::process::id()).unwrap(),
            resolution: Resolution::DEFAULT,
            policy: SandboxPolicy::default(),
            paths,
        };
        write_state(&base, &state).unwrap();

        // Wrong session_id must not overwrite session.json.
        let net_policy = SandboxPolicy {
            net: true,
            ..Default::default()
        };
        update_policy_for_session(&base, "s-other-2", &net_policy).unwrap();
        assert!(!load(&base).unwrap().unwrap().policy.net);

        // Holding session.lock must not block update_policy_for_session indefinitely.
        let started = Instant::now();
        {
            let _guard = lock(&base).unwrap();
            update_policy_for_session(&base, "s-active-1", &net_policy).unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!load(&base).unwrap().unwrap().policy.net);

        // Once unlocked with matching session_id, policy persists cleanly.
        update_policy_for_session(&base, "s-active-1", &net_policy).unwrap();
        assert!(load(&base).unwrap().unwrap().policy.net);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rpc_read_timeout_scales_for_long_requests() {
        let human = DaemonRequest::RequestHuman {
            reason: "solve captcha".into(),
            timeout_ms: 600_000,
            after: unbox_core::AfterAction::None,
            grid: 0,
        };
        assert_eq!(rpc_read_timeout(&human), Duration::from_secs(630));

        let wait = DaemonRequest::Wait {
            kind: WaitKind::Change,
            window_id: None,
            window_query: None,
            region: None,
            timeout_ms: 300_000,
            quiet_ms: 350,
            ms: 0,
            min_change_pct: None,
            max_change_pct: None,
            since_last_shot: None,
            wait_ms: 15_000,
            after: unbox_core::AfterAction::None,
            crop_pad: 24,
            grid: 0,
        };
        assert_eq!(rpc_read_timeout(&wait), Duration::from_secs(345));

        assert_eq!(
            rpc_read_timeout(&DaemonRequest::Shutdown),
            Duration::from_secs(2)
        );
    }
}
