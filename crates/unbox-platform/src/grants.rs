//! Live home grants.
//!
//! A grant is composed in a private mount namespace owned by the sandbox user
//! namespace, then attached to the live sandbox mount namespace with
//! `move_mount`. The agent never calls this path: only the CLI does, after the
//! user runs `unbox grant add`.
//!
//! The process that performs the mount is a short-lived child of the CLI. It
//! joins the user namespace that owns the sandbox mount namespace, composes
//! the tree, attaches it, and exits. The parent writes the state file while it
//! is still in the host namespaces.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nix::sched::{CloneFlags, setns, unshare};
use rustix::mount::{
    MountFlags, MountPropagationFlags, UnmountFlags, mount, mount_bind, mount_change,
    mount_remount, unmount,
};
use serde::{Deserialize, Serialize};
use unbox_core::{Error, Grant, GrantMode, Result, SessionState};

use crate::audit;
use crate::bwrap::GUARDS;
use crate::requests;
use crate::session;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrantJob {
    pub base: PathBuf,
    pub sandbox_pid: u32,
    pub sandbox_start: u64,
    pub source: PathBuf,
    pub target: PathBuf,
    pub scratch: PathBuf,
    pub mode: GrantMode,
    pub guards: bool,
    pub tmpfs_size_mb: Option<u64>,
    pub timeout_seconds: u64,
    pub reason: String,
    pub request_id: String,
}

