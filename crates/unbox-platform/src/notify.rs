//! Desktop notifications for access requests.
//!
//! The MCP server is a background process, so the user does not see its
//! stderr. A request is only useful if it reaches the user's desktop. This
//! module talks to the standard `org.freedesktop.Notifications` service.
//!
//! `notify-send` is the usual client, but it can be broken by a libnotify
//! mismatch. The primary path uses `gdbus`, which talks to the same service
//! without linking libnotify. `notify-send` is only a fallback.

use std::process::{Command, Stdio};

use unbox_core::{Error, Result};

use crate::requests::AccessRequest;

pub fn access_request(request: &AccessRequest) -> Result<()> {
    if std::env::var_os("UNBOX_NO_NOTIFY").is_some() {
        return Ok(());
    }

    let summary = format!(
        "UnBox access request: {} {}",
        request.mode.as_str(),
        request.path.display()
    );
    let body = format!(
        "The agent asked for {} access.\n\nPath: {}\nReason: {}\n\nApprove on the host:\nunbox grant add {} --mode {}",
        request.mode.as_str(),
        request.path.display(),
        request.reason,
        request.path.display(),
        request.mode.as_str()
    );

    if let Err(gdbus_error) = gdbus(&summary, &body) {
        if notify_send(&summary, &body).is_ok() {
            return Ok(());
        }
        return Err(Error::Protocol(format!(
            "could not send a desktop notification: {gdbus_error}"
        )));
    }
    Ok(())
}

fn gdbus(summary: &str, body: &str) -> std::io::Result<()> {
    let status = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "UnBox",
            "0",
            "dialog-information",
            summary,
            body,
            "[]",
            "{}",
            "12000",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("gdbus exited with {status}")))
    }
}

fn notify_send(summary: &str, body: &str) -> std::io::Result<()> {
    let status = Command::new("notify-send")
        .args([
            "-a",
            "UnBox",
            "-u",
            "normal",
            "-i",
            "dialog-information",
            summary,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "notify-send exited with {status}"
        )))
    }
}
