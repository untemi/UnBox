//! Native desktop live-preview engine (`unbox watch` / `unbox live`).
//!
//! Connects to running UnBox compositor sessions over host-only `ctl.sock` +
//! zero-copy shared memory (`watch-fb-*.shm`), renders live frames via `egui`
//! (`eframe` + `wgpu`), and composites vector kinetic overlays, spring-damped
//! Skydive follow-cam zoom/pan, and a resizable action ticker HUD.

pub mod camera;
pub mod font;
pub mod gui;
pub mod hud;
pub mod kinetic;

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::json;
use unbox_compositor::session;
use unbox_core::RegisteredSession;

pub struct WatchOptions {
    pub extra_base: Option<PathBuf>,
    pub list: bool,
    pub json: bool,
    pub session_selector: Option<String>,
    pub fps: u32,
    pub follow: bool,
    pub hud: bool,
    pub trails: bool,
    pub picker: bool,
}

/// Print all discovered live UnBox sessions across the host.
pub fn list_sessions(extra_base: Option<&Path>, as_json: bool) -> Result<()> {
    let extra: Vec<PathBuf> = extra_base
        .map(|p| vec![p.to_path_buf()])
        .unwrap_or_default();
    let sessions = session::discover_sessions(&extra);

    if as_json {
        let items: Vec<_> = sessions
            .iter()
            .enumerate()
            .map(|(idx, reg)| {
                json!({
                    "index": idx + 1,
                    "session_id": reg.state.session_id,
                    "name": reg.state.name,
                    "daemon_pid": reg.state.daemon_pid,
                    "resolution": reg.state.resolution.to_string(),
                    "width": reg.state.resolution.width,
                    "height": reg.state.resolution.height,
                    "gpu": reg.state.policy.gpu,
                    "net": reg.state.policy.net,
                    "sandbox": reg.state.policy.enabled,
                    "mounts": reg.state.policy.mounts.len(),
                    "base": reg.state.paths.base,
                    "ctl_sock": reg.state.paths.ctl_sock,
                    "started_at_ms": reg.started_at_ms,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }

    if sessions.is_empty() {
        println!("No active UnBox sessions found.");
        return Ok(());
    }

    println!(
        "{:<4} {:<24} {:<10} {:<6} {:<8} BASE",
        "#", "SESSION", "RES", "MODE", "PID"
    );
    for (idx, reg) in sessions.iter().enumerate() {
        let mode = if reg.state.policy.gpu { "GPU" } else { "CPU" };
        println!(
            "{:<4} {:<24} {:<10} {:<6} {:<8} {}",
            idx + 1,
            reg.state.display_name(),
            reg.state.resolution,
            mode,
            reg.state.daemon_pid,
            reg.state.paths.base.display()
        );
    }
    Ok(())
}

/// Match a user-supplied `--session` selector against discovered sessions
/// (1-based index, exact session_id, display name, session_id prefix, or base
/// path substring). Returns `None` for empty selectors.
pub fn select_session_index(sessions: &[RegisteredSession], selector: &str) -> Option<usize> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(idx_1) = trimmed.parse::<usize>()
        && idx_1 >= 1
        && idx_1 <= sessions.len()
    {
        return Some(idx_1 - 1);
    }
    let needle = trimmed.to_ascii_lowercase();
    sessions
        .iter()
        .position(|s| s.state.session_id.to_ascii_lowercase() == needle)
        .or_else(|| {
            sessions
                .iter()
                .position(|s| s.state.display_name().to_ascii_lowercase() == needle)
        })
        .or_else(|| {
            sessions
                .iter()
                .position(|s| s.state.session_id.to_ascii_lowercase().starts_with(&needle))
        })
        .or_else(|| {
            sessions.iter().position(|s| {
                s.state
                    .paths
                    .base
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(&needle)
            })
        })
}

/// Match a user-supplied selector uniquely (used by destructive commands such
/// as `unbox stop <selector>`). Returns `Ok(None)` for empty or unmatched
/// selectors and `Err` when multiple sessions match.
pub fn select_session_unique(
    sessions: &[RegisteredSession],
    selector: &str,
) -> Result<Option<usize>> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Ok(idx_1) = trimmed.parse::<usize>()
        && idx_1 >= 1
        && idx_1 <= sessions.len()
    {
        return Ok(Some(idx_1 - 1));
    }
    let needle = trimmed.to_ascii_lowercase();
    let pick_unique = |matches: Vec<usize>, kind: &str| -> Result<Option<usize>> {
        match matches.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some(*only)),
            _ => bail!(
                "ambiguous session selector '{trimmed}' matched {} sessions by {kind}; pass an exact session_id",
                matches.len()
            ),
        }
    };

    if let Some(i) = sessions
        .iter()
        .position(|s| s.state.session_id.to_ascii_lowercase() == needle)
    {
        return Ok(Some(i));
    }
    let by_name: Vec<usize> = sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| s.state.display_name().to_ascii_lowercase() == needle)
        .map(|(i, _)| i)
        .collect();
    if let Some(i) = pick_unique(by_name, "name")? {
        return Ok(Some(i));
    }
    let by_prefix: Vec<usize> = sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| s.state.session_id.to_ascii_lowercase().starts_with(&needle))
        .map(|(i, _)| i)
        .collect();
    if let Some(i) = pick_unique(by_prefix, "id prefix")? {
        return Ok(Some(i));
    }
    let by_base: Vec<usize> = sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            s.state
                .paths
                .base
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains(&needle)
        })
        .map(|(i, _)| i)
        .collect();
    pick_unique(by_base, "base path")
}