pub const EXIT_DENIED: i32 = 10;
pub const EXIT_TIMED_OUT: i32 = 11;
pub const EXIT_BUSY: i32 = 12;
pub const EXIT_UNAVAILABLE: i32 = 13;
pub const EXIT_APPLY_FAILED: i32 = 14;
pub const EXIT_INTERNAL: i32 = 15;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchGrantFile {
    pub jobs: Vec<GrantJob>,
    pub requests: Vec<requests::AccessRequest>,
    pub timeout_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchGrantFailure {
    pub path: PathBuf,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchGrantResult {
    pub applied: Vec<PathBuf>,
    pub failed: Vec<BatchGrantFailure>,
    #[serde(default)]
    pub skipped: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum BatchDecision {
    Approved,
    Denied { reason: Option<String> },
    TimedOut,
    Busy,
    Unavailable(String),
}

#[derive(Clone, Debug)]
pub struct BatchOutcome {
    pub state: SessionState,
    pub decision: BatchDecision,
    pub applied: Vec<PathBuf>,
    pub failed: Vec<BatchGrantFailure>,
    pub skipped: Vec<PathBuf>,
}

pub struct DetachJob {
    pub sandbox_pid: u32,
    pub sandbox_start: u64,
    pub target: PathBuf,
}

pub fn add(base: &Path, grant: Grant) -> Result<SessionState> {
    add_with_timeout(base, grant, 300)
}

pub fn add_with_timeout(base: &Path, grant: Grant, timeout_seconds: u64) -> Result<SessionState> {
    add_requested(base, grant, "manual grant", "manual", timeout_seconds)
}

pub fn add_requested(
    base: &Path,
    grant: Grant,
    reason: &str,
    request_id: &str,
    timeout_seconds: u64,
) -> Result<SessionState> {
    let _lock = session::lock(base)?;
    let Some(mut state) = session::load(base)? else {
        return Err(Error::NoSession("run unbox start".into()));
    };
    if !session::is_alive(&state) {
        return Err(Error::NoSession(
            "the recorded session is not running".into(),
        ));
    }

    let canonical = fs::canonicalize(&grant.path).map_err(|source| Error::Io {
        path: grant.path.clone(),
        source,
    })?;
    let grant = Grant::new(canonical.clone(), grant.mode)?
        .with_guards(grant.guards)
        .with_tmpfs_size_mb(grant.tmpfs_size_mb);
    if state
        .grants
        .iter()
        .any(|existing| existing.path == grant.path)
    {
        return Err(Error::InvalidArgument(format!(
            "grant already exists: {} (one grant per path; stop and start a new session to change the mode)",
            grant.path.display()
        )));
    }
    if contains_nested(&state.grants, &grant.path) {
        return Err(Error::InvalidArgument(format!(
            "grant contains existing grants; revoke them first: {}",
            grant.path.display()
        )));
    }

    let home = home()?;
    if !grant.path.starts_with(&home) || grant.path == home {
        return Err(Error::InvalidArgument(format!(
            "grant must be inside $HOME: {}",
            grant.path.display()
        )));
    }
    if grant.mode == GrantMode::Tmpfs && !grant.path.is_dir() {
        return Err(Error::InvalidArgument(
            "tmpfs grants require a directory".into(),
        ));
    }

    let (sandbox_pid, sandbox_start) = sandbox_ids(&state)?;
    let scratch = make_scratch()?;
    let job = GrantJob {
        base: base.to_path_buf(),
        sandbox_pid,
        sandbox_start,
        source: grant.path.clone(),
        target: grant.path.clone(),
        scratch: scratch.clone(),
        mode: grant.mode,
        guards: grant.guards,
        tmpfs_size_mb: grant.tmpfs_size_mb,
        timeout_seconds: timeout_seconds.clamp(5, 3600),
        reason: reason.to_string(),
        request_id: request_id.to_string(),
    };

    let result = run_add_helper(&job);
    let deny_reason = fs::read_to_string(job.scratch.join("deny-reason"))
        .ok()
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty());
    let _ = fs::remove_dir_all(&scratch);
    result.map_err(|error| match error {
        Error::ApprovalDenied { .. } => Error::ApprovalDenied {
            reason: deny_reason,
        },
        other => other,
    })?;

    let path = grant.path.clone();
    let mode = grant.mode;
    state.grants.push(grant);
    if let Err(error) = session::write_state(base, &state) {
        let detach = DetachJob {
            sandbox_pid,
            sandbox_start,
            target: path.clone(),
        };
        let _ = run_remove_helper(&detach);
        return Err(error);
    }
    if let Err(error) = requests::mark_status_unlocked(base, &path, Some(mode), "approved") {
        eprintln!("warning: could not update the pending request: {error}");
    }
    report_audit(base, "grant", &path, Some(mode));
    Ok(state)
}

pub fn add_batch_requested(
    base: &Path,
    grants: Vec<Grant>,
    reason: &str,
    requests: &[requests::AccessRequest],
    timeout_seconds: u64,
) -> Result<BatchOutcome> {
    if grants.is_empty() {
        return Err(Error::InvalidArgument(
            "at least one grant is required".into(),
        ));
    }
    if grants.len() != requests.len() {
        return Err(Error::InvalidArgument(
            "grant and request counts do not match".into(),
        ));
    }
    let _lock = session::lock(base)?;
    let Some(mut state) = session::load(base)? else {
        return Err(Error::NoSession("run unbox start".into()));
    };
    if !session::is_alive(&state) {
        return Err(Error::NoSession(
            "the recorded session is not running".into(),
        ));
    }
    let home = home()?;
    let mut selected: Vec<Grant> = Vec::with_capacity(grants.len());
    let mut seen = HashSet::new();
    for (grant, request) in grants.into_iter().zip(requests) {
        let canonical = fs::canonicalize(&grant.path).map_err(|source| Error::Io {
            path: grant.path.clone(),
            source,
        })?;
        let grant = Grant::new(canonical, grant.mode)?
            .with_guards(grant.guards)
            .with_tmpfs_size_mb(grant.tmpfs_size_mb);
        if grant.path != request.path || grant.mode != request.mode {
            return Err(Error::InvalidArgument(
                "grant and request do not describe the same path".into(),
            ));
        }
        if !seen.insert((grant.path.clone(), grant.mode.as_str())) {
            return Err(Error::InvalidArgument(format!(
                "duplicate grant: {}",
                grant.path.display()
            )));
        }
        if state
            .grants
            .iter()
            .any(|existing| existing.path == grant.path)
        {
            return Err(Error::InvalidArgument(format!(
                "grant already exists: {} (one grant per path; stop and start a new session to change the mode)",
                grant.path.display()
            )));
        }
        if contains_nested(&state.grants, &grant.path) {
            return Err(Error::InvalidArgument(format!(
                "grant contains existing grants; revoke them first: {}",
                grant.path.display()
            )));
        }
        if selected.iter().any(|existing| {
            existing.path == grant.path
                || existing.path.starts_with(&grant.path)
                || grant.path.starts_with(&existing.path)
        }) {
            return Err(Error::InvalidArgument(format!(
                "grant overlaps another grant in this batch: {}",
                grant.path.display()
            )));
        }
        if !grant.path.starts_with(&home) || grant.path == home {
            return Err(Error::InvalidArgument(format!(
                "grant must be inside $HOME: {}",
                grant.path.display()
            )));
        }
        if grant.mode == GrantMode::Tmpfs && !grant.path.is_dir() {
            return Err(Error::InvalidArgument(
                "tmpfs grants require a directory".into(),
            ));
        }
        selected.push(grant);
    }

    let (sandbox_pid, sandbox_start) = sandbox_ids(&state)?;
    let batch_dir = make_scratch()?;
    let batch_path = batch_dir.join("batch.json");
    let result_path = batch_dir.join("result.json");
    let deny_path = batch_dir.join("deny-reason");
    let mut jobs = Vec::with_capacity(selected.len());
    for (grant, request) in selected.iter().zip(requests) {
        jobs.push(GrantJob {
            base: base.to_path_buf(),
            sandbox_pid,
            sandbox_start,
            source: grant.path.clone(),
            target: grant.path.clone(),
            scratch: make_scratch()?,
            mode: grant.mode,
            guards: grant.guards,
            tmpfs_size_mb: grant.tmpfs_size_mb,
            timeout_seconds: timeout_seconds.clamp(5, 3600),
            reason: reason.to_string(),
            request_id: request.id.clone(),
        });
    }
    let file = BatchGrantFile {
        jobs: jobs.clone(),
        requests: requests.to_vec(),
        timeout_seconds: timeout_seconds.clamp(5, 3600),
    };
    let write = write_private_json(&batch_path, &file);
    if let Err(error) = write {
        cleanup_batch(&batch_dir, &jobs);
        return Err(error);
    }
    let outcome = run_batch_helper(&batch_path, &result_path, &deny_path);
    let deny_reason = fs::read_to_string(&deny_path)
        .ok()
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty());
    cleanup_batch(&batch_dir, &jobs);
    let outcome = outcome.map_err(|error| match error {
        Error::ApprovalDenied { .. } => Error::ApprovalDenied {
            reason: deny_reason.clone(),
        },
        other => other,
    });
    match outcome {
        Ok(result) => {
            let applied: HashSet<PathBuf> = result.applied.iter().cloned().collect();
            let failures: HashMap<PathBuf, String> = result
                .failed
                .iter()
                .map(|failure| (failure.path.clone(), failure.error.clone()))
                .collect();
            let skipped: HashSet<PathBuf> = result.skipped.iter().cloned().collect();
            let applied_grants: Vec<Grant> = selected
                .iter()
                .filter(|grant| applied.contains(&grant.path))
                .cloned()
                .collect();
            for grant in applied_grants {
                state.grants.push(grant);
            }
            if let Err(error) = session::write_state(base, &state) {
                for job in &jobs {
                    if applied.contains(&job.target) {
                        let _ = run_remove_helper(&DetachJob {
                            sandbox_pid,
                            sandbox_start,
                            target: job.target.clone(),
                        });
                    }
                }
                return Err(error);
            }
            for request in requests {
                if applied.contains(&request.path) {
                    requests::mark_status_unlocked(
                        base,
                        &request.path,
                        Some(request.mode),
                        "approved",
                    )?;
                    report_audit(base, "grant", &request.path, Some(request.mode));
                } else if let Some(error) = failures.get(&request.path) {
                    requests::mark_status_unlocked_with_reason(
                        base,
                        &request.path,
                        Some(request.mode),
                        "error",
                        Some(error),
                    )?;
                    let _ = audit::record(
                        base,
                        "error",
                        &request.path,
                        Some(request.mode),
                        "system",
                        Some(error),
                    );
                } else if skipped.contains(&request.path) {
                    requests::deny_unlocked(
                        base,
                        &request.path,
                        Some(request.mode),
                        Some("not selected by user"),
                    )?;
                } else {
                    requests::mark_status_unlocked_with_reason(
                        base,
                        &request.path,
                        Some(request.mode),
                        "error",
                        Some("grant was not applied"),
                    )?;
                }
            }
            Ok(BatchOutcome {
                state,
                decision: BatchDecision::Approved,
                applied: result.applied,
                failed: result.failed,
                skipped: result.skipped,
            })
        }
        Err(Error::ApprovalDenied { reason }) => {
            for request in requests {
                requests::deny_unlocked(
                    base,
                    &request.path,
                    Some(request.mode),
                    reason.as_deref(),
                )?;
            }
            Ok(BatchOutcome {
                state,
                decision: BatchDecision::Denied { reason },
                applied: Vec::new(),
                failed: Vec::new(),
                skipped: Vec::new(),
            })
        }
        Err(Error::ApprovalTimedOut) => {
            for request in requests {
                requests::mark_status_unlocked_with_reason(
                    base,
                    &request.path,
                    Some(request.mode),
                    "expired",
                    Some("approval dialog timed out"),
                )?;
            }
            Ok(BatchOutcome {
                state,
                decision: BatchDecision::TimedOut,
                applied: Vec::new(),
                failed: Vec::new(),
                skipped: Vec::new(),
            })
        }
        Err(Error::ApprovalBusy) => {
            for request in requests {
                requests::set_reason_unlocked(
                    base,
                    &request.path,
                    Some(request.mode),
                    Some("another approval dialog was already open"),
                )?;
            }
            Ok(BatchOutcome {
                state,
                decision: BatchDecision::Busy,
                applied: Vec::new(),
                failed: Vec::new(),
                skipped: Vec::new(),
            })
        }
        Err(Error::ApprovalUnavailable(error)) => {
            for request in requests {
                requests::mark_status_unlocked_with_reason(
                    base,
                    &request.path,
                    Some(request.mode),
                    "error",
                    Some(&format!("approval dialog unavailable: {error}")),
                )?;
            }
            Ok(BatchOutcome {
                state,
                decision: BatchDecision::Unavailable(error),
                applied: Vec::new(),
                failed: Vec::new(),
                skipped: Vec::new(),
            })
        }
        Err(error) => {
            let detail = error.to_string();
            for request in requests {
                requests::mark_status_unlocked_with_reason(
                    base,
                    &request.path,
                    Some(request.mode),
                    "error",
                    Some(&detail),
                )?;
            }
            Err(error)
        }
    }
}

pub fn revoke(base: &Path, path: &Path) -> Result<SessionState> {
    let _lock = session::lock(base)?;
    let Some(mut state) = session::load(base)? else {
        return Err(Error::NoSession("run unbox start".into()));
    };
    if !session::is_alive(&state) {
        return Err(Error::NoSession(
            "the recorded session is not running".into(),
        ));
    }

    let wanted = resolve_revoke(&state, path)?;
    let (sandbox_pid, sandbox_start) = sandbox_ids(&state)?;
    let detach = DetachJob {
        sandbox_pid,
        sandbox_start,
        target: wanted.clone(),
    };
    run_remove_helper(&detach)?;

    let mode = state
        .grants
        .iter()
        .find(|grant| grant.path == wanted)
        .map(|grant| grant.mode);
    state
        .grants
        .retain(|grant| grant.path != wanted && !prefix(&wanted, &grant.path));
    session::write_state(base, &state)?;
    if let Err(error) = requests::mark_status_unlocked(base, &wanted, None, "revoked") {
        eprintln!("warning: could not update the pending request: {error}");
    }
    report_audit(base, "revoke", &wanted, mode);
    Ok(state)
}

fn report_audit(base: &Path, action: &str, path: &Path, mode: Option<GrantMode>) {
    if let Err(error) = audit::record(base, action, path, mode, "user", None) {
        eprintln!("warning: could not write the audit log: {error}");
    }
}

fn resolve_revoke(state: &SessionState, path: &Path) -> Result<PathBuf> {
    if state.grants.iter().any(|grant| grant.path == path) {
        return Ok(path.to_path_buf());
    }
    let canonical = fs::canonicalize(path).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if state.grants.iter().any(|grant| grant.path == canonical) {
        return Ok(canonical);
    }
    Err(Error::InvalidArgument(format!(
        "no such grant: {}",
        path.display()
    )))
}

fn prefix(prefix: &Path, path: &Path) -> bool {
    path.starts_with(prefix)
}

fn contains_nested(grants: &[Grant], path: &Path) -> bool {
    grants
        .iter()
        .any(|existing| existing.path != path && existing.path.starts_with(path))
}

fn sandbox_ids(state: &SessionState) -> Result<(u32, u64)> {
    match (state.sandbox_pid, state.sandbox_pid_start) {
        (Some(pid), Some(start)) => Ok((pid, start)),
        _ => Err(Error::Protocol(
            "state has no sandbox child pid; restart the session".into(),
        )),
    }
}

fn run_add_helper(job: &GrantJob) -> Result<()> {
    let mut command = helper()?;
    command
        .arg("add")
        .arg("--sandbox-pid")
        .arg(job.sandbox_pid.to_string())
        .arg("--sandbox-start")
        .arg(job.sandbox_start.to_string())
        .arg("--source")
        .arg(&job.source)
        .arg("--target")
        .arg(&job.target)
        .arg("--scratch")
        .arg(&job.scratch)
        .arg("--mode")
        .arg(job.mode.as_str());
    if !job.guards {
        command.arg("--no-guards");
    }
    command
        .arg("--base")
        .arg(&job.base)
        .arg("--reason")
        .arg(&job.reason)
        .arg("--request-id")
        .arg(&job.request_id)
        .arg("--deny-reason")
        .arg(job.scratch.join("deny-reason"));
    run_helper(command)
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| Error::Protocol(format!("could not encode batch file: {error}")))?;
    fs::write(path, bytes).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn cleanup_batch(batch_dir: &Path, jobs: &[GrantJob]) {
    for job in jobs {
        let _ = fs::remove_dir_all(&job.scratch);
    }
    let _ = fs::remove_dir_all(batch_dir);
}

fn run_batch_helper(batch: &Path, result: &Path, deny_reason: &Path) -> Result<BatchGrantResult> {
    let mut command = helper()?;
    command
        .arg("batch-add")
        .arg("--batch")
        .arg(batch)
        .arg("--result")
        .arg(result)
        .arg("--deny-reason")
        .arg(deny_reason);
    let output = command.stdin(Stdio::null()).output().map_err(|error| {
        Error::Protocol(format!("could not run the batch grant helper: {error}"))
    })?;
    let parsed = fs::read(result)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<BatchGrantResult>(&bytes).ok());
    if output.status.success() {
        return parsed
            .ok_or_else(|| Error::Protocol("batch grant helper did not write a result".into()));
    }
    match output.status.code() {
        Some(EXIT_APPLY_FAILED) => parsed
            .ok_or_else(|| Error::Protocol("batch grant helper failed without a result".into())),
        Some(EXIT_DENIED) => Err(Error::ApprovalDenied { reason: None }),
        Some(EXIT_TIMED_OUT) => Err(Error::ApprovalTimedOut),
        Some(EXIT_BUSY) => Err(Error::ApprovalBusy),
        Some(EXIT_UNAVAILABLE) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            Err(Error::ApprovalUnavailable(if detail.is_empty() {
                "approval dialog is not available".into()
            } else {
                detail.into()
            }))
        }
        Some(EXIT_INTERNAL) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            Err(Error::Protocol(if detail.is_empty() {
                "batch grant helper failed after approval".into()
            } else {
                detail.into()
            }))
        }
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            Err(Error::Protocol(if detail.is_empty() {
                format!("batch grant helper exited with {}", output.status)
            } else {
                format!("batch grant helper failed: {detail}")
            }))
        }
    }
}

