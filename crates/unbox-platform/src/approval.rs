//! Graphical approval for access requests.
//!
//! The MCP server records a request and then opens a modal Approve/Deny
//! dialog on the user's desktop. The dialog is the approval. The MCP has no
//! tool that approves a request, so the agent cannot make the decision for the
//! user.
//!
//! The primary UI is the sibling `unbox-approval` binary, a small GTK4 app.
//! If it is missing, the helper falls back to `zenity`. Both are real windows
//! with real button clicks. If neither is available, the caller falls back to
//! the pending-request list and a notification.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use unbox_core::GrantMode;

use crate::requests::AccessRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Approved,
    ApprovedSelected(Vec<String>),
    Denied { reason: Option<String> },
    TimedOut,
    Unavailable(String),
}

pub fn ask(request: &AccessRequest) -> Decision {
    ask_with_timeout(request, approval_timeout())
}

pub fn ask_with_timeout(request: &AccessRequest, timeout: u64) -> Decision {
    let timeout = timeout.clamp(5, 3600);
    if let Some(dialog) = dialog_binary() {
        return run_dialog(&dialog, request, timeout);
    }
    zenity_ask(request, timeout)
}

pub fn ask_batch_with_timeout(requests: &[AccessRequest], timeout: u64) -> Decision {
    let timeout = timeout.clamp(5, 3600);
    if requests.is_empty() {
        return Decision::Unavailable("no access requests".into());
    }
    if let Some(dialog) = dialog_binary() {
        return run_dialog_batch(&dialog, requests, timeout);
    }
    zenity_ask_batch(requests, timeout)
}

fn dialog_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join("unbox-approval");
    path.is_file().then_some(path)
}

fn run_dialog(path: &Path, request: &AccessRequest, timeout: u64) -> Decision {
    let output = Command::new(path)
        .env("PATH", "/usr/bin:/bin")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        .env("GDK_BACKEND", "wayland")
        .arg("--path")
        .arg(&request.path)
        .arg("--mode")
        .arg(request.mode.as_str())
        .arg("--reason")
        .arg(&request.reason)
        .arg("--tmpfs-size-mb")
        .arg(request.tmpfs_size_mb.unwrap_or(0).to_string())
        .arg("--timeout")
        .arg(timeout.to_string())
        .stdin(Stdio::null())
        .output();
    decision_from_output(output, "unbox-approval")
}

fn run_dialog_batch(path: &Path, requests: &[AccessRequest], timeout: u64) -> Decision {
    let file = match write_batch_file(requests) {
        Ok(file) => file,
        Err(error) => return Decision::Unavailable(error),
    };
    let selection = file.with_extension("selection.json");
    let output = Command::new(path)
        .env("PATH", "/usr/bin:/bin")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        .env("GDK_BACKEND", "wayland")
        .arg("--requests-file")
        .arg(&file)
        .arg("--selection-file")
        .arg(&selection)
        .arg("--timeout")
        .arg(timeout.to_string())
        .stdin(Stdio::null())
        .output();
    let selected = match fs::read(&selection) {
        Ok(bytes) => match serde_json::from_slice::<Vec<String>>(&bytes) {
            Ok(ids) => Some(ids),
            Err(error) => {
                let _ = fs::remove_file(&file);
                let _ = fs::remove_file(&selection);
                return Decision::Unavailable(format!("invalid selection file: {error}"));
            }
        },
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            let _ = fs::remove_file(&file);
            let _ = fs::remove_file(&selection);
            return Decision::Unavailable(format!("could not read the selection file: {error}"));
        }
    };
    let _ = fs::remove_file(&file);
    let _ = fs::remove_file(&selection);
    match output {
        // Exit 0 is approval. A selection file narrows it to the checked rows;
        // without one the dialog approved the whole batch.
        Ok(output) if output.status.success() => match selected {
            Some(ids) => Decision::ApprovedSelected(ids),
            None => Decision::Approved,
        },
        Ok(output) => failure_from_output(&output, "unbox-approval"),
        Err(error) => Decision::Unavailable(format!("could not start unbox-approval: {error}")),
    }
}

fn write_batch_file(requests: &[AccessRequest]) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "unbox-approval-{}-{nanos}.json",
        std::process::id()
    ));
    let bytes = serde_json::to_vec(requests)
        .map_err(|error| format!("could not encode access requests: {error}"))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| format!("could not create the approval request file: {error}"))?;
    file.write_all(&bytes)
        .map_err(|error| format!("could not write the approval request file: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("could not sync the approval request file: {error}"))?;
    Ok(path)
}

fn decision_from_output(
    output: Result<std::process::Output, std::io::Error>,
    name: &str,
) -> Decision {
    match output {
        Ok(output) if output.status.success() => Decision::Approved,
        Ok(output) => failure_from_output(&output, name),
        Err(error) => Decision::Unavailable(format!("could not start {name}: {error}")),
    }
}

fn failure_from_output(output: &std::process::Output, name: &str) -> Decision {
    match output.status.code() {
        Some(1) => {
            let reason = String::from_utf8_lossy(&output.stdout).trim().to_string();
            Decision::Denied {
                reason: if reason.is_empty() {
                    None
                } else {
                    Some(reason)
                },
            }
        }
        Some(5) => Decision::TimedOut,
        other => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            Decision::Unavailable(if detail.is_empty() {
                format!("{name} exited with {other:?}")
            } else {
                detail.to_string()
            })
        }
    }
}

