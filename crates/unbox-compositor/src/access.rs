//! Host-side validation, sensitive-path blocking, and policy merging for
//! human-approved runtime access requests (`session {action: "request_access"}`).
//!
//! An agent can ONLY request capabilities; the host daemon validates every path
//! against hard-blocked security boundaries and spawns `unbox internal-prompt`
//! on the host user's real desktop display. Policy only widens after the human
//! explicitly clicks Allow (or Allow Safe COW) in the always-on-top overlay.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use unbox_core::config::validate_mount_path;
use unbox_core::{
    AccessPromptDecision, AccessPromptResult, Error, MountMode, MountSpec, Result, SandboxPolicy,
    SessionPaths,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessRequestStatus {
    Approved,
    Denied,
    TimedOut,
    Cancelled,
}

impl AccessRequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessPromptOutcome {
    pub approved: bool,
    pub status: AccessRequestStatus,
    pub decision: AccessPromptDecision,
}

pub fn outcome_from_decision(decision: AccessPromptDecision) -> AccessPromptOutcome {
    match decision {
        AccessPromptDecision::Allow | AccessPromptDecision::AllowCow => AccessPromptOutcome {
            approved: true,
            status: AccessRequestStatus::Approved,
            decision,
        },
        AccessPromptDecision::Deny => AccessPromptOutcome {
            approved: false,
            status: AccessRequestStatus::Denied,
            decision,
        },
        AccessPromptDecision::Timeout => AccessPromptOutcome {
            approved: false,
            status: AccessRequestStatus::TimedOut,
            decision,
        },
        AccessPromptDecision::Cancel => AccessPromptOutcome {
            approved: false,
            status: AccessRequestStatus::Cancelled,
            decision,
        },
    }
}

/// Resolve the exit state and stdout of `unbox internal-prompt` into a
/// fail-closed structured outcome distinguishing approval, explicit denial,
/// timeout, and cancellation (e.g. window closed or prompt interrupted).
pub fn resolve_prompt_outcome(
    expected_nonce: &str,
    timed_out: bool,
    exited_ok: bool,
    raw_stdout: &str,
) -> AccessPromptOutcome {
    let decision = if timed_out {
        AccessPromptDecision::Timeout
    } else if exited_ok {
        match serde_json::from_str::<AccessPromptResult>(raw_stdout.trim()) {
            Ok(res) if res.request_id == expected_nonce => res.decision,
            _ => AccessPromptDecision::Cancel,
        }
    } else {
        AccessPromptDecision::Cancel
    };
    outcome_from_decision(decision)
}

pub const MAX_REQUEST_MOUNTS: usize = 8;
pub const MAX_REASON_CHARS: usize = 280;
pub const MAX_TYPE_FILE_BYTES: u64 = 4096;
pub const PROMPT_TIMEOUT_SECS: u64 = 60;
pub const DENIAL_COOLDOWN_SECS: u64 = 5;

/// Sensitive subdirectories/files under `$HOME` that may NEVER be requested via
/// MCP runtime prompts (protects credentials even against social engineering).
const BLOCKED_HOME_REL: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".config/gh",
    ".password-store",
    ".local/share/keyrings",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".git-credentials",
];

/// Sensitive system paths that may NEVER be mounted via MCP runtime prompts.
const BLOCKED_SYSTEM_PATHS: &[&str] = &[
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/etc/sudoers.d",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/root",
    "/run",
    "/tmp/.X11-unix",
];

/// Reserved sandbox target prefixes that runtime mounts cannot overwrite.
const RESERVED_TARGET_PREFIXES: &[&str] = &[
    "/proc", "/sys", "/dev", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/sandbox", "/run",
];

pub fn has_host_display() -> bool {
    let has_wl = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    has_wl || has_x11
}