fn run_remove_helper(job: &DetachJob) -> Result<()> {
    let mut command = helper()?;
    command
        .arg("remove")
        .arg("--sandbox-pid")
        .arg(job.sandbox_pid.to_string())
        .arg("--sandbox-start")
        .arg(job.sandbox_start.to_string())
        .arg("--target")
        .arg(&job.target);
    run_helper(command)
}

fn helper() -> Result<Command> {
    let exe = std::env::current_exe()
        .map_err(|error| Error::Protocol(format!("could not locate the unbox binary: {error}")))?;
    let mut command = Command::new(exe);
    command.arg("internal-grant");
    Ok(command)
}

fn run_helper(mut command: Command) -> Result<()> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| Error::Protocol(format!("could not run the grant helper: {error}")))?;
    if output.status.success() {
        return Ok(());
    }
    match output.status.code() {
        Some(EXIT_DENIED) => return Err(Error::ApprovalDenied { reason: None }),
        Some(EXIT_TIMED_OUT) => return Err(Error::ApprovalTimedOut),
        Some(EXIT_BUSY) => return Err(Error::ApprovalBusy),
        Some(EXIT_UNAVAILABLE) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(Error::ApprovalUnavailable(if detail.is_empty() {
                "zenity is not available".into()
            } else {
                detail.into()
            }));
        }
        _ => {}
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    Err(Error::Protocol(if detail.is_empty() {
        format!("grant helper exited with {}", output.status)
    } else {
        format!("grant helper failed: {detail}")
    }))
}

