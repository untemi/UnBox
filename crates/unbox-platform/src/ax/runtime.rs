//! Start and reuse the sandbox AX bridge.

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use unbox_core::{Error as CoreError, Result as CoreResult, SessionState};

use super::client::AxClient;
use super::{Error, Result};
use crate::sway::SwayClient;

const SCRIPT: &str = include_str!("axbridge.py");

pub fn bridge_path(state: &SessionState) -> std::path::PathBuf {
    state.run.join("ax.sock")
}

pub fn script_path(state: &SessionState) -> std::path::PathBuf {
    state.run.join("axbridge.py")
}

pub fn ensure(state: &SessionState) -> CoreResult<AxClient> {
    let sandbox_pid = state
        .sandbox_pid
        .ok_or_else(|| CoreError::Protocol("state has no sandbox pid".into()))?;
    let socket = bridge_path(state);
    let script = script_path(state);
    install_script(&script).map_err(core)?;

    if is_socket(&socket) {
        match connect(state, sandbox_pid, &socket) {
            Ok(client) => return Ok(client),
            Err(_) => remove_stale(&socket),
        }
    } else if socket.exists() || fs::symlink_metadata(&socket).is_ok() {
        remove_stale(&socket);
    }

    let uid = super::client::expected_uid();
    let command = format!("/usr/bin/python3 /run/user/{uid}/axbridge.py /run/user/{uid}/ax.sock");
    let sway_socket = state
        .sway_sock
        .clone()
        .ok_or_else(|| CoreError::Protocol("state has no Sway socket".into()))?;
    SwayClient::connect(sway_socket)
        .map_err(|error| CoreError::Protocol(error.to_string()))?
        .exec(&command)
        .map_err(|error| CoreError::Protocol(error.to_string()))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if is_socket(&socket)
            && let Ok(client) = connect(state, sandbox_pid, &socket)
        {
            return Ok(client);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(CoreError::Protocol(
        "ax_unavailable: bridge did not start".into(),
    ))
}

fn connect(state: &SessionState, sandbox_pid: u32, socket: &Path) -> CoreResult<AxClient> {
    let _ = state;
    let mut client = AxClient::connect(socket, sandbox_pid).map_err(core)?;
    client.ping().map_err(core)?;
    Ok(client)
}

fn install_script(path: &Path) -> Result<()> {
    if let Ok(current) = fs::read(path)
        && current == SCRIPT.as_bytes()
    {
        return Ok(());
    }
    let temporary = path.with_extension("py.tmp");
    fs::write(&temporary, SCRIPT)?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    fs::rename(&temporary, path)?;
    Ok(())
}

fn remove_stale(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

fn core(error: Error) -> CoreError {
    match error {
        Error::Unavailable(message) => CoreError::Protocol(message),
        Error::Protocol(message) => CoreError::Protocol(message),
        Error::Io(source) => CoreError::Io {
            path: std::path::PathBuf::from("ax.sock"),
            source,
        },
    }
}
