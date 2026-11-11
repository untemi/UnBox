use std::path::PathBuf;

use unbox_core::SessionState;

pub mod doctor;
pub mod exec;
pub mod grant;
pub mod internal_axbridge;
pub mod internal_grant;
pub mod restart;
pub mod shot;
pub mod start;
pub mod status;
pub mod stop;
pub mod windows;

pub fn base() -> PathBuf {
    unbox_platform::base()
}

pub fn state() -> anyhow::Result<Option<SessionState>> {
    Ok(unbox_platform::session::load(&base())?)
}

pub fn live_state() -> anyhow::Result<Option<SessionState>> {
    let state = state()?;
    if let Some(state) = &state
        && !unbox_platform::session::is_alive(state)
    {
        anyhow::bail!("no_session: the recorded session is not running");
    }
    Ok(state)
}

pub fn expand_path(path: &std::path::Path) -> anyhow::Result<PathBuf> {
    let text = path.to_string_lossy();
    if text == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("HOME is not set"));
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return Ok(std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?
            .join(rest));
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}