/// Compose and attach one grant. Runs in a child process with no other
/// threads, which is why joining namespaces is safe here.
pub fn apply_job(job: &GrantJob) -> Result<()> {
    validate_job(job)?;
    let home = home()?;
    if !job.target.starts_with(&home) || job.target == home {
        return Err(Error::InvalidArgument(format!(
            "grant must be inside $HOME: {}",
            job.target.display()
        )));
    }
    if !job.source.starts_with(&home) || job.source == home {
        return Err(Error::InvalidArgument(format!(
            "grant source must be inside $HOME: {}",
            job.source.display()
        )));
    }
    let source_metadata = fs::symlink_metadata(&job.source).map_err(|source| Error::Io {
        path: job.source.clone(),
        source,
    })?;
    if !source_metadata.is_dir() && !source_metadata.is_file() {
        return Err(Error::InvalidArgument(format!(
            "grant source is not a file or directory: {}",
            job.source.display()
        )));
    }
    let source_is_dir = source_metadata.is_dir();

    let mnt =
        File::open(format!("/proc/{}/ns/mnt", job.sandbox_pid)).map_err(|source| Error::Io {
            path: PathBuf::from(format!("/proc/{}/ns/mnt", job.sandbox_pid)),
            source,
        })?;
    let userns = unbox_sys::ns_get_userns(mnt.as_fd()).map_err(|error| {
        Error::Protocol(format!("could not get the sandbox user namespace: {error}"))
    })?;

    setns(&userns, CloneFlags::CLONE_NEWUSER)
        .map_err(|error| Error::Protocol(format!("could not join the sandbox userns: {error}")))?;
    unshare(CloneFlags::CLONE_NEWNS).map_err(|error| {
        Error::Protocol(format!("could not create a private mount ns: {error}"))
    })?;
    mount_change(
        "/",
        MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
    )
    .map_err(|error| Error::Protocol(format!("could not make mounts private: {error}")))?;

    fs::create_dir_all(&job.scratch).map_err(|source| Error::Io {
        path: job.scratch.clone(),
        source,
    })?;
    fs::set_permissions(&job.scratch, fs::Permissions::from_mode(0o700)).map_err(|source| {
        Error::Io {
            path: job.scratch.clone(),
            source,
        }
    })?;
    let size = if job.mode == GrantMode::Tmpfs {
        tmpfs_size(job.tmpfs_size_mb)
    } else {
        "size=16m".to_string()
    };
    let size = cstring(&size)?;
    mount(
        "tmpfs",
        &job.scratch,
        "tmpfs",
        MountFlags::empty(),
        Some(size.as_c_str()),
    )
    .map_err(|error| Error::Protocol(format!("could not mount the grant workspace: {error}")))?;

    let staged = match job.mode {
        GrantMode::Tmpfs => compose_overlay(job)?,
        GrantMode::Read => {
            let staged = stage_bind(job)?;
            mount_remount(
                &staged,
                MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV,
                c"",
            )
            .map_err(|error| {
                Error::Protocol(format!("could not make the grant read-only: {error}"))
            })?;
            staged
        }
        GrantMode::Write => {
            let staged = stage_bind(job)?;
            mount_remount(
                &staged,
                MountFlags::BIND | MountFlags::NOSUID | MountFlags::NODEV,
                c"",
            )
            .map_err(|error| Error::Protocol(format!("could not harden the grant: {error}")))?;
            staged
        }
    };

    let tree = unbox_sys::open_tree(&cstring_path(&staged)?)
        .map_err(|error| Error::Protocol(format!("could not clone the grant tree: {error}")))?;

    let mut guards = Vec::new();
    if job.mode == GrantMode::Write && job.guards {
        for rel in GUARDS {
            let source = job.source.join(rel);
            let Ok(canonical) = fs::canonicalize(&source) else {
                continue;
            };
            if !canonical.starts_with(&job.source) {
                continue;
            }
            let fd = unbox_sys::open_tree(&cstring_path(&canonical)?).map_err(|error| {
                Error::Protocol(format!("could not clone guard {}: {error}", rel))
            })?;
            guards.push((rel, fd));
        }
    }

    setns(&mnt, CloneFlags::CLONE_NEWNS).map_err(|error| {
        Error::Protocol(format!("could not join the sandbox mount ns: {error}"))
    })?;
    create_mountpoint(&home, &job.target, source_is_dir)?;
    unbox_sys::move_mount(tree.as_fd(), &cstring_path(&job.target)?)
        .map_err(|error| Error::Protocol(format!("could not attach the grant: {error}")))?;

    for (rel, fd) in guards {
        let destination = job.target.join(rel);
        if !destination.exists() {
            continue;
        }
        if let Err(error) = unbox_sys::move_mount(fd.as_fd(), &cstring_path(&destination)?) {
            let _ = unmount(&job.target, UnmountFlags::DETACH);
            return Err(Error::Protocol(format!(
                "could not attach guard {}: {error}",
                rel
            )));
        }
        if let Err(error) = mount_remount(
            &destination,
            MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV,
            c"",
        ) {
            let _ = unmount(&job.target, UnmountFlags::DETACH);
            return Err(Error::Protocol(format!(
                "could not make guard {} read-only: {error}",
                rel
            )));
        }
    }
    Ok(())
}

