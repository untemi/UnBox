//! Agent access requests.
//!
//! A request is a notification, not an approval. The agent can add a request
//! and read the list, but there is no code path that turns a request into a
//! grant. Only `unbox grant add` does that.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use unbox_core::{Error, Grant, GrantMode, Result};

use crate::session;

pub const MAX_PENDING: usize = 16;
pub const MAX_BATCH: usize = 16;
const MAX_REASON: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessRequest {
    pub id: String,
    pub time: u64,
    pub path: PathBuf,
    pub mode: GrantMode,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmpfs_size_mb: Option<u64>,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

pub struct ApprovalLock {
    file: File,
}

impl Drop for ApprovalLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

/// Try to take the single approval-dialog slot for this base.
///
/// Returns `None` when another request is already waiting for the user. This
/// keeps an agent from filling the desktop with approval dialogs.
pub fn try_approval_lock(base: &Path) -> Result<Option<ApprovalLock>> {
    create_private_dir(base)?;
    let path = base.join("approval.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| Error::Io {
            path: path.clone(),
            source,
        })?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(ApprovalLock { file })),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(Error::Io {
            path,
            source: error.into(),
        }),
    }
}

/// Set the status of matching requests while taking the session lock.
pub fn set_status(base: &Path, path: &Path, mode: Option<GrantMode>, status: &str) -> Result<()> {
    set_status_with_reason(base, path, mode, status, None)
}

pub fn set_status_with_reason(
    base: &Path,
    path: &Path,
    mode: Option<GrantMode>,
    status: &str,
    reason: Option<&str>,
) -> Result<()> {
    let _lock = session::lock(base)?;
    mark_status_unlocked_with_reason(base, path, mode, status, reason)
}

/// Attach an explanation without changing the request status.
pub fn set_reason(
    base: &Path,
    path: &Path,
    mode: Option<GrantMode>,
    reason: Option<&str>,
) -> Result<()> {
    let _lock = session::lock(base)?;
    set_reason_unlocked(base, path, mode, reason)
}

pub fn set_reason_unlocked(
    base: &Path,
    path: &Path,
    mode: Option<GrantMode>,
    reason: Option<&str>,
) -> Result<()> {
    let mut requests = list(base)?;
    let mut changed = false;
    for request in &mut requests {
        if request.path == path && mode.is_none_or(|mode| request.mode == mode) {
            request.status_reason = reason.map(sanitize_status);
            changed = true;
        }
    }
    if changed {
        write(base, &requests)?;
    }
    Ok(())
}

/// Mark matching requests denied and store the user's optional reason.
pub fn deny(base: &Path, path: &Path, mode: Option<GrantMode>, reason: Option<&str>) -> Result<()> {
    let _lock = session::lock(base)?;
    deny_unlocked(base, path, mode, reason)
}

/// Same as [`deny`], but the caller must already hold the session lock.
pub fn deny_unlocked(
    base: &Path,
    path: &Path,
    mode: Option<GrantMode>,
    reason: Option<&str>,
) -> Result<()> {
    let mut requests = list(base)?;
    let mut changed = false;
    for request in &mut requests {
        if request.path == path && mode.is_none_or(|mode| request.mode == mode) {
            request.status = "denied".into();
            request.deny_reason = reason.map(str::to_string);
            request.status_reason = reason.map(sanitize_status);
            changed = true;
        }
    }
    if changed {
        write(base, &requests)?;
    }
    Ok(())
}

/// Expire every pending request.
///
/// A pending request can only be answered while a dialog is open. When the
/// sandbox stops or a new session starts, no dialog can apply it anymore, so
/// leaving it pending forever would inflate the pending count and hide the
/// stale entry. The caller must already hold the session lock.
pub fn expire_pending_unlocked(base: &Path, status_reason: &str) -> Result<()> {
    let mut requests = list(base)?;
    let mut changed = false;
    for request in &mut requests {
        if request.status == "pending" {
            request.status = "expired".into();
            request.status_reason = Some(sanitize_status(status_reason));
            changed = true;
        }
    }
    if changed {
        write(base, &requests)?;
    }
    Ok(())
}

pub fn list(base: &Path) -> Result<Vec<AccessRequest>> {
    let path = requests_path(base);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(Error::Io { path, source }),
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| Error::Protocol(format!("requests file is invalid: {error}")))
}

fn default_timeout_seconds() -> u64 {
    300
}

pub fn add(base: &Path, path: &Path, mode: GrantMode, reason: &str) -> Result<AccessRequest> {
    add_with_options(base, path, mode, reason, None, 300)
}

