//! Host-side session lifecycle and daemon RPC client.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, Signal, kill_process};
use unbox_core::{
    DaemonRequest, DaemonResponse, Error, Resolution, Result, SandboxPolicy, SessionPaths,
    SessionState,
};

pub const ENV_DAEMON_CONFIG: &str = "UNBOX_DAEMON_CONFIG";

pub fn default_base() -> PathBuf {
    if let Some(custom) = std::env::var_os("UNBOX_BASE") {
        return PathBuf::from(custom);
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/unbox-{uid}"))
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

pub fn start(base: &Path, resolution: Resolution, policy: SandboxPolicy) -> Result<SessionState> {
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

    let exe = std::env::current_exe().map_err(|err| Error::Protocol(err.to_string()))?;
    let mut cmd = Command::new(exe);
    cmd.arg("internal-daemon")
        .env(ENV_DAEMON_CONFIG, payload_str)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .process_group(0);
    let child = cmd.spawn().map_err(|source| io_err(&paths.work, source))?;

    let daemon_pid = child.id();
    let daemon_start = read_start_time(daemon_pid)
        .ok_or_else(|| Error::Protocol("daemon exited immediately during startup".into()))?;

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if paths.ctl_sock.exists()
            && paths.wayland_sock.exists()
            && matches!(
                send_to_socket(&paths.ctl_sock, &DaemonRequest::Ping),
                Ok(DaemonResponse::Ok { .. })
            )
        {
            break;
        }
        if !process_alive(daemon_pid, daemon_start) {
            let log = fs::read_to_string(&paths.log_file).unwrap_or_default();
            let _ = fs::remove_dir_all(&paths.work);
            return Err(Error::Protocol(format!(
                "compositor daemon exited during startup: {}",
                log.trim()
            )));
        }
        if Instant::now() >= deadline {
            let _ = kill_pid(daemon_pid, Signal::KILL);
            let _ = fs::remove_dir_all(&paths.work);
            return Err(Error::Timeout(
                "timed out waiting for compositor daemon".into(),
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }

    let state = SessionState {
        session_id,
        boot_id: boot_id().to_string(),
        daemon_pid,
        daemon_start,
        resolution,
        policy: validated_policy,
        paths,
    };
    write_state(base, &state)?;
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
        let _ = send_to_socket(&state.paths.ctl_sock, &DaemonRequest::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && is_alive(&state) {
            thread::sleep(Duration::from_millis(10));
        }
        if is_alive(&state) {
            let _ = kill_pid(state.daemon_pid, Signal::TERM);
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && is_alive(&state) {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if is_alive(&state) {
            let _ = kill_pid(state.daemon_pid, Signal::KILL);
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline && is_alive(&state) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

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
    sock: PathBuf,
    reader: BufReader<UnixStream>,
}

thread_local! {
    static RPC_CONN: RefCell<Option<CachedRpcConn>> = const { RefCell::new(None) };
}

fn connect_rpc(sock: &Path) -> Result<CachedRpcConn> {
    let stream = UnixStream::connect(sock).map_err(|source| io_err(sock, source))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(310)))
        .map_err(|source| io_err(sock, source))?;
    Ok(CachedRpcConn {
        sock: sock.to_path_buf(),
        reader: BufReader::new(stream),
    })
}

fn roundtrip_rpc(conn: &mut CachedRpcConn, payload: &[u8], sock: &Path) -> Result<String> {
    conn.reader
        .get_mut()
        .write_all(payload)
        .map_err(|source| io_err(sock, source))?;
    conn.reader
        .get_mut()
        .flush()
        .map_err(|source| io_err(sock, source))?;

    let mut line = String::new();
    conn.reader
        .read_line(&mut line)
        .map_err(|source| io_err(sock, source))?;
    if line.trim().is_empty() {
        return Err(Error::Protocol(
            "daemon closed connection without response".into(),
        ));
    }
    Ok(line)
}

pub fn send_to_socket(sock: &Path, req: &DaemonRequest) -> Result<DaemonResponse> {
    let mut payload =
        serde_json::to_vec(req).map_err(|err| Error::Protocol(format!("encode request: {err}")))?;
    payload.push(b'\n');

    let is_shutdown = matches!(req, DaemonRequest::Shutdown);
    let cached = RPC_CONN.with(|cell| {
        let mut guard = cell.borrow_mut();
        match guard.take() {
            Some(c) if c.sock == sock => Some(c),
            _ => None,
        }
    });

    let (line, conn) = if let Some(mut existing) = cached {
        match roundtrip_rpc(&mut existing, &payload, sock) {
            Ok(line) => (line, existing),
            Err(_) => {
                // Reconnect once transparently if the daemon closed an idle keep-alive socket.
                let mut fresh = connect_rpc(sock)?;
                let line = roundtrip_rpc(&mut fresh, &payload, sock)?;
                (line, fresh)
            }
        }
    } else {
        let mut fresh = connect_rpc(sock)?;
        let line = roundtrip_rpc(&mut fresh, &payload, sock)?;
        (line, fresh)
    };

    if !is_shutdown {
        RPC_CONN.with(|cell| {
            *cell.borrow_mut() = Some(conn);
        });
    }

    serde_json::from_str(&line)
        .map_err(|err| Error::Protocol(format!("decode daemon response: {err}")))
}

fn write_state(base: &Path, state: &SessionState) -> Result<()> {
    let path = base.join("session.json");
    let tmp = base.join("session.json.tmp");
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
    let _ = fs::remove_dir_all(&state.paths.work);
    let _ = fs::remove_file(base.join("session.json"));
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|source| io_err(path, source))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|source| io_err(path, source))
}

fn alloc_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("s-{nanos:x}-{}", std::process::id())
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

fn io_err(path: &Path, source: io::Error) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        source,
    }
}