fn stage_bind(job: &GrantJob) -> Result<PathBuf> {
    let staged = job.scratch.join("root");
    let metadata = fs::symlink_metadata(&job.source).map_err(|source| Error::Io {
        path: job.source.clone(),
        source,
    })?;
    if metadata.is_dir() {
        fs::create_dir(&staged).map_err(|source| Error::Io {
            path: staged.clone(),
            source,
        })?;
    } else if metadata.is_file() {
        File::create(&staged).map_err(|source| Error::Io {
            path: staged.clone(),
            source,
        })?;
    } else {
        return Err(Error::InvalidArgument(format!(
            "grant source is not a file or directory: {}",
            job.source.display()
        )));
    }
    mount_bind(&job.source, &staged)
        .map_err(|error| Error::Protocol(format!("could not bind the grant source: {error}")))?;
    Ok(staged)
}

fn compose_overlay(job: &GrantJob) -> Result<PathBuf> {
    let lower = job.scratch.join("lower");
    let upper = job.scratch.join("upper");
    let work = job.scratch.join("work");
    let merged = job.scratch.join("merged");
    for dir in [&lower, &upper, &work, &merged] {
        fs::create_dir(dir).map_err(|source| Error::Io {
            path: dir.clone(),
            source,
        })?;
    }
    mount_bind(&job.source, &lower)
        .map_err(|error| Error::Protocol(format!("could not bind the overlay source: {error}")))?;
    let data = format!(
        "lowerdir={},upperdir={},workdir={},userxattr",
        lower.display(),
        upper.display(),
        work.display()
    );
    let data = cstring(&data)?;
    mount(
        "overlay",
        &merged,
        "overlay",
        MountFlags::empty(),
        Some(data.as_c_str()),
    )
    .map_err(|error| Error::Protocol(format!("could not compose the tmpfs grant: {error}")))?;
    Ok(merged)
}