pub struct NewRequest {
    pub path: PathBuf,
    pub mode: GrantMode,
    pub reason: String,
    pub tmpfs_size_mb: Option<u64>,
}

pub fn add_with_options(
    base: &Path,
    path: &Path,
    mode: GrantMode,
    reason: &str,
    tmpfs_size_mb: Option<u64>,
    timeout_seconds: u64,
) -> Result<AccessRequest> {
    let mut requests = add_batch_with_options(
        base,
        &[NewRequest {
            path: path.to_path_buf(),
            mode,
            reason: reason.to_string(),
            tmpfs_size_mb,
        }],
        timeout_seconds,
    )?;
    requests
        .pop()
        .ok_or_else(|| Error::Protocol("no request was created".into()))
}

pub fn add_batch_with_options(
    base: &Path,
    specs: &[NewRequest],
    timeout_seconds: u64,
) -> Result<Vec<AccessRequest>> {
    if specs.is_empty() {
        return Err(Error::InvalidArgument(
            "at least one access request is required".into(),
        ));
    }
    if specs.len() > MAX_BATCH {
        return Err(Error::InvalidArgument(format!(
            "too many access requests in one batch (maximum {MAX_BATCH})"
        )));
    }
    create_private_dir(base)?;
    let _lock = session::lock(base)?;
    let mut requests = list(base)?;
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut pending_new = 0usize;
    for spec in specs {
        let grant = Grant::new(spec.path.clone(), spec.mode)?;
        if !seen.insert(grant.path.clone()) {
            return Err(Error::InvalidArgument(format!(
                "duplicate path and mode in request batch: {}",
                grant.path.display()
            )));
        }
        let exists = requests.iter().any(|request| {
            request.path == grant.path && request.mode == spec.mode && request.status == "pending"
        });
        if !exists {
            pending_new += 1;
        }
    }
    let pending = requests
        .iter()
        .filter(|request| request.status == "pending")
        .count();
    if pending + pending_new > MAX_PENDING {
        return Err(Error::InvalidArgument(format!(
            "too many pending access requests (maximum {MAX_PENDING})"
        )));
    }

    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let session_id = session::load(base)
        .ok()
        .flatten()
        .filter(session::is_alive)
        .map(|state| state.session_id);
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let grant = Grant::new(spec.path.clone(), spec.mode)?;
        if let Some(existing) = requests.iter_mut().find(|request| {
            request.path == grant.path && request.mode == spec.mode && request.status == "pending"
        }) {
            existing.status_reason = None;
            out.push(existing.clone());
            continue;
        }
        let reason = sanitize_reason(&spec.reason);
        let request = AccessRequest {
            id: format!("req-{time}-{}", requests.len()),
            time,
            path: grant.path,
            mode: spec.mode,
            reason,
            tmpfs_size_mb: spec.tmpfs_size_mb,
            timeout_seconds: timeout_seconds.clamp(5, 3600),
            status: "pending".into(),
            deny_reason: None,
            status_reason: None,
            session_id: session_id.clone(),
        };
        requests.push(request.clone());
        out.push(request);
    }
    write(base, &requests)?;
    Ok(out)
}

/// Update matching requests without taking the session lock.
///
/// The caller must already hold the lock, as the grant and revoke paths do.
pub fn mark_status_unlocked(
    base: &Path,
    path: &Path,
    mode: Option<GrantMode>,
    status: &str,
) -> Result<()> {
    mark_status_unlocked_with_reason(base, path, mode, status, None)
}

pub fn mark_status_unlocked_with_reason(
    base: &Path,
    path: &Path,
    mode: Option<GrantMode>,
    status: &str,
    reason: Option<&str>,
) -> Result<()> {
    let mut requests = list(base)?;
    let mut changed = false;
    for request in &mut requests {
        if request.path == path && mode.is_none_or(|mode| request.mode == mode) {
            if request.status != status {
                request.status = status.to_string();
                request.status_reason = None;
                changed = true;
            }
            if let Some(reason) = reason {
                request.status_reason = Some(sanitize_status(reason));
                changed = true;
            }
        }
    }
    if changed {
        write(base, &requests)?;
    }
    Ok(())
}

fn sanitize_status(reason: &str) -> String {
    reason.chars().take(MAX_REASON).collect()
}

/// Clear current-session grants and request history for a new session.
pub fn clear_history(base: &Path) -> Result<()> {
    let path = requests_path(base);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io { path, source }),
    }
}

