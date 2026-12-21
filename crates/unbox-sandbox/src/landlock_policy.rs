//! Linux Landlock LSM filesystem allowlist.
//!
//! Applied inside the sandbox right before `execve` as a second independent
//! kernel boundary on top of mount namespaces.

use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus,
};
use unbox_core::{Error, MountMode, MountSpec, Result};

const TARGET_ABI: ABI = ABI::V5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandlockOutcome {
    Enforced,
    PartiallyEnforced,
    UnsupportedByKernel,
}

/// Apply Landlock rules for the sandboxed root filesystem.
///
/// Read-only access is granted to system trees (`/usr`, `/etc`, `/opt`, `/var`,
/// `/sys`, `/proc`, `/sandbox/in`, `extra_ro`, and `--ro` targets).
/// Read-write access is granted only to scratch `$HOME`, `/tmp`, `/dev`, `/run`,
/// `/sandbox/out`, `extra_rw`, and declared `--cow` / `--rw` targets.
pub fn apply(
    home: &Path,
    mounts: &[MountSpec],
    extra_ro: &[PathBuf],
    extra_rw: &[PathBuf],
) -> Result<LandlockOutcome> {
    let mut ro_paths: Vec<PathBuf> = vec![
        PathBuf::from("/usr"),
        PathBuf::from("/bin"),
        PathBuf::from("/sbin"),
        PathBuf::from("/lib"),
        PathBuf::from("/lib64"),
        PathBuf::from("/etc"),
        PathBuf::from("/opt"),
        PathBuf::from("/var"),
        PathBuf::from("/sys"),
        PathBuf::from("/proc"),
        PathBuf::from("/sandbox/in"),
    ];

    let mut rw_paths: Vec<PathBuf> = vec![
        home.to_path_buf(),
        PathBuf::from("/tmp"),
        PathBuf::from("/dev"),
        PathBuf::from("/run"),
        PathBuf::from("/sandbox/out"),
    ];

    ro_paths.extend(extra_ro.iter().cloned());
    rw_paths.extend(extra_rw.iter().cloned());

    for mount in mounts {
        match mount.mode {
            MountMode::Ro => ro_paths.push(mount.target.clone()),
            MountMode::Cow | MountMode::Rw => rw_paths.push(mount.target.clone()),
        }
    }

    let read_access = AccessFs::from_read(TARGET_ABI);
    let full_access = AccessFs::from_all(TARGET_ABI);

    let mut ruleset = Ruleset::default()
        .handle_access(full_access)
        .map_err(|err| Error::Sandbox(format!("landlock ruleset init failed: {err}")))?
        .create()
        .map_err(|err| Error::Sandbox(format!("landlock ruleset create failed: {err}")))?;

    // Allow listing directory entries on the sandbox root so `ls /` and file
    // dialogs work; host-sensitive trees do not exist in this mount namespace.
    if let Ok(fd) = PathFd::new("/") {
        ruleset = ruleset
            .add_rule(PathBeneath::new(fd, AccessFs::ReadDir))
            .map_err(|err| Error::Sandbox(format!("landlock root readdir rule: {err}")))?;
    }

    for path in &ro_paths {
        if let Ok(fd) = PathFd::new(path) {
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, read_access))
                .map_err(|err| {
                    Error::Sandbox(format!("landlock ro rule {}: {err}", path.display()))
                })?;
        }
    }

    for path in &rw_paths {
        if let Ok(fd) = PathFd::new(path) {
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, full_access))
                .map_err(|err| {
                    Error::Sandbox(format!("landlock rw rule {}: {err}", path.display()))
                })?;
        }
    }

    let status = ruleset
        .restrict_self()
        .map_err(|err| Error::Sandbox(format!("landlock restrict_self failed: {err}")))?;

    Ok(match status.ruleset {
        RulesetStatus::FullyEnforced => LandlockOutcome::Enforced,
        RulesetStatus::PartiallyEnforced => LandlockOutcome::PartiallyEnforced,
        RulesetStatus::NotEnforced => LandlockOutcome::UnsupportedByKernel,
    })
}

/// Probe whether the running kernel supports Landlock (for `unbox doctor`).
pub fn probe_support() -> &'static str {
    let probe = Ruleset::default()
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .and_then(|r| r.create());
    match probe {
        Ok(_) => "supported (ABI v1-v5)",
        Err(_) => "unavailable",
    }
}