pub fn detach_job(job: &DetachJob) -> Result<()> {
    if !session::process_alive(job.sandbox_pid, job.sandbox_start) {
        return Err(Error::NoSession(
            "the sandbox child is no longer running".into(),
        ));
    }
    if !job.target.is_absolute() {
        return Err(Error::InvalidArgument(
            "grant paths must be absolute".into(),
        ));
    }
    Grant::new(job.target.clone(), GrantMode::Read)?;
    let home = home()?;
    if !job.target.starts_with(&home) || job.target == home {
        return Err(Error::InvalidArgument(format!(
            "grant must be inside $HOME: {}",
            job.target.display()
        )));
    }
    let mnt =
        File::open(format!("/proc/{}/ns/mnt", job.sandbox_pid)).map_err(|source| Error::Io {
            path: PathBuf::from(format!("/proc/{}/ns/mnt", job.sandbox_pid)),
            source,
        })?;
    let userns = unbox_sys::ns_get_userns(mnt.as_fd()).map_err(|error| {
        Error::Protocol(format!("could not get the sandbox user namespace: {error}"))
    })?;
    setns(&userns, CloneFlags::CLONE_NEWUSER)
        .map_err(|error| Error::Protocol(format!("could not join the sandbox userns: {error}")))?;
    setns(&mnt, CloneFlags::CLONE_NEWNS).map_err(|error| {
        Error::Protocol(format!("could not join the sandbox mount ns: {error}"))
    })?;
    match unmount(&job.target, UnmountFlags::DETACH) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::INVAL) => Ok(()),
        Err(error) => Err(Error::Protocol(format!(
            "could not detach the grant: {error}"
        ))),
    }
}