/// Generate a 128-bit random hex nonce from `/dev/urandom` to bind each prompt
/// invocation to its stdout result.
pub fn generate_request_nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    let mut f = File::open("/dev/urandom").map_err(|source| Error::Io {
        path: PathBuf::from("/dev/urandom"),
        source,
    })?;
    f.read_exact(&mut bytes).map_err(|source| Error::Io {
        path: PathBuf::from("/dev/urandom"),
        source,
    })?;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Sanitize the agent's untrusted reason string: strip control characters,
/// collapse whitespace, enforce non-empty and length bounds.
pub fn sanitize_reason(raw: &str) -> Result<String> {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_REASON_CHARS));
    let mut prev_space = true;
    for ch in raw.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if mapped.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(mapped);
            prev_space = false;
        }
        if cleaned.chars().count() >= MAX_REASON_CHARS {
            break;
        }
    }
    let trimmed = cleaned.trim().to_string();
    if trimmed.is_empty() {
        return Err(Error::InvalidArgument(
            "reason is required and must explain why access is needed".into(),
        ));
    }
    Ok(trimmed)
}

fn mode_rank(mode: MountMode) -> u8 {
    match mode {
        MountMode::Ro => 1,
        MountMode::Cow => 2,
        MountMode::Rw => 3,
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn check_not_sensitive(
    canonical_source: &Path,
    host_home: &Path,
    session_paths: &SessionPaths,
) -> Result<()> {
    let canon_home = fs::canonicalize(host_home).unwrap_or_else(|_| host_home.to_path_buf());
    if canonical_source == Path::new("/")
        || host_home.starts_with(canonical_source)
        || canon_home.starts_with(canonical_source)
    {
        return Err(Error::InvalidArgument(format!(
            "refusing to expose '{}' (must request a specific subdirectory, never '/' or entire $HOME)",
            canonical_source.display()
        )));
    }
    for sys_blocked in BLOCKED_SYSTEM_PATHS {
        let blocked = Path::new(sys_blocked);
        if paths_overlap(canonical_source, blocked) {
            return Err(Error::InvalidArgument(format!(
                "refusing access to sensitive system path '{}'",
                canonical_source.display()
            )));
        }
        if let Ok(canon_blocked) = fs::canonicalize(blocked)
            && paths_overlap(canonical_source, &canon_blocked)
        {
            return Err(Error::InvalidArgument(format!(
                "refusing access to sensitive system path '{}'",
                canonical_source.display()
            )));
        }
    }
    for rel in BLOCKED_HOME_REL {
        let blocked = host_home.join(rel);
        let canon_home_blocked = canon_home.join(rel);
        // Check literal home path, canonical home path (handles e.g. /home -> /var/home
        // even when the sensitive subdir does not exist yet), and canonicalized target.
        if paths_overlap(canonical_source, &blocked)
            || paths_overlap(canonical_source, &canon_home_blocked)
        {
            return Err(Error::InvalidArgument(format!(
                "refusing access to sensitive credential path '~/{rel}'"
            )));
        }
        if let Ok(canon_blocked) = fs::canonicalize(&blocked)
            && paths_overlap(canonical_source, &canon_blocked)
        {
            return Err(Error::InvalidArgument(format!(
                "refusing access to sensitive credential path '~/{rel}'"
            )));
        }
    }
    if let Some(base_dir) = session_paths.work.parent()
        && let Ok(canon_base) = fs::canonicalize(base_dir)
        && paths_overlap(canonical_source, &canon_base)
    {
        return Err(Error::InvalidArgument(
            "refusing access to UnBox's own session directory".into(),
        ));
    }
    Ok(())
}

fn expand_tilde_with_home(raw: &str, host_home: &Path) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(Error::InvalidArgument("path cannot be empty".into()));
    }
    if raw == "~" {
        return Ok(host_home.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Ok(host_home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

/// Validate a host file requested for `type {text_file: ...}`:
/// expands `~` against `host_home`, rejects traversal/non-regular/oversized
/// files, and blocks sensitive credential/system paths (while allowing `<base>/in`).
pub fn validate_type_file_path(
    raw: &str,
    host_home: &Path,
    session_paths: &SessionPaths,
) -> Result<PathBuf> {
    let expanded = expand_tilde_with_home(raw.trim(), host_home)?;
    validate_mount_path(&expanded)?;
    let canon = fs::canonicalize(&expanded).map_err(|err| {
        Error::InvalidArgument(format!(
            "cannot resolve text_file '{}': {err}",
            expanded.display()
        ))
    })?;
    let meta = fs::metadata(&canon).map_err(|source| Error::Io {
        path: canon.clone(),
        source,
    })?;
    if !meta.is_file() {
        return Err(Error::InvalidArgument(format!(
            "text_file '{}' must be a regular file",
            canon.display()
        )));
    }
    if meta.len() > MAX_TYPE_FILE_BYTES {
        return Err(Error::InvalidArgument(format!(
            "text_file '{}' exceeds {} byte limit",
            canon.display(),
            MAX_TYPE_FILE_BYTES
        )));
    }
    // Allow files explicitly staged into the session's `/sandbox/in` dir.
    if let Ok(canon_in) = fs::canonicalize(&session_paths.input)
        && canon.starts_with(&canon_in)
    {
        return Ok(canon);
    }
    check_not_sensitive(&canon, host_home, session_paths)?;
    Ok(canon)
}

/// Returns true when `canonical_file` is inside the session's staged `input`
/// directory or inside a human-declared `--allow-type-file` directory.
pub fn is_type_file_preapproved(
    canonical_file: &Path,
    session_paths: &SessionPaths,
    allow_dirs: &[PathBuf],
) -> bool {
    if let Ok(canon_in) = fs::canonicalize(&session_paths.input)
        && canonical_file.starts_with(&canon_in)
    {
        return true;
    }
    for dir in allow_dirs {
        if let Ok(canon_dir) = fs::canonicalize(dir)
            && canonical_file.starts_with(&canon_dir)
        {
            return true;
        }
    }
    false
}

/// Validate and canonicalize every mount requested at runtime before showing
/// any approval popup to the host user.
pub fn validate_requested_mounts(
    host_home: &Path,
    session_paths: &SessionPaths,
    requested: &[MountSpec],
) -> Result<Vec<MountSpec>> {
    if requested.len() > MAX_REQUEST_MOUNTS {
        return Err(Error::InvalidArgument(format!(
            "at most {MAX_REQUEST_MOUNTS} mounts may be requested at once"
        )));
    }

    let mut out: Vec<MountSpec> = Vec::with_capacity(requested.len());
    for raw in requested {
        validate_mount_path(&raw.source)?;
        let canonical_source = fs::canonicalize(&raw.source).map_err(|source| Error::Io {
            path: raw.source.clone(),
            source,
        })?;
        check_not_sensitive(&canonical_source, host_home, session_paths)?;

        if raw.mode == MountMode::Cow && !canonical_source.is_dir() {
            return Err(Error::InvalidArgument(format!(
                "cow mode requires a directory (got file '{}'); request ro or rw instead",
                canonical_source.display()
            )));
        }

        let target = if raw.target == raw.source {
            canonical_source.clone()
        } else {
            validate_mount_path(&raw.target)?;
            raw.target.clone()
        };

        let canon_home = fs::canonicalize(host_home).unwrap_or_else(|_| host_home.to_path_buf());
        if target == host_home
            || host_home.starts_with(&target)
            || target == canon_home
            || canon_home.starts_with(&target)
        {
            return Err(Error::InvalidArgument(
                "mount target cannot overwrite '/' or entire $HOME".into(),
            ));
        }
        for prefix in RESERVED_TARGET_PREFIXES {
            if target.starts_with(Path::new(prefix)) {
                return Err(Error::InvalidArgument(format!(
                    "mount target '{}' cannot overlap reserved sandbox path '{prefix}'",
                    target.display()
                )));
            }
        }

        let spec = MountSpec {
            source: canonical_source,
            target,
            mode: raw.mode,
            // Runtime requests can never disable write guards on --rw mounts.
            guards: true,
        };

        if let Some(existing) = out.iter_mut().find(|m| m.target == spec.target) {
            if mode_rank(spec.mode) > mode_rank(existing.mode) {
                *existing = spec;
            }
        } else {
            out.push(spec);
        }
    }

    Ok(out)
}

/// Validate runtime mount requests against both host security boundaries and
/// the current session policy, rejecting any mount whose source sits inside an
/// already-granted `--rw` mount (which a sandboxed process could swap for a
/// symlink to a sensitive path before the next `exec`).
pub fn validate_requested_mounts_for_policy(
    host_home: &Path,
    session_paths: &SessionPaths,
    current_policy: &SandboxPolicy,
    requested: &[MountSpec],
) -> Result<Vec<MountSpec>> {
    let validated = validate_requested_mounts(host_home, session_paths, requested)?;
    for spec in &validated {
        for cur in &current_policy.mounts {
            if cur.mode != MountMode::Rw {
                continue;
            }
            let cur_canon = fs::canonicalize(&cur.source).unwrap_or_else(|_| cur.source.clone());
            if spec.source != cur_canon && spec.source.starts_with(&cur_canon) {
                return Err(Error::InvalidArgument(format!(
                    "refusing runtime mount '{}' inside existing read-write mount '{}'",
                    spec.source.display(),
                    cur_canon.display()
                )));
            }
        }
    }
    Ok(validated)
}

/// Filter a validated request down to only capabilities not already granted by
/// `current_policy`.
///
/// Also filters out any runtime mount whose `source` lies strictly inside an
/// existing `--rw` mount so a sandboxed process cannot get a writable subpath
/// approved and later swap it for a symlink to a blocked host path.
pub fn filter_new_capabilities(
    current_policy: &SandboxPolicy,
    requested_net: bool,
    validated_mounts: Vec<MountSpec>,
) -> (bool, Vec<MountSpec>) {
    let need_net = requested_net && !current_policy.net;
    let new_mounts = validated_mounts
        .into_iter()
        .filter(|req| {
            !current_policy.mounts.iter().any(|cur| {
                let cur_canon =
                    fs::canonicalize(&cur.source).unwrap_or_else(|_| cur.source.clone());
                let exact_covered = cur_canon == req.source
                    && cur.target == req.target
                    && mode_rank(cur.mode) >= mode_rank(req.mode);
                let inside_existing_rw = cur.mode == MountMode::Rw
                    && req.source != cur_canon
                    && req.source.starts_with(&cur_canon);
                exact_covered || inside_existing_rw
            })
        })
        .collect();
    (need_net, new_mounts)
}

/// Merge human-approved capabilities into the live daemon `SandboxPolicy`.
/// When `downgrade_rw_to_cow` is true, every `Rw` directory mount is downgraded
/// to `Cow` (and single-file `Rw` mounts to `Ro`) so writes stay off the host.
pub fn apply_approved_access(
    policy: &mut SandboxPolicy,
    net: bool,
    mounts: &[MountSpec],
    downgrade_rw_to_cow: bool,
) -> Vec<MountSpec> {
    if net {
        policy.net = true;
    }
    let mut effective_mounts = Vec::with_capacity(mounts.len());
    for m in mounts {
        let mut eff = m.clone();
        eff.guards = true;
        if downgrade_rw_to_cow && eff.mode == MountMode::Rw {
            eff.mode = if eff.source.is_dir() {
                MountMode::Cow
            } else {
                MountMode::Ro
            };
        }
        if let Some(existing) = policy.mounts.iter_mut().find(|c| c.target == eff.target) {
            *existing = eff.clone();
        } else {
            policy.mounts.push(eff.clone());
        }
        effective_mounts.push(eff);
    }
    effective_mounts
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_reason_strips_controls_and_rejects_blank() {
        assert!(sanitize_reason("   \n\t  ").is_err());
        assert_eq!(
            sanitize_reason("Open\x1b[31m\nChromium\tprofile").unwrap(),
            "Open [31m Chromium profile"
        );
    }

    #[test]
    fn blocks_sensitive_paths_symlinks_and_home_root() {
        let root = temp_test_dir("unbox-access-sec");
        let fake_home = root.join("home");
        let ssh_dir = fake_home.join(".ssh");
        let browser_dir = fake_home.join(".config/browser");
        let evil_link = fake_home.join("harmless-link");
        let work_base = root.join("session-base");
        fs::create_dir_all(&ssh_dir).unwrap();
        fs::create_dir_all(&browser_dir).unwrap();
        fs::create_dir_all(&work_base).unwrap();
        std::os::unix::fs::symlink(&ssh_dir, &evil_link).unwrap();

        let paths = SessionPaths::for_session(&work_base, "s-test");
        fs::create_dir_all(&paths.work).unwrap();

        // Entire $HOME rejected
        assert!(
            validate_requested_mounts(
                &fake_home,
                &paths,
                &[MountSpec::new(&fake_home, MountMode::Ro).unwrap()]
            )
            .is_err()
        );
        // ~/.ssh rejected directly
        assert!(
            validate_requested_mounts(
                &fake_home,
                &paths,
                &[MountSpec::new(&ssh_dir, MountMode::Ro).unwrap()]
            )
            .is_err()
        );
        // Symlink pointing to ~/.ssh rejected via canonicalization
        assert!(
            validate_requested_mounts(
                &fake_home,
                &paths,
                &[MountSpec::new(&evil_link, MountMode::Ro).unwrap()]
            )
            .is_err()
        );
        // UnBox session dir rejected
        assert!(
            validate_requested_mounts(
                &fake_home,
                &paths,
                &[MountSpec::new(&work_base, MountMode::Ro).unwrap()]
            )
            .is_err()
        );

        // Legitimate app subdir succeeds and enforces guards=true
        let req = MountSpec::new(&browser_dir, MountMode::Rw)
            .unwrap()
            .with_guards(false);
        let validated = validate_requested_mounts(&fake_home, &paths, &[req]).unwrap();
        assert_eq!(validated.len(), 1);
        assert!(validated[0].guards);
        assert_eq!(validated[0].mode, MountMode::Rw);

        // Downgrading RW to COW works cleanly on directories
        let mut policy = SandboxPolicy::default();
        let eff = apply_approved_access(&mut policy, true, &validated, true);
        assert!(policy.net);
        assert_eq!(eff[0].mode, MountMode::Cow);
        assert_eq!(policy.mounts[0].mode, MountMode::Cow);

        // Requesting already-granted RO or COW on the same path needs no new prompt
        let (need_net, need_mounts) = filter_new_capabilities(
            &policy,
            true,
            vec![MountSpec::new(fs::canonicalize(&browser_dir).unwrap(), MountMode::Ro).unwrap()],
        );
        assert!(!need_net);
        assert!(need_mounts.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_prompt_outcome_maps_all_decisions_and_failures() {
        let nonce = "0123456789abcdef0123456789abcdef";
        let make_stdout = |id: &str, decision: AccessPromptDecision| {
            serde_json::to_string(&AccessPromptResult {
                request_id: id.into(),
                decision,
            })
            .unwrap()
        };

        let allow = resolve_prompt_outcome(
            nonce,
            false,
            true,
            &make_stdout(nonce, AccessPromptDecision::Allow),
        );
        assert!(allow.approved);
        assert_eq!(allow.status, AccessRequestStatus::Approved);
        assert_eq!(allow.status.as_str(), "approved");
        assert_eq!(allow.decision, AccessPromptDecision::Allow);

        let allow_cow = resolve_prompt_outcome(
            nonce,
            false,
            true,
            &make_stdout(nonce, AccessPromptDecision::AllowCow),
        );
        assert!(allow_cow.approved);
        assert_eq!(allow_cow.status.as_str(), "approved");
        assert_eq!(allow_cow.decision, AccessPromptDecision::AllowCow);

        let denied = resolve_prompt_outcome(
            nonce,
            false,
            true,
            &make_stdout(nonce, AccessPromptDecision::Deny),
        );
        assert!(!denied.approved);
        assert_eq!(denied.status, AccessRequestStatus::Denied);
        assert_eq!(denied.status.as_str(), "denied");
        assert_eq!(denied.decision, AccessPromptDecision::Deny);

        let timed_out_self = resolve_prompt_outcome(
            nonce,
            false,
            true,
            &make_stdout(nonce, AccessPromptDecision::Timeout),
        );
        assert!(!timed_out_self.approved);
        assert_eq!(timed_out_self.status, AccessRequestStatus::TimedOut);
        assert_eq!(timed_out_self.status.as_str(), "timed_out");

        let timed_out_watchdog = resolve_prompt_outcome(nonce, true, false, "");
        assert!(!timed_out_watchdog.approved);
        assert_eq!(timed_out_watchdog.status, AccessRequestStatus::TimedOut);
        assert_eq!(timed_out_watchdog.decision, AccessPromptDecision::Timeout);

        let cancelled_window = resolve_prompt_outcome(
            nonce,
            false,
            true,
            &make_stdout(nonce, AccessPromptDecision::Cancel),
        );
        assert!(!cancelled_window.approved);
        assert_eq!(cancelled_window.status, AccessRequestStatus::Cancelled);
        assert_eq!(cancelled_window.status.as_str(), "cancelled");

        // Non-zero exit, mismatched nonce, or malformed stdout fail closed as cancelled.
        let crashed = resolve_prompt_outcome(
            nonce,
            false,
            false,
            &make_stdout(nonce, AccessPromptDecision::Allow),
        );
        assert!(!crashed.approved);
        assert_eq!(crashed.status, AccessRequestStatus::Cancelled);

        let bad_nonce = resolve_prompt_outcome(
            nonce,
            false,
            true,
            &make_stdout("wrong-nonce", AccessPromptDecision::Allow),
        );
        assert!(!bad_nonce.approved);
        assert_eq!(bad_nonce.status, AccessRequestStatus::Cancelled);

        let malformed = resolve_prompt_outcome(nonce, false, true, "not-json");
        assert!(!malformed.approved);
        assert_eq!(malformed.status, AccessRequestStatus::Cancelled);
    }

    #[test]
    fn type_file_validation_and_preapproval() {
        let dir = std::env::temp_dir().join(format!("unbox-type-file-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fake_home = dir.join("home");
        let base = dir.join("session");
        let paths = SessionPaths::for_session(&base, "test");
        fs::create_dir_all(fake_home.join(".ssh")).unwrap();
        fs::create_dir_all(fake_home.join("secrets")).unwrap();
        fs::create_dir_all(&paths.input).unwrap();
        fs::create_dir_all(&paths.work).unwrap();

        let ssh_key = fake_home.join(".ssh/id_ed25519");
        fs::write(&ssh_key, "PRIVATE").unwrap();
        let staged = paths.input.join("token.txt");
        fs::write(&staged, "staged-secret\n").unwrap();
        let allowed_file = fake_home.join("secrets/pass.txt");
        fs::write(&allowed_file, "my-pass\n").unwrap();
        let big_file = fake_home.join("secrets/big.txt");
        fs::write(&big_file, vec![b'a'; (MAX_TYPE_FILE_BYTES + 1) as usize]).unwrap();

        // Sensitive ~/.ssh file is always blocked.
        assert!(validate_type_file_path(ssh_key.to_str().unwrap(), &fake_home, &paths).is_err());
        // Oversized file is blocked.
        assert!(validate_type_file_path(big_file.to_str().unwrap(), &fake_home, &paths).is_err());
        // Directory is blocked.
        assert!(
            validate_type_file_path(
                fake_home.join("secrets").to_str().unwrap(),
                &fake_home,
                &paths
            )
            .is_err()
        );

        // Staged file in /sandbox/in is valid and preapproved.
        let canon_staged =
            validate_type_file_path(staged.to_str().unwrap(), &fake_home, &paths).unwrap();
        assert!(is_type_file_preapproved(&canon_staged, &paths, &[]));

        // Regular host file is valid, not preapproved by default, preapproved when dir is allowed.
        let canon_allowed =
            validate_type_file_path(allowed_file.to_str().unwrap(), &fake_home, &paths).unwrap();
        assert!(!is_type_file_preapproved(&canon_allowed, &paths, &[]));
        assert!(is_type_file_preapproved(
            &canon_allowed,
            &paths,
            &[fake_home.join("secrets")]
        ));

        // `~/` in validate_type_file_path must expand against the passed `host_home`.
        let via_tilde = validate_type_file_path("~/secrets/pass.txt", &fake_home, &paths).unwrap();
        assert_eq!(via_tilde, canon_allowed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocks_run_x11_reserved_default_targets_symlinked_home_and_rw_subpaths() {
        let root = temp_test_dir("unbox-access-hardening");
        let var_home = root.join("var_home/alice");
        let symlink_home = root.join("home_link");
        let config_dir = var_home.join(".config");
        let rw_work = var_home.join("work");
        let rw_sub = rw_work.join("sub");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&rw_sub).unwrap();
        std::os::unix::fs::symlink(&var_home, &symlink_home).unwrap();

        let base = root.join("session");
        let paths = SessionPaths::for_session(&base, "s-hard");
        fs::create_dir_all(&paths.work).unwrap();

        // /run and /etc/hosts (even when target == source) must be rejected.
        if Path::new("/run").exists() {
            assert!(
                validate_requested_mounts(
                    &symlink_home,
                    &paths,
                    &[MountSpec::new("/run", MountMode::Ro).unwrap()]
                )
                .is_err()
            );
        }
        if Path::new("/etc/hosts").exists() {
            assert!(
                validate_requested_mounts(
                    &symlink_home,
                    &paths,
                    &[MountSpec::new("/etc/hosts", MountMode::Ro).unwrap()]
                )
                .is_err()
            );
        }
        assert!(
            check_not_sensitive(Path::new("/tmp/.X11-unix/X0"), &symlink_home, &paths).is_err()
        );

        // Symlinked $HOME: requesting the canonical entire $HOME or ~/.config (which
        // overlaps non-existent ~/.config/gcloud) must be blocked.
        assert!(
            validate_requested_mounts(
                &symlink_home,
                &paths,
                &[MountSpec::new(&var_home, MountMode::Ro).unwrap()]
            )
            .is_err()
        );
        assert!(
            validate_requested_mounts(
                &symlink_home,
                &paths,
                &[MountSpec::new(&config_dir, MountMode::Ro).unwrap()]
            )
            .is_err()
        );

        // Requesting a subpath inside an existing --rw mount must be rejected by
        // validate_requested_mounts_for_policy and filtered by filter_new_capabilities.
        let mut policy = SandboxPolicy::default();
        policy
            .mounts
            .push(MountSpec::new(&rw_work, MountMode::Rw).unwrap());
        let sub_req = MountSpec::new(&rw_sub, MountMode::Ro)
            .unwrap()
            .with_target(var_home.join("other"))
            .unwrap();
        assert!(
            validate_requested_mounts_for_policy(
                &symlink_home,
                &paths,
                &policy,
                std::slice::from_ref(&sub_req)
            )
            .is_err()
        );
        let validated_sub = validate_requested_mounts(&symlink_home, &paths, &[sub_req]).unwrap();
        let (_, filtered) = filter_new_capabilities(&policy, false, validated_sub);
        assert!(filtered.is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
