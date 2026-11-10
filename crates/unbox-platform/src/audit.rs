//! Append-only audit log for access decisions.
//!
//! The log is one JSON object per line. It records who acted, what path and
//! mode were involved, and when. It is written by the CLI that performs the
//! action, never by the sandbox.

use std::fs::{OpenOptions, create_dir_all, set_permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use unbox_core::{Error, GrantMode, Result};

use crate::session::boot_id;

pub fn record(
    base: &Path,
    action: &str,
    path: &Path,
    mode: Option<GrantMode>,
    actor: &str,
    detail: Option<&str>,
) -> Result<()> {
    create_dir_all(base).map_err(|source| Error::Io {
        path: base.to_path_buf(),
        source,
    })?;
    set_permissions(base, std::fs::Permissions::from_mode(0o700)).map_err(|source| Error::Io {
        path: base.to_path_buf(),
        source,
    })?;

    let log = base.join("audit.log");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log)
        .map_err(|source| Error::Io {
            path: log.clone(),
            source,
        })?;

    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let mut entry = json!({
        "time": time,
        "boot_id": boot_id(),
        "actor": actor,
        "action": action,
        "path": path.display().to_string(),
    });
    if let Some(mode) = mode
        && let Some(object) = entry.as_object_mut()
    {
        object.insert("mode".into(), json!(mode.as_str()));
    }
    if let Some(detail) = detail
        && let Some(object) = entry.as_object_mut()
    {
        object.insert("detail".into(), json!(detail));
    }

    let mut line = serde_json::to_vec(&entry)
        .map_err(|error| Error::Protocol(format!("could not encode audit entry: {error}")))?;
    line.push(b'\n');
    file.write_all(&line)
        .map_err(|source| Error::Io { path: log, source })?;
    Ok(())
}