pub fn validate_job(job: &GrantJob) -> Result<()> {
    if !session::process_alive(job.sandbox_pid, job.sandbox_start) {
        return Err(Error::NoSession(
            "the sandbox child is no longer running".into(),
        ));
    }
    if !job.source.is_absolute() || !job.target.is_absolute() {
        return Err(Error::InvalidArgument(
            "grant paths must be absolute".into(),
        ));
    }
    if job.source != job.target {
        return Err(Error::InvalidArgument(
            "a live grant must be attached at its canonical source path".into(),
        ));
    }
    Grant::new(job.source.clone(), job.mode)?;
    let canonical = fs::canonicalize(&job.source).map_err(|source| Error::Io {
        path: job.source.clone(),
        source,
    })?;
    if canonical != job.source {
        return Err(Error::InvalidArgument(format!(
            "grant source must be canonical: {}",
            job.source.display()
        )));
    }
    let scratch = job.scratch.to_string_lossy();
    if !scratch.starts_with("/tmp/unbox-grant-") {
        return Err(Error::InvalidArgument(format!(
            "grant workspace must be under /tmp/unbox-grant-*: {}",
            job.scratch.display()
        )));
    }
    Ok(())
}

fn create_mountpoint(home: &Path, target: &Path, directory: bool) -> Result<()> {
    create_parents(home, target)?;
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::InvalidArgument(format!(
                "grant target is a symlink: {}",
                target.display()
            )));
        }
        Ok(metadata) if directory && metadata.is_dir() => return Ok(()),
        Ok(metadata) if !directory && metadata.is_file() => return Ok(()),
        Ok(_) => {
            return Err(Error::InvalidArgument(format!(
                "grant target has the wrong type: {}",
                target.display()
            )));
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(Error::Io {
                path: target.to_path_buf(),
                source,
            });
        }
    }
    if directory {
        fs::create_dir(target).map_err(|source| Error::Io {
            path: target.to_path_buf(),
            source,
        })?;
    } else {
        File::create(target).map_err(|source| Error::Io {
            path: target.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn create_parents(home: &Path, target: &Path) -> Result<()> {
    let relative = target.strip_prefix(home).map_err(|_| {
        Error::InvalidArgument(format!("grant escapes $HOME: {}", target.display()))
    })?;
    let mut current = home.to_path_buf();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::InvalidArgument(format!(
                    "grant parent is a symlink: {}",
                    current.display()
                )));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(Error::InvalidArgument(format!(
                    "grant parent is not a directory: {}",
                    current.display()
                )));
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| Error::Io {
                    path: current.clone(),
                    source,
                })?;
                fs::set_permissions(&current, fs::Permissions::from_mode(0o755)).map_err(
                    |source| Error::Io {
                        path: current.clone(),
                        source,
                    },
                )?;
            }
            Err(source) => {
                return Err(Error::Io {
                    path: current.clone(),
                    source,
                });
            }
        }
    }
    Ok(())
}