fn zenity_ask(request: &AccessRequest, timeout: u64) -> Decision {
    let text = dialog_text(request);
    let status = Command::new("/usr/bin/zenity")
        .env("PATH", "/usr/bin:/bin")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        .env("GDK_BACKEND", "wayland")
        .arg("--question")
        .arg("--title=UnBox access request")
        .arg("--no-markup")
        .arg("--modal")
        .arg("--default-cancel")
        .arg("--ok-label=Approve")
        .arg("--cancel-label=Deny")
        .arg("--width=560")
        .arg(format!("--timeout={timeout}"))
        .arg("--icon=dialog-question")
        .arg(format!("--text={text}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(status) if status.success() => Decision::Approved,
        Ok(status) => match status.code() {
            Some(1) => Decision::Denied { reason: None },
            Some(5) => Decision::TimedOut,
            other => Decision::Unavailable(format!("zenity exited with {other:?}")),
        },
        Err(error) => Decision::Unavailable(error.to_string()),
    }
}

fn zenity_ask_batch(requests: &[AccessRequest], timeout: u64) -> Decision {
    let text = batch_dialog_text(requests);
    let status = Command::new("/usr/bin/zenity")
        .env("PATH", "/usr/bin:/bin")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        .env("GDK_BACKEND", "wayland")
        .arg("--question")
        .arg("--title=UnBox access requests")
        .arg("--no-markup")
        .arg("--modal")
        .arg("--default-cancel")
        .arg("--ok-label=Approve all")
        .arg("--cancel-label=Deny")
        .arg("--width=620")
        .arg(format!("--timeout={timeout}"))
        .arg("--icon=dialog-question")
        .arg(format!("--text={text}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(status) if status.success() => Decision::Approved,
        Ok(status) => match status.code() {
            Some(1) => Decision::Denied { reason: None },
            Some(5) => Decision::TimedOut,
            other => Decision::Unavailable(format!("zenity exited with {other:?}")),
        },
        Err(error) => Decision::Unavailable(error.to_string()),
    }
}

fn batch_dialog_text(requests: &[AccessRequest]) -> String {
    let mut text = format!(
        "The agent is asking for access to {} paths.\n",
        requests.len()
    );
    for (index, request) in requests.iter().enumerate() {
        text.push_str(&format!(
            "\n{}. {}: {}\n   Reason: {}\n",
            index + 1,
            request.mode.as_str(),
            request.path.display(),
            request.reason
        ));
    }
    text.push_str("\nOnly you can approve. Approve all of these?");
    text
}

fn approval_timeout() -> u64 {
    std::env::var("UNBOX_APPROVAL_TIMEOUT")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(5, 3600))
        .unwrap_or(300)
}

pub fn no_session() {
    let _ = Command::new("/usr/bin/zenity")
        .env("PATH", "/usr/bin:/bin")
        .env("NO_AT_BRIDGE", "1")
        .env("GTK_A11Y", "none")
        .env("GDK_BACKEND", "wayland")
        .arg("--info")
        .arg("--title=UnBox")
        .arg("--no-markup")
        .arg("--modal")
        .arg("--width=480")
        .arg("--timeout=30")
        .arg("--icon=dialog-information")
        .arg("--text=No sandbox session is running.\n\nStart one with:\nunbox start\n\nThen ask the agent to request access again.")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn dialog_text(request: &AccessRequest) -> String {
    let scope = match request.mode {
        GrantMode::Read => "The agent can read this path and everything under it.",
        GrantMode::Tmpfs => {
            "The agent can write here, but host files are not changed and changes disappear at stop."
        }
        GrantMode::Write => {
            "The agent can modify or delete the real files here. This persists after stop."
        }
    };
    format!(
        "The agent is asking for {} access.\n\nPath:\n{}\n\n{}\n{}\n\nReason (untrusted text):\n{}\n\nRequest: {}\n\nApprove this request?",
        request.mode.as_str(),
        request.path.display(),
        scope,
        request
            .tmpfs_size_mb
            .map(|size| format!("Temporary space: up to {size} MiB."))
            .unwrap_or_default(),
        request.reason,
        request.id
    )
}

#[cfg(test)]
mod tests {
    use super::dialog_text;
    use crate::requests::AccessRequest;
    use unbox_core::GrantMode;

    fn request(mode: GrantMode) -> AccessRequest {
        AccessRequest {
            id: "req-1".into(),
            time: 1,
            path: "/home/u/project".into(),
            mode,
            reason: "build the project".into(),
            tmpfs_size_mb: None,
            timeout_seconds: 300,
            status: "pending".into(),
            deny_reason: None,
            status_reason: None,
            session_id: None,
        }
    }

    #[test]
    fn dialog_names_the_path_mode_and_reason() {
        let text = dialog_text(&request(GrantMode::Read));
        assert!(text.contains("/home/u/project"));
        assert!(text.contains("read access"));
        assert!(text.contains("build the project"));
        assert!(text.contains("read this path"));
    }

    #[test]
    fn dialog_warns_about_persistent_writes() {
        let text = dialog_text(&request(GrantMode::Write));
        assert!(text.contains("modify or delete"));
        assert!(text.contains("persists after stop"));
    }

    #[test]
    fn dialog_explains_tmpfs() {
        let text = dialog_text(&request(GrantMode::Tmpfs));
        assert!(text.contains("not changed"));
        assert!(text.contains("disappear at stop"));
    }
}