pub fn run_watch(opts: WatchOptions) -> Result<()> {
    if opts.list {
        return list_sessions(opts.extra_base.as_deref(), opts.json);
    }

    if !gui::has_desktop_display() {
        bail!(
            "`unbox watch` requires a desktop display (WAYLAND_DISPLAY or DISPLAY); use `unbox watch --list` for headless scripting"
        );
    }

    gui::run_gui_watch(opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbox_core::{Resolution, SandboxPolicy, SessionPaths, SessionState};

    #[test]
    fn select_session_index_matches_number_id_name_and_path() {
        let s1 = RegisteredSession {
            state: SessionState {
                session_id: "s-1111aaaa-1".into(),
                name: Some("browser".into()),
                boot_id: "b".into(),
                daemon_pid: 10,
                daemon_start: 1,
                resolution: Resolution::DEFAULT,
                policy: SandboxPolicy::default(),
                paths: SessionPaths::for_session(Path::new("/tmp/agent-one"), "s-1111aaaa-1"),
            },
            started_at_ms: 1,
        };
        let s2 = RegisteredSession {
            state: SessionState {
                session_id: "s-2222bbbb-2".into(),
                name: None,
                boot_id: "b".into(),
                daemon_pid: 20,
                daemon_start: 2,
                resolution: Resolution::DEFAULT,
                policy: SandboxPolicy::default(),
                paths: SessionPaths::for_session(Path::new("/tmp/agent-two"), "s-2222bbbb-2"),
            },
            started_at_ms: 2,
        };
        let list = vec![s1, s2];
        assert_eq!(select_session_index(&list, "1"), Some(0));
        assert_eq!(select_session_index(&list, "2"), Some(1));
        assert_eq!(select_session_index(&list, "browser"), Some(0));
        assert_eq!(select_session_index(&list, "s-2222"), Some(1));
        assert_eq!(select_session_index(&list, "agent-two"), Some(1));
        assert_eq!(select_session_index(&list, "missing"), None);
        assert_eq!(select_session_index(&list, ""), None);
        assert_eq!(select_session_index(&list, "   "), None);

        assert_eq!(select_session_unique(&list, "").unwrap(), None);
        assert_eq!(select_session_unique(&list, "   ").unwrap(), None);
        assert_eq!(select_session_unique(&list, "s-2222").unwrap(), Some(1));
        assert!(select_session_unique(&list, "s-").is_err());
        assert!(select_session_unique(&list, "agent-").is_err());
    }
}