fn tmpfs_size(size_mb: Option<u64>) -> String {
    let size = size_mb.unwrap_or(4096).clamp(64, 65_536);
    format!("size={size}m")
}

fn make_scratch() -> Result<PathBuf> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100 {
        let path = PathBuf::from(format!(
            "/tmp/unbox-grant-{}-{nanos:x}-{attempt}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).map_err(
                    |source| Error::Io {
                        path: path.clone(),
                        source,
                    },
                )?;
                return Ok(path);
            }
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(Error::Io { path, source }),
        }
    }
    Err(Error::Protocol("could not create a grant workspace".into()))
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| Error::InvalidArgument("HOME is not set".into()))
}

fn cstring(value: &str) -> Result<CString> {
    CString::new(value).map_err(|_| Error::InvalidArgument("value contains NUL".into()))
}

fn cstring_path(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument(format!("path contains NUL: {}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::prefix;
    use std::path::Path;
    use unbox_core::{Grant, GrantMode};

    #[test]
    fn a_parent_grant_cannot_shadow_a_nested_grant() {
        let grants = vec![Grant::new("/home/u/project/src", GrantMode::Read).unwrap()];
        assert!(super::contains_nested(
            &grants,
            std::path::Path::new("/home/u/project")
        ));
        assert!(!super::contains_nested(
            &grants,
            std::path::Path::new("/home/u/project/src")
        ));
        assert!(!super::contains_nested(
            &grants,
            std::path::Path::new("/home/u/project-secrets")
        ));
    }

    #[test]
    fn revoking_a_parent_removes_nested_entries() {
        assert!(prefix(
            Path::new("/home/u/project"),
            Path::new("/home/u/project/src")
        ));
        assert!(!prefix(
            Path::new("/home/u/project"),
            Path::new("/home/u/project-secrets")
        ));
    }

    #[test]
    fn tmpfs_size_is_bounded_and_defaults_to_four_gib() {
        assert_eq!(super::tmpfs_size(None), "size=4096m");
        assert_eq!(super::tmpfs_size(Some(700)), "size=700m");
        assert_eq!(super::tmpfs_size(Some(1)), "size=64m");
        assert_eq!(super::tmpfs_size(Some(999_999)), "size=65536m");
    }
}