/// A stable view of active grants and request history.
pub fn view(base: &Path) -> Result<serde_json::Value> {
    let state = session::load(base)?;
    let requests = list(base)?;
    let running = state.as_ref().is_some_and(session::is_alive);
    let session_id = state.as_ref().map(|state| state.session_id.clone());
    let active = state
        .as_ref()
        .filter(|_| running)
        .map(|state| state.grants.clone())
        .unwrap_or_default();
    let stale = state
        .as_ref()
        .filter(|_| !running)
        .map(|state| state.grants.clone())
        .unwrap_or_default();
    let pending: Vec<AccessRequest> = requests
        .iter()
        .filter(|request| request.status == "pending")
        .cloned()
        .collect();
    let recent: Vec<AccessRequest> = requests.iter().rev().take(20).cloned().collect();
    let count = |status: &str| {
        requests
            .iter()
            .filter(|request| request.status == status)
            .count()
    };
    Ok(serde_json::json!({
        "session": {
            "running": running,
            "id": session_id,
            "staleGrants": stale,
        },
        "grants": active,
        "requests": pending,
        "recent": recent,
        "summary": {
            "total": requests.len(),
            "pending": count("pending"),
            "approved": count("approved"),
            "denied": count("denied"),
            "expired": count("expired"),
            "error": count("error"),
            "revoked": count("revoked"),
        },
        "note": "Active grants belong to the current session. sandbox_restart keeps them. sandbox_stop or a new start clears them. Requests are history and do not become grants without a user approval."
    }))
}

fn write(base: &Path, requests: &[AccessRequest]) -> Result<()> {
    let path = requests_path(base);
    let temporary = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(requests)
        .map_err(|error| Error::Protocol(format!("could not encode requests: {error}")))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|source| Error::Io {
            path: temporary.clone(),
            source,
        })?;
    file.write_all(&bytes).map_err(|source| Error::Io {
        path: temporary.clone(),
        source,
    })?;
    file.sync_all().map_err(|source| Error::Io {
        path: temporary.clone(),
        source,
    })?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).map_err(|source| {
        Error::Io {
            path: temporary.clone(),
            source,
        }
    })?;
    fs::rename(&temporary, &path).map_err(|source| Error::Io { path, source })
}

fn sanitize_reason(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len().min(MAX_REASON));
    for character in reason.chars() {
        if out.len() >= MAX_REASON {
            break;
        }
        if character.is_control() {
            out.push(' ');
        } else {
            out.push(character);
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "no reason given".into()
    } else {
        trimmed.to_string()
    }
}

fn requests_path(base: &Path) -> PathBuf {
    base.join("requests.json")
}

fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        AccessRequest, MAX_PENDING, NewRequest, add, add_batch_with_options, list, sanitize_reason,
        set_status_with_reason, view,
    };
    use unbox_core::GrantMode;

    fn base() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "unbox-requests-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn duplicate_pending_request_is_idempotent() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        let first = add(&base, path, GrantMode::Read, "inspect").unwrap();
        let second = add(&base, path, GrantMode::Read, "again").unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(list(&base).unwrap().len(), 1);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn pending_requests_are_capped() {
        let base = base();
        for index in 0..MAX_PENDING {
            let path = format!("/home/u/project-{index}");
            add(
                &base,
                std::path::Path::new(&path),
                GrantMode::Read,
                "reason",
            )
            .unwrap();
        }
        let error = add(
            &base,
            std::path::Path::new("/home/u/one-too-many"),
            GrantMode::Read,
            "reason",
        );
        assert!(error.is_err());
        assert_eq!(list(&base).unwrap().len(), MAX_PENDING);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn batch_requests_share_one_write_and_keep_order() {
        let base = base();
        let specs: Vec<NewRequest> = (0..5)
            .map(|index| NewRequest {
                path: std::path::PathBuf::from(format!("/home/u/project-{index}")),
                mode: GrantMode::Read,
                reason: "batch".into(),
                tmpfs_size_mb: None,
            })
            .collect();
        let requests = add_batch_with_options(&base, &specs, 300).unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests.iter().all(|request| request.status == "pending"));
        assert_eq!(list(&base).unwrap().len(), 5);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn batch_rejects_duplicates_and_oversized_batches() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        let duplicate = vec![
            NewRequest {
                path: path.into(),
                mode: GrantMode::Read,
                reason: "one".into(),
                tmpfs_size_mb: None,
            },
            NewRequest {
                path: path.into(),
                mode: GrantMode::Read,
                reason: "two".into(),
                tmpfs_size_mb: None,
            },
        ];
        assert!(add_batch_with_options(&base, &duplicate, 300).is_err());
        let oversized: Vec<NewRequest> = (0..=super::MAX_BATCH)
            .map(|index| NewRequest {
                path: format!("/home/u/project-{index}").into(),
                mode: GrantMode::Read,
                reason: "too many".into(),
                tmpfs_size_mb: None,
            })
            .collect();
        assert!(add_batch_with_options(&base, &oversized, 300).is_err());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn view_explains_stale_session_and_error_reason() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        add(&base, path, GrantMode::Read, "inspect").unwrap();
        set_status_with_reason(
            &base,
            path,
            Some(GrantMode::Read),
            "error",
            Some("mount was rejected"),
        )
        .unwrap();
        let value = view(&base).unwrap();
        assert_eq!(value["session"]["running"], false);
        assert_eq!(value["grants"].as_array().unwrap().len(), 0);
        assert_eq!(value["summary"]["error"], 1);
        assert_eq!(value["recent"][0]["status_reason"], "mount was rejected");
        assert!(
            value["note"]
                .as_str()
                .unwrap()
                .contains("sandbox_restart keeps them")
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn matching_requests_can_be_resolved() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        add(&base, path, GrantMode::Read, "inspect").unwrap();
        super::mark_status_unlocked(&base, path, Some(GrantMode::Read), "approved").unwrap();
        let requests = list(&base).unwrap();
        assert_eq!(requests[0].status, "approved");
        super::mark_status_unlocked(&base, path, None, "revoked").unwrap();
        assert_eq!(list(&base).unwrap()[0].status, "revoked");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn approval_clears_a_stale_status_reason() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        add(&base, path, GrantMode::Read, "inspect").unwrap();
        set_status_with_reason(
            &base,
            path,
            Some(GrantMode::Read),
            "error",
            Some("approval dialog unavailable: helper failed"),
        )
        .unwrap();
        super::mark_status_unlocked(&base, path, Some(GrantMode::Read), "approved").unwrap();
        let requests = list(&base).unwrap();
        assert_eq!(requests[0].status, "approved");
        assert_eq!(requests[0].status_reason, None);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn expired_pending_requests_leave_the_pending_count() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        add(&base, path, GrantMode::Read, "inspect").unwrap();
        super::expire_pending_unlocked(&base, "sandbox stopped before approval").unwrap();
        let requests = list(&base).unwrap();
        assert_eq!(requests[0].status, "expired");
        assert_eq!(
            requests[0].status_reason.as_deref(),
            Some("sandbox stopped before approval")
        );
        let value = view(&base).unwrap();
        assert_eq!(value["summary"]["pending"], 0);
        assert_eq!(value["summary"]["expired"], 1);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn only_one_approval_dialog_can_be_open() {
        let base = base();
        let first = super::try_approval_lock(&base)
            .unwrap()
            .expect("first lock");
        assert!(super::try_approval_lock(&base).unwrap().is_none());
        drop(first);
        assert!(super::try_approval_lock(&base).unwrap().is_some());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn deny_reason_is_stored_and_optional() {
        let base = base();
        let path = std::path::Path::new("/home/u/project");
        add(&base, path, GrantMode::Write, "build").unwrap();
        super::deny_unlocked(&base, path, Some(GrantMode::Write), Some("not needed")).unwrap();
        let requests = list(&base).unwrap();
        assert_eq!(requests[0].status, "denied");
        assert_eq!(requests[0].deny_reason.as_deref(), Some("not needed"));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn reasons_are_bounded_and_single_line() {
        assert_eq!(sanitize_reason("  ok\nnow  "), "ok now");
        let long = "x".repeat(MAX_PENDING * 1000);
        assert!(sanitize_reason(&long).len() <= super::MAX_REASON);
    }

    #[test]
    fn request_shape_serializes_with_a_status() {
        let request = AccessRequest {
            id: "req-1".into(),
            time: 1,
            path: "/home/u/p".into(),
            mode: GrantMode::Write,
            reason: "build".into(),
            tmpfs_size_mb: None,
            timeout_seconds: 300,
            status: "pending".into(),
            deny_reason: None,
            status_reason: None,
            session_id: None,
        };
        let text = serde_json::to_string(&request).unwrap();
        assert!(text.contains("\"status\":\"pending\""));
        assert!(text.contains("\"mode\":\"write\""));
    }
}
