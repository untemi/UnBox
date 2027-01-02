//! Built-in Flatpak runtime and app resolver/mounter (zero `bwrap`, zero `flatpak run`).
//!
//! Flatpak's own `flatpak run` spawns `bwrap` to create nested user/mount
//! namespaces, which UnBox's seccomp filter blocks by design. Instead, UnBox
//! detects Flatpak app launches before `pivot_root` and mounts the Flatpak
//! runtime (`/usr`), app (`/app`), and declared extensions directly inside
//! UnBox's own kernel sandbox, preserving all UnBox security boundaries
//! (invisible host `$HOME`, `--ro`/`--cow`/`--rw`, network isolation, Landlock,
//! seccomp, and rlimits).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use rustix::mount::{MountFlags, UnmountFlags, mount, mount_bind, mount_bind_recursive, unmount};
use unbox_core::{Error, MountMode, MountSpec, Result};

use crate::ns::{
    apply_software_renderer_env, mask_sys_cgroups, remount_ro, remount_ro_fd, remount_ro_recursive,
};

const SYSTEM_FLATPAK_ROOT: &str = "/var/lib/flatpak";

/// Host system PATH entries checked before matching a bare command name to a
/// Flatpak app.
const HOST_BIN_DIRS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin"];

/// Shell builtins and overly generic launcher script names that must never be
/// matched as bare Flatpak command names.
const NON_FLATPAK_COMMANDS: &[&str] = &[
    ".",
    ":",
    "[",
    "alias",
    "app.sh",
    "bash",
    "bg",
    "break",
    "case",
    "cd",
    "command",
    "continue",
    "dash",
    "echo",
    "entrypoint.sh",
    "env",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fg",
    "for",
    "function",
    "hash",
    "if",
    "jobs",
    "kill",
    "launch.sh",
    "local",
    "main.sh",
    "node",
    "printf",
    "pwd",
    "python",
    "python3",
    "read",
    "return",
    "run.sh",
    "set",
    "sh",
    "shift",
    "source",
    "start.sh",
    "test",
    "trap",
    "true",
    "type",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "until",
    "wait",
    "which",
    "while",
    "wrapper.sh",
    "zsh",
];

fn is_safe_ref_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}

fn is_safe_rel_subpath(s: &str) -> bool {
    if s.is_empty() || s.contains('\0') || s.starts_with('/') {
        return false;
    }
    let mut has_normal = false;
    for comp in Path::new(s).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn canonical_inside_root(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let canon_root = fs::canonicalize(root).ok()?;
    let canon = fs::canonicalize(candidate).ok()?;
    canon.starts_with(&canon_root).then_some(canon)
}

#[derive(Debug, Clone)]
pub struct FlatpakLaunch {
    pub app_id: String,
    pub app_arch: String,
    pub app_branch: String,
    pub app_files: PathBuf,
    pub app_meta: KeyFile,
    pub runtime_ref: String,
    pub runtime_arch: String,
    pub runtime_branch: String,
    pub runtime_files: PathBuf,
    pub runtime_meta: KeyFile,
    pub roots: Vec<PathBuf>,
    /// Rewritten command line to execute inside the Flatpak container via `/bin/sh -c`.
    pub inner_command: String,
    /// Extra environment variables from leading `KEY=VAL` or `flatpak run --env`.
    pub extra_env: Vec<(String, String)>,
    /// Environment variables explicitly unset via `flatpak run --unset-env`.
    pub unset_env: Vec<String>,
    /// Optional working directory override from `flatpak run --cwd`.
    pub cwd_override: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct KeyFile {
    sections: BTreeMap<String, Vec<(String, String)>>,
}

impl KeyFile {
    pub fn parse(content: &str) -> Self {
        let mut sections: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut current: Option<String> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
                let name = line[1..line.len() - 1].trim().to_string();
                sections.entry(name.clone()).or_default();
                current = Some(name);
                continue;
            }
            if let Some(ref sec) = current
                && let Some((k, v)) = line.split_once('=')
            {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                sections.entry(sec.clone()).or_default().push((key, val));
            }
        }
        Self { sections }
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .get(section)?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn section_entries(&self, section: &str) -> &[(String, String)] {
        self.sections.get(section).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn extensions(&self) -> Vec<ExtensionSpec> {
        let mut out = Vec::new();
        for (sec, entries) in &self.sections {
            let Some(name) = sec.strip_prefix("Extension ") else {
                continue;
            };
            let name = name.trim();
            if !is_safe_ref_component(name) {
                continue;
            }
            let get = |key: &str| -> Option<&str> {
                entries
                    .iter()
                    .rev()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            };
            let Some(raw_directory) = get("directory").map(str::trim) else {
                continue;
            };
            let directory = raw_directory.trim_end_matches('/');
            if !is_safe_rel_subpath(directory) {
                continue;
            }
            let subdirectories = get("subdirectories").is_some_and(|v| v == "true");
            let mut versions: Vec<String> = Vec::new();
            if let Some(vs) = get("versions") {
                for v in vs
                    .split(';')
                    .map(str::trim)
                    .filter(|s| is_safe_ref_component(s))
                {
                    if !versions.iter().any(|x| x == v) {
                        versions.push(v.to_string());
                    }
                }
            }
            if let Some(v) = get("version")
                .map(str::trim)
                .filter(|s| is_safe_ref_component(s))
                && !versions.iter().any(|x| x == v)
            {
                versions.push(v.to_string());
            }
            let merge_dirs: Vec<String> = get("merge-dirs")
                .map(|s| {
                    s.split(';')
                        .map(|d| d.trim().trim_end_matches('/'))
                        .filter(|d| is_safe_rel_subpath(d))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let add_ld_path: Vec<String> = get("add-ld-path")
                .map(|s| {
                    s.split(':')
                        .map(|d| d.trim().trim_end_matches('/'))
                        .filter(|d| is_safe_rel_subpath(d))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let active_gl_only = get("enable-if").is_some_and(|v| v.contains("active-gl-driver"));

            out.push(ExtensionSpec {
                name: name.to_string(),
                directory: directory.to_string(),
                subdirectories,
                versions,
                merge_dirs,
                add_ld_path,
                active_gl_only,
            });
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct ExtensionSpec {
    pub name: String,
    pub directory: String,
    pub subdirectories: bool,
    pub versions: Vec<String>,
    pub merge_dirs: Vec<String>,
    pub add_ld_path: Vec<String>,
    pub active_gl_only: bool,
}

/// Collect available Flatpak installation roots without touching unmounted host `$HOME`.
///
/// Only the system Flatpak root (`/var/lib/flatpak`) and read-only (`--ro`)
/// user mounts with a genuine Flatpak layout (`app/`, `runtime/`, `repo/`) are
/// accepted. Writable (`--rw`) and copy-on-write (`--cow`) mounts are never
/// auto-trusted as Flatpak installations.
pub fn discover_roots(mounts: &[MountSpec]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let sys = PathBuf::from(SYSTEM_FLATPAK_ROOT);
    if sys.join("app").is_dir() && sys.join("runtime").is_dir() {
        roots.push(sys);
    }
    for m in mounts {
        if m.mode != MountMode::Ro {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&m.source) else {
            continue;
        };
        if canon.join("app").is_dir()
            && canon.join("runtime").is_dir()
            && canon.join("repo").is_dir()
            && !roots.contains(&canon)
        {
            roots.push(canon);
        }
    }
    roots
}

/// Native Flatpak architecture name for the current host.
fn native_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "arm" => "arm",
        "x86" => "i386",
        other => other,
    }
}

#[derive(Debug, Clone)]
struct ShellToken {
    value: String,
    end: usize,
}

/// Tokenize the leading simple command (before any unquoted shell control operator
/// such as `|`, `&`, `;`, `<`, `>`, `(`, `)`, or newline).
fn scan_leading_tokens(input: &str) -> Vec<ShellToken> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if matches!(
            bytes[i],
            b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' | b'\n' | b'\r'
        ) {
            break;
        }
        // Check for fd redirection like `2>&1` or `1>/tmp/foo`.
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < len && matches!(bytes[j], b'>' | b'<') {
                break;
            }
        }

        let mut val_bytes: Vec<u8> = Vec::new();
        while i < len {
            let b = bytes[i];
            if matches!(
                b,
                b' ' | b'\t' | b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' | b'\n' | b'\r'
            ) {
                break;
            }
            if b == b'\'' {
                i += 1;
                while i < len && bytes[i] != b'\'' {
                    val_bytes.push(bytes[i]);
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            } else if b == b'"' {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 1;
                    }
                    val_bytes.push(bytes[i]);
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            } else if b == b'\\' && i + 1 < len {
                i += 1;
                val_bytes.push(bytes[i]);
                i += 1;
            } else {
                val_bytes.push(b);
                i += 1;
            }
        }
        let val = String::from_utf8(val_bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        tokens.push(ShellToken { value: val, end: i });
    }
    tokens
}

fn parse_env_assignment(tok: &str) -> Option<(String, String)> {
    let (k, v) = tok.split_once('=')?;
    if k.is_empty() {
        return None;
    }
    let mut chars = k.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((k.to_string(), v.to_string()))
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+'))
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn exists_on_host_path(cmd: &str) -> bool {
    for dir in HOST_BIN_DIRS {
        let p = Path::new(dir).join(cmd);
        if let Ok(meta) = fs::metadata(&p)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111 != 0)
        {
            return true;
        }
    }
    false
}

/// Outcome of checking whether a shell command invokes a Flatpak application.
#[derive(Debug, Clone)]
pub enum ResolveOutcome {
    NotFlatpak,
    Resolved(Box<FlatpakLaunch>),
    Error(String),
}

/// Detect whether `command` invokes an installed Flatpak application via:
/// 1. `flatpak run [options...] <app-id> [args...]`
/// 2. `<app-id> [args...]` or `/var/lib/flatpak/exports/bin/<app-id> [args...]`
/// 3. `<app-command> [args...]` when `<app-command>` is not on the host `PATH`
///    and matches an installed Flatpak app's `command=` binary.
///
/// Explicit `flatpak run ...` invocations that fail to resolve return
/// [`ResolveOutcome::Error`] instead of falling through to host `flatpak run`
/// (which would fail inside seccomp trying to spawn nested `bwrap`).
pub fn resolve_command_checked(command: &str, mounts: &[MountSpec]) -> ResolveOutcome {
    if command.trim().is_empty() {
        return ResolveOutcome::NotFlatpak;
    }
    let tokens = scan_leading_tokens(command);
    let mut idx = 0;
    while idx < tokens.len() && parse_env_assignment(&tokens[idx].value).is_some() {
        idx += 1;
    }
    let Some(first_tok) = tokens.get(idx) else {
        return ResolveOutcome::NotFlatpak;
    };
    let first = first_tok.value.as_str();
    if first.starts_with('/') && first != "/usr/bin/flatpak" && !first.contains("/exports/bin/") {
        return ResolveOutcome::NotFlatpak;
    }
    if !first.contains('/') && !first.contains('.') && NON_FLATPAK_COMMANDS.contains(&first) {
        return ResolveOutcome::NotFlatpak;
    }
    let roots = discover_roots(mounts);
    resolve_command_checked_in_roots(command, &roots)
}

pub fn resolve_command(command: &str, mounts: &[MountSpec]) -> Option<FlatpakLaunch> {
    match resolve_command_checked(command, mounts) {
        ResolveOutcome::Resolved(launch) => Some(*launch),
        _ => None,
    }
}

pub fn resolve_command_in_roots(command: &str, roots: &[PathBuf]) -> Option<FlatpakLaunch> {
    match resolve_command_checked_in_roots(command, roots) {
        ResolveOutcome::Resolved(launch) => Some(*launch),
        _ => None,
    }
}

pub fn resolve_command_checked_in_roots(command: &str, roots: &[PathBuf]) -> ResolveOutcome {
    if command.trim().is_empty() {
        return ResolveOutcome::NotFlatpak;
    }
    let tokens = scan_leading_tokens(command);
    if tokens.is_empty() {
        return ResolveOutcome::NotFlatpak;
    }

    let mut extra_env = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        if let Some(pair) = parse_env_assignment(&tokens[idx].value) {
            extra_env.push(pair);
            idx += 1;
        } else {
            break;
        }
    }
    if idx >= tokens.len() {
        return ResolveOutcome::NotFlatpak;
    }

    let first = &tokens[idx].value;
    if first.starts_with('/') && first != "/usr/bin/flatpak" && !first.contains("/exports/bin/") {
        return ResolveOutcome::NotFlatpak;
    }

    // Form 1: `flatpak run [flags...] <app-id> [args...]`
    if (first == "flatpak" || first == "/usr/bin/flatpak")
        && idx + 1 < tokens.len()
        && tokens[idx + 1].value == "run"
    {
        return parse_flatpak_run(command, &tokens, idx + 2, extra_env, roots);
    }

    if roots.is_empty() {
        return ResolveOutcome::NotFlatpak;
    }

    // Form 2: `<app-id>` or `<root>/exports/bin/<app-id>`
    let candidate_id = extract_exported_app_id(first, roots);
    if let Some(app_id) = candidate_id
        && let Some(resolved) = find_installed_app(roots, &app_id, None, None)
    {
        let tail = &command[tokens[idx].end..];
        if let Some(launch) = build_launch(resolved, None, tail, extra_env, Vec::new(), None, roots)
        {
            return ResolveOutcome::Resolved(Box::new(launch));
        }
        return ResolveOutcome::Error(format!(
            "flatpak app '{app_id}' is installed, but its required runtime was not found in {}",
            format_roots(roots)
        ));
    }

    // Form 3: bare command name (e.g., `my-app`) not found on host PATH
    if !first.contains('/')
        && !NON_FLATPAK_COMMANDS.contains(&first.as_str())
        && !exists_on_host_path(first)
        && let Some(resolved) = find_app_by_command(roots, first)
    {
        let tail = &command[tokens[idx].end..];
        if let Some(launch) = build_launch(resolved, None, tail, extra_env, Vec::new(), None, roots)
        {
            return ResolveOutcome::Resolved(Box::new(launch));
        }
    }

    ResolveOutcome::NotFlatpak
}

fn format_roots(roots: &[PathBuf]) -> String {
    if roots.is_empty() {
        return "(no flatpak installations found)".to_string();
    }
    roots
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn extract_exported_app_id(token: &str, roots: &[PathBuf]) -> Option<String> {
    if !token.contains('/') {
        if token.contains('.') {
            return Some(token.to_string());
        }
        return None;
    }
    let p = Path::new(token);
    for root in roots {
        let exports_bin = root.join("exports/bin");
        if let Ok(rel) = p.strip_prefix(&exports_bin)
            && let Some(name) = rel.to_str()
            && !name.contains('/')
            && !name.is_empty()
        {
            return Some(name.to_string());
        }
    }
    None
}

fn parse_flatpak_run(
    command: &str,
    tokens: &[ShellToken],
    start: usize,
    mut extra_env: Vec<(String, String)>,
    roots: &[PathBuf],
) -> ResolveOutcome {
    const VALUE_FLAGS: &[&str] = &[
        "--branch",
        "--arch",
        "--command",
        "--cwd",
        "--env",
        "--unset-env",
        "--filesystem",
        "--nofilesystem",
        "--socket",
        "--nosocket",
        "--device",
        "--nodevice",
        "--share",
        "--unshare",
        "--talk-name",
        "--own-name",
        "--system-talk-name",
        "--system-own-name",
        "--persist",
        "--commit",
        "--runtime",
        "--runtime-version",
        "--runtime-commit",
        "--app-path",
        "--usr-path",
        "--parent-pid",
        "--parent-expose-pids",
        "--parent-share-pids",
        "--env-fd",
        "--installation",
        "--metadata",
        "--add-policy",
        "--remove-policy",
    ];

    let mut branch: Option<String> = None;
    let mut arch: Option<String> = None;
    let mut cmd_override: Option<String> = None;
    let mut cwd_override: Option<String> = None;
    let mut unset_env: Vec<String> = Vec::new();

    let mut i = start;
    while i < tokens.len() {
        let tok = &tokens[i].value;
        if tok == "--" {
            i += 1;
            break;
        }
        if !tok.starts_with('-') {
            break;
        }
        let (flag, inline_val) = match tok.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (tok.as_str(), None),
        };
        let val = if let Some(v) = inline_val {
            Some(v)
        } else if VALUE_FLAGS.contains(&flag) && i + 1 < tokens.len() {
            i += 1;
            Some(tokens[i].value.as_str())
        } else {
            None
        };

        if let Some(v) = val {
            match flag {
                "--branch" => branch = Some(v.to_string()),
                "--arch" => arch = Some(v.to_string()),
                "--command" => cmd_override = Some(v.to_string()),
                "--cwd" => cwd_override = Some(v.to_string()),
                "--env" => {
                    if let Some((k, ev)) = v.split_once('=') {
                        extra_env.push((k.to_string(), ev.to_string()));
                    }
                }
                "--unset-env" => unset_env.push(v.to_string()),
                // All permission-widening flags (--filesystem, --share, --device, --socket, etc.)
                // are intentionally ignored; UnBox's immutable SandboxPolicy always governs access.
                _ => {}
            }
        }
        i += 1;
    }

    if i >= tokens.len() {
        return ResolveOutcome::Error("flatpak run: missing application ID".into());
    }
    let raw_ref = &tokens[i].value;
    let Some((app_id, ref_arch, ref_branch)) = parse_app_ref(raw_ref) else {
        return ResolveOutcome::Error(format!("flatpak run: invalid application ref '{raw_ref}'"));
    };
    let eff_arch = arch.as_deref().or(ref_arch.as_deref());
    let eff_branch = branch.as_deref().or(ref_branch.as_deref());

    let Some(resolved) = find_installed_app(roots, &app_id, eff_arch, eff_branch) else {
        return ResolveOutcome::Error(format!(
            "flatpak app '{app_id}' (arch={}, branch={}) not found in {}",
            eff_arch.unwrap_or(native_arch()),
            eff_branch.unwrap_or("current"),
            format_roots(roots)
        ));
    };
    let rt_ref = resolved
        .meta
        .get("Application", "runtime")
        .unwrap_or("<unspecified>")
        .to_string();
    let tail = &command[tokens[i].end..];
    match build_launch(
        resolved,
        cmd_override,
        tail,
        extra_env,
        unset_env,
        cwd_override,
        roots,
    ) {
        Some(launch) => ResolveOutcome::Resolved(Box::new(launch)),
        None => ResolveOutcome::Error(format!(
            "flatpak app '{app_id}' requires runtime '{rt_ref}', which was not found in {}",
            format_roots(roots)
        )),
    }
}

fn parse_app_ref(raw: &str) -> Option<(String, Option<String>, Option<String>)> {
    let trimmed = raw.strip_prefix("app/").unwrap_or(raw);
    let mut parts = trimmed.split('/');
    let id = parts.next()?.trim();
    if !is_safe_ref_component(id) {
        return None;
    }
    let arch = match parts.next().map(str::trim).filter(|s| !s.is_empty()) {
        Some(a) if is_safe_ref_component(a) => Some(a.to_string()),
        Some(_) => return None,
        None => None,
    };
    let branch = match parts.next().map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) if is_safe_ref_component(b) => Some(b.to_string()),
        Some(_) => return None,
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((id.to_string(), arch, branch))
}

struct InstalledApp {
    app_id: String,
    arch: String,
    branch: String,
    files_dir: PathBuf,
    meta: KeyFile,
}

fn find_installed_app(
    roots: &[PathBuf],
    app_id: &str,
    arch: Option<&str>,
    branch: Option<&str>,
) -> Option<InstalledApp> {
    if !is_safe_ref_component(app_id) {
        return None;
    }
    let wanted_arch = arch.unwrap_or(native_arch());
    if !is_safe_ref_component(wanted_arch) {
        return None;
    }
    if let Some(b) = branch
        && !is_safe_ref_component(b)
    {
        return None;
    }
    for root in roots {
        let app_base = root.join("app").join(app_id);
        if !app_base.is_dir() {
            continue;
        }
        let active_dir = if let Some(b) = branch {
            let p = app_base.join(wanted_arch).join(b).join("active");
            if p.is_dir() { p } else { continue }
        } else {
            let current = app_base.join("current/active");
            if current.is_dir() {
                current
            } else {
                let arch_dir = app_base.join(wanted_arch);
                let Ok(entries) = fs::read_dir(&arch_dir) else {
                    continue;
                };
                let Some(found) = entries
                    .flatten()
                    .map(|e| e.path().join("active"))
                    .find(|p| p.is_dir())
                else {
                    continue;
                };
                found
            }
        };

        let Some(canon_active) = canonical_inside_root(root, &active_dir) else {
            continue;
        };
        let Some(files_dir) = canonical_inside_root(root, &canon_active.join("files")) else {
            continue;
        };
        let Some(meta_path) = canonical_inside_root(root, &canon_active.join("metadata")) else {
            continue;
        };
        if !files_dir.is_dir() || !meta_path.is_file() {
            continue;
        }
        let Ok(meta_text) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let meta = KeyFile::parse(&meta_text);

        // Extract arch and branch from canonical path `.../<app_id>/<arch>/<branch>/<commit>`.
        let (resolved_arch, resolved_branch) = extract_arch_branch(&canon_active)
            .unwrap_or_else(|| (wanted_arch.to_string(), "stable".to_string()));
        if !is_safe_ref_component(&resolved_arch) || !is_safe_ref_component(&resolved_branch) {
            continue;
        }
        if let Some(req_arch) = arch
            && resolved_arch != req_arch
        {
            continue;
        }

        return Some(InstalledApp {
            app_id: app_id.to_string(),
            arch: resolved_arch,
            branch: resolved_branch,
            files_dir,
            meta,
        });
    }
    None
}

fn extract_arch_branch(canon_commit_dir: &Path) -> Option<(String, String)> {
    let branch = canon_commit_dir
        .parent()?
        .file_name()?
        .to_str()?
        .to_string();
    let arch = canon_commit_dir
        .parent()?
        .parent()?
        .file_name()?
        .to_str()?
        .to_string();
    Some((arch, branch))
}

fn find_app_by_command(roots: &[PathBuf], cmd_name: &str) -> Option<InstalledApp> {
    let mut candidates: Vec<String> = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root.join("app")) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !candidates.contains(&name) {
                candidates.push(name);
            }
        }
    }
    candidates.sort();

    for app_id in candidates {
        let Some(installed) = find_installed_app(roots, &app_id, None, None) else {
            continue;
        };
        let Some(meta_cmd) = installed.meta.get("Application", "command") else {
            continue;
        };
        let base = Path::new(meta_cmd)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(meta_cmd);
        if base != cmd_name {
            continue;
        }
        // Confirm the command executable actually exists inside `<app>/files`.
        let bin_exists = if meta_cmd.starts_with('/') {
            let rel = meta_cmd.strip_prefix("/app/").unwrap_or(meta_cmd);
            installed.files_dir.join(rel).exists()
        } else {
            installed.files_dir.join("bin").join(meta_cmd).exists()
                || installed.files_dir.join(meta_cmd).exists()
        };
        if bin_exists {
            return Some(installed);
        }
    }
    None
}

fn build_launch(
    app: InstalledApp,
    cmd_override: Option<String>,
    tail: &str,
    extra_env: Vec<(String, String)>,
    unset_env: Vec<String>,
    cwd_override: Option<String>,
    roots: &[PathBuf],
) -> Option<FlatpakLaunch> {
    let runtime_ref = app.meta.get("Application", "runtime")?.to_string();
    let (rt_id, rt_arch, rt_branch) = parse_runtime_ref(&runtime_ref)?;
    let (runtime_files, runtime_meta) =
        find_installed_runtime(roots, &rt_id, &rt_arch, &rt_branch)?;

    let exec_cmd = cmd_override
        .or_else(|| app.meta.get("Application", "command").map(str::to_string))
        .unwrap_or_else(|| "/bin/sh".to_string());

    let inner_command = if tail.trim().is_empty() {
        shell_quote(&exec_cmd)
    } else {
        format!("{}{}", shell_quote(&exec_cmd), tail)
    };

    Some(FlatpakLaunch {
        app_id: app.app_id,
        app_arch: app.arch,
        app_branch: app.branch,
        app_files: app.files_dir,
        app_meta: app.meta,
        runtime_ref,
        runtime_arch: rt_arch,
        runtime_branch: rt_branch,
        runtime_files,
        runtime_meta,
        roots: roots.to_vec(),
        inner_command,
        extra_env,
        unset_env,
        cwd_override,
    })
}

fn parse_runtime_ref(raw: &str) -> Option<(String, String, String)> {
    let trimmed = raw.strip_prefix("runtime/").unwrap_or(raw);
    let mut parts = trimmed.split('/');
    let id = parts.next()?.trim();
    let arch = parts.next()?.trim();
    let branch = parts.next()?.trim();
    if parts.next().is_some()
        || !is_safe_ref_component(id)
        || !is_safe_ref_component(arch)
        || !is_safe_ref_component(branch)
    {
        return None;
    }
    Some((id.to_string(), arch.to_string(), branch.to_string()))
}

fn find_installed_runtime(
    roots: &[PathBuf],
    rt_id: &str,
    arch: &str,
    branch: &str,
) -> Option<(PathBuf, KeyFile)> {
    if !is_safe_ref_component(rt_id)
        || !is_safe_ref_component(arch)
        || !is_safe_ref_component(branch)
    {
        return None;
    }
    for root in roots {
        let active = root
            .join("runtime")
            .join(rt_id)
            .join(arch)
            .join(branch)
            .join("active");
        let Some(canon) = canonical_inside_root(root, &active) else {
            continue;
        };
        let Some(files) = canonical_inside_root(root, &canon.join("files")) else {
            continue;
        };
        let Some(meta_path) = canonical_inside_root(root, &canon.join("metadata")) else {
            continue;
        };
        if !files.is_dir() || !meta_path.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&meta_path) else {
            continue;
        };
        return Some((files, KeyFile::parse(&text)));
    }
    None
}

/// Information collected while mounting the Flatpak rootfs that is needed when
/// building the child process environment.
#[derive(Debug, Default)]
pub struct MountedFlatpakEnv {
    pub ld_paths: Vec<String>,
}

/// Mount the Flatpak runtime (`/usr`), app (`/app`), extensions, `/etc`,
/// `/var`, `/sys`, and `/.flatpak-info` inside `newroot` (before `pivot_root`).
pub fn mount_rootfs(
    newroot: &Path,
    launch: &FlatpakLaunch,
    host_home: &Path,
    session_tmp: &Path,
    uid: u32,
    gid: u32,
    net: bool,
) -> Result<MountedFlatpakEnv> {
    let mut env_info = MountedFlatpakEnv::default();

    // 1. Mount runtime files as read-only /usr and create usrmerge symlinks.
    let usr = newroot.join("usr");
    fs::create_dir_all(&usr).map_err(|source| Error::Io {
        path: usr.clone(),
        source,
    })?;
    mount_bind(&launch.runtime_files, &usr)
        .map_err(|err| Error::Sandbox(format!("bind flatpak runtime /usr failed: {err}")))?;
    remount_ro(&usr)?;

    for (link_name, target) in [
        ("bin", "usr/bin"),
        ("sbin", "usr/sbin"),
        ("lib", "usr/lib"),
        ("lib64", "usr/lib64"),
    ] {
        let _ = symlink(target, newroot.join(link_name));
    }

    // 2. Mount app files as read-only /app.
    let app = newroot.join("app");
    fs::create_dir_all(&app).map_err(|source| Error::Io {
        path: app.clone(),
        source,
    })?;
    mount_bind(&launch.app_files, &app)
        .map_err(|err| Error::Sandbox(format!("bind flatpak /app failed: {err}")))?;
    remount_ro(&app)?;

    if launch.app_files.join("lib").is_dir() {
        env_info.ld_paths.push("/app/lib".to_string());
    }

    // 3. Mount declared runtime and app extensions (GL, codecs, locales, themes, etc.).
    let mut runtime_entries_cache: Option<Vec<(String, PathBuf, PathBuf)>> = None;
    mount_extensions(
        &usr,
        "/usr",
        &launch.runtime_meta.extensions(),
        &launch.runtime_arch,
        &launch.runtime_branch,
        &launch.roots,
        &mut runtime_entries_cache,
        &mut env_info.ld_paths,
    );
    mount_extensions(
        &app,
        "/app",
        &launch.app_meta.extensions(),
        &launch.app_arch,
        &launch.app_branch,
        &launch.roots,
        &mut runtime_entries_cache,
        &mut env_info.ld_paths,
    );

    // 4. Mount /sys (recursive bind from host so Mesa/DRM/Vulkan can query PCI/DRM nodes),
    // mask /sys/fs/cgroup with an empty RO tmpfs, and best-effort remount RO recursively.
    if Path::new("/sys").is_dir() {
        let sys = newroot.join("sys");
        fs::create_dir_all(&sys).map_err(|source| Error::Io {
            path: sys.clone(),
            source,
        })?;
        if mount_bind_recursive("/sys", &sys).is_ok() {
            mask_sys_cgroups(&sys);
            let _ = remount_ro_recursive(&sys);
        }
    }

    // 5. Build /etc on a small tmpfs backed by runtime /usr/etc plus minimal identity files.
    setup_flatpak_etc(
        newroot,
        &launch.runtime_files.join("etc"),
        host_home,
        uid,
        gid,
        net,
        &env_info.ld_paths,
    )?;

    // 6. Build isolated writable /var (/var/tmp bound to session tmp, plus cache/config/data).
    let var = newroot.join("var");
    fs::create_dir_all(&var).map_err(|source| Error::Io {
        path: var.clone(),
        source,
    })?;
    mount(
        "tmpfs",
        &var,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(c"mode=0755,size=64m"),
    )
    .map_err(|err| Error::Sandbox(format!("mount flatpak /var tmpfs failed: {err}")))?;

    for sub in ["cache", "config", "data"] {
        let p = var.join(sub);
        let _ = fs::create_dir_all(&p);
    }
    let var_tmp = var.join("tmp");
    let _ = fs::create_dir_all(&var_tmp);
    let _ = fs::set_permissions(&var_tmp, fs::Permissions::from_mode(0o1777));
    let _ = mount_bind(session_tmp, &var_tmp);
    let _ = symlink("/run", var.join("run"));

    // 7. Write minimal /.flatpak-info so apps detect Flatpak resource paths cleanly.
    let info_content = format!(
        "[Application]\nname={}\nruntime={}\n\n[Instance]\nflatpak-version=1.15.0\n",
        launch.app_id, launch.runtime_ref
    );
    let _ = fs::write(newroot.join(".flatpak-info"), info_content);

    Ok(env_info)
}

/// Bind host fonts and icon themes read-only under `/run/host` (called after
/// `newroot/run` tmpfs is created).
///
/// Fails closed: because `/run` is Landlock read-write, any host asset whose
/// read-only remount fails is immediately detached rather than left writable.
pub fn mount_host_assets(newroot_run: &Path) {
    let host_dir = newroot_run.join("host");
    if fs::create_dir_all(&host_dir).is_err() {
        return;
    }
    if Path::new("/usr/share/fonts").is_dir() {
        let dst = host_dir.join("fonts");
        if fs::create_dir_all(&dst).is_ok()
            && mount_bind("/usr/share/fonts", &dst).is_ok()
            && remount_ro(&dst).is_err()
        {
            let _ = unmount(&dst, UnmountFlags::DETACH);
        }
    }
    if Path::new("/usr/share/icons").is_dir() {
        let dst = host_dir.join("share/icons");
        if fs::create_dir_all(&dst).is_ok()
            && mount_bind("/usr/share/icons", &dst).is_ok()
            && remount_ro(&dst).is_err()
        {
            let _ = unmount(&dst, UnmountFlags::DETACH);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mount_extensions(
    base_host_path: &Path,
    base_container_path: &str,
    extensions: &[ExtensionSpec],
    arch: &str,
    default_branch: &str,
    roots: &[PathBuf],
    runtime_entries_cache: &mut Option<Vec<(String, PathBuf, PathBuf)>>,
    ld_paths: &mut Vec<String>,
) {
    let nvidia_active = Path::new("/sys/module/nvidia").is_dir();

    for ext in extensions {
        if !is_safe_ref_component(&ext.name) || !is_safe_rel_subpath(&ext.directory) {
            continue;
        }
        // Open the extension mountpoint strictly beneath `base_host_path`
        // without following any symlinks out of `newroot`.
        let Ok(target_fd) =
            unbox_sys::open_under_no_follow(base_host_path, Path::new(&ext.directory))
        else {
            continue;
        };
        let target = base_host_path.join(&ext.directory);
        let Ok(tmeta) = fs::symlink_metadata(&target) else {
            continue;
        };
        if !tmeta.is_dir() {
            continue;
        }
        let target_proc = PathBuf::from(format!("/proc/self/fd/{}", target_fd.as_raw_fd()));
        let versions: Vec<&str> = if ext.versions.is_empty() {
            vec![default_branch]
        } else {
            ext.versions.iter().map(String::as_str).collect()
        };

        if !ext.subdirectories {
            if let Some(files) = find_extension_files(roots, &ext.name, arch, &versions)
                && mount_bind(&files, &target_proc).is_ok()
            {
                let ro_ok =
                    unbox_sys::open_under_no_follow(base_host_path, Path::new(&ext.directory))
                        .ok()
                        .is_some_and(|mounted_fd| {
                            remount_ro_fd(mounted_fd.as_raw_fd(), &target, false).is_ok()
                        });
                if !ro_ok {
                    let _ = unmount(&target, UnmountFlags::DETACH);
                    continue;
                }
                for p in &ext.add_ld_path {
                    if !is_safe_rel_subpath(p) {
                        continue;
                    }
                    let cand = target.join(p);
                    if cand.is_dir() {
                        push_unique(
                            ld_paths,
                            format!("{base_container_path}/{}/{p}", ext.directory),
                        );
                    }
                }
            }
            continue;
        }

        // Subdirectory extension point (e.g., org.freedesktop.Platform.GL -> default, nvidia-...).
        let prefix = format!("{}.", ext.name);
        let mut matched: Vec<(String, String, PathBuf, i32)> = Vec::new();

        let runtime_entries = runtime_entries_cache.get_or_insert_with(|| {
            let mut cached = Vec::new();
            for root in roots {
                let Ok(entries) = fs::read_dir(root.join("runtime")) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let dir_name = entry.file_name().to_string_lossy().into_owned();
                    cached.push((dir_name, entry.path(), root.clone()));
                }
            }
            cached
        });

        for (dir_name, entry_path, entry_root) in runtime_entries.iter() {
            let Some(subname) = dir_name.strip_prefix(&prefix) else {
                continue;
            };
            if !is_safe_ref_component(subname) {
                continue;
            }
            if ext.active_gl_only && subname.starts_with("nvidia-") && !nvidia_active {
                continue;
            }
            for ver in &versions {
                if !is_safe_ref_component(ver) {
                    continue;
                }
                let active = entry_path.join(arch).join(ver).join("active");
                let Some(canon) = canonical_inside_root(entry_root, &active) else {
                    continue;
                };
                let Some(files) = canonical_inside_root(entry_root, &canon.join("files")) else {
                    continue;
                };
                if !files.is_dir() {
                    continue;
                }
                let priority = canonical_inside_root(entry_root, &canon.join("metadata"))
                    .and_then(|mp| fs::read_to_string(mp).ok())
                    .and_then(|t| {
                        KeyFile::parse(&t)
                            .get("ExtensionOf", "priority")
                            .and_then(|p| p.parse::<i32>().ok())
                    })
                    .unwrap_or(0);
                if !matched.iter().any(|(_, _, existing, _)| existing == &files) {
                    matched.push((subname.to_string(), (*ver).to_string(), files, priority));
                }
            }
        }

        if matched.is_empty() {
            continue;
        }
        // Highest priority first; deterministic tie-break by subname then version.
        matched.sort_by(|a, b| {
            b.3.cmp(&a.3)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });

        // Mount a small tmpfs at the extension point directory so we can create
        // child mountpoints and merge-dirs symlinks.
        if mount(
            "tmpfs",
            &target_proc,
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV,
            Some(c"mode=0755,size=4m"),
        )
        .is_err()
        {
            continue;
        }

        let mut used_names: HashSet<String> = HashSet::new();
        let mut mounted_subs: Vec<(String, PathBuf)> = Vec::new();

        for (subname, ver, files, _) in matched {
            let mount_name = if used_names.insert(subname.clone()) {
                subname
            } else {
                let alt = format!("{subname}-{ver}");
                if !used_names.insert(alt.clone()) {
                    continue;
                }
                alt
            };
            if !is_safe_ref_component(&mount_name) {
                continue;
            }
            let Ok(sub_fd) =
                unbox_sys::ensure_dir_no_follow(&target, Path::new(&mount_name), false)
            else {
                continue;
            };
            let sub_proc = PathBuf::from(format!("/proc/self/fd/{}", sub_fd.as_raw_fd()));
            let sub_dst = target.join(&mount_name);
            if mount_bind(&files, &sub_proc).is_ok() {
                let ro_ok = unbox_sys::open_under_no_follow(&target, Path::new(&mount_name))
                    .ok()
                    .is_some_and(|mounted_fd| {
                        remount_ro_fd(mounted_fd.as_raw_fd(), &sub_dst, false).is_ok()
                    });
                if ro_ok {
                    mounted_subs.push((mount_name, files));
                } else {
                    let _ = unmount(&sub_dst, UnmountFlags::DETACH);
                }
            }
        }

        for (mount_name, files) in &mounted_subs {
            for p in &ext.add_ld_path {
                if !is_safe_rel_subpath(p) {
                    continue;
                }
                if files.join(p).is_dir() {
                    push_unique(
                        ld_paths,
                        format!("{base_container_path}/{}/{mount_name}/{p}", ext.directory),
                    );
                } else if target.join(p).is_dir() {
                    push_unique(
                        ld_paths,
                        format!("{base_container_path}/{}/{p}", ext.directory),
                    );
                }
            }
        }

        // Populate merge-dirs with symlinks pointing to absolute container paths.
        for mdir in &ext.merge_dirs {
            let mdir = mdir.trim_end_matches('/');
            if !is_safe_rel_subpath(mdir) {
                continue;
            }
            let merged_dst = target.join(mdir);
            let mut created_dir = false;
            for (mount_name, files) in &mounted_subs {
                let Some(src_dir) = resolve_inside(files, mdir) else {
                    continue;
                };
                let Ok(entries) = fs::read_dir(&src_dir) else {
                    continue;
                };
                if !created_dir {
                    if unbox_sys::ensure_dir_no_follow(&target, Path::new(mdir), false).is_err() {
                        break;
                    }
                    created_dir = true;
                }
                for entry in entries.flatten() {
                    let fname = entry.file_name();
                    let fname_str = fname.to_string_lossy();
                    if !is_safe_ref_component(&fname_str) {
                        continue;
                    }
                    let link_path = merged_dst.join(&fname);
                    if link_path.symlink_metadata().is_ok() {
                        continue;
                    }
                    let container_target = format!(
                        "{base_container_path}/{}/{mount_name}/{mdir}/{fname_str}",
                        ext.directory
                    );
                    let _ = symlink(container_target, &link_path);
                }
            }
        }
    }
}

/// Resolve `rel` inside `root` even if intermediate components are relative
/// symlinks (such as `glvnd -> share/glvnd` inside GL extensions), while
/// ensuring the canonical destination never escapes `root`.
fn resolve_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    if !is_safe_rel_subpath(rel) {
        return None;
    }
    let candidate = root.join(rel);
    if candidate.is_dir() {
        return canonical_inside_root(root, &candidate);
    }
    // Walk component-by-component following relative symlinks within `root`.
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        cur.push(comp);
        if let Ok(link_target) = fs::read_link(&cur)
            && link_target.is_relative()
            && let Some(parent) = cur.parent()
        {
            cur = parent.join(link_target);
        }
    }
    canonical_inside_root(root, &cur)
}

fn find_extension_files(
    roots: &[PathBuf],
    ext_name: &str,
    arch: &str,
    versions: &[&str],
) -> Option<PathBuf> {
    if !is_safe_ref_component(ext_name) || !is_safe_ref_component(arch) {
        return None;
    }
    for root in roots {
        for ver in versions {
            if !is_safe_ref_component(ver) {
                continue;
            }
            let active = root
                .join("runtime")
                .join(ext_name)
                .join(arch)
                .join(ver)
                .join("active");
            if let Some(canon) = canonical_inside_root(root, &active)
                && let Some(files) = canonical_inside_root(root, &canon.join("files"))
                && files.is_dir()
            {
                return Some(files);
            }
        }
    }
    None
}

fn setup_flatpak_etc(
    newroot: &Path,
    runtime_etc: &Path,
    host_home: &Path,
    uid: u32,
    gid: u32,
    net: bool,
    ld_paths: &[String],
) -> Result<()> {
    let etc = newroot.join("etc");
    fs::create_dir_all(&etc).map_err(|source| Error::Io {
        path: etc.clone(),
        source,
    })?;
    mount(
        "tmpfs",
        &etc,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        Some(c"mode=0755,size=4m"),
    )
    .map_err(|err| Error::Sandbox(format!("mount flatpak /etc tmpfs failed: {err}")))?;

    const OVERRIDDEN: &[&str] = &[
        "passwd",
        "group",
        "machine-id",
        "localtime",
        "resolv.conf",
        "hosts",
        "ld.so.conf",
        "ld.so.cache",
        "mtab",
    ];

    if let Ok(entries) = fs::read_dir(runtime_etc) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if OVERRIDDEN.contains(&name_str.as_ref()) {
                continue;
            }
            let _ = symlink(format!("/usr/etc/{name_str}"), etc.join(&name));
        }
    }

    let _ = symlink("/proc/self/mounts", etc.join("mtab"));

    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let passwd = format!(
        "root:x:0:0:root:/root:/bin/sh\n{user}:x:{uid}:{gid}:{user}:{}:/bin/sh\n",
        host_home.display()
    );
    let _ = fs::write(etc.join("passwd"), passwd);
    let group = format!("root:x:0:\n{user}:x:{gid}:\n");
    let _ = fs::write(etc.join("group"), group);

    let machine_id = fs::read_to_string("/etc/machine-id")
        .unwrap_or_else(|_| "00000000000000000000000000000000\n".to_string());
    let _ = fs::write(etc.join("machine-id"), machine_id);

    if Path::new("/etc/localtime").exists() {
        let lt = etc.join("localtime");
        if File::create(&lt).is_ok() && mount_bind("/etc/localtime", &lt).is_ok() {
            if remount_ro(&lt).is_err() {
                let _ = unmount(&lt, UnmountFlags::DETACH);
                let _ = fs::remove_file(&lt);
                let _ = symlink("/usr/share/zoneinfo/UTC", &lt);
            }
        } else {
            let _ = fs::remove_file(&lt);
            let _ = symlink("/usr/share/zoneinfo/UTC", &lt);
        }
    } else {
        let _ = symlink("/usr/share/zoneinfo/UTC", etc.join("localtime"));
    }

    if net {
        if let Ok(resolv) = fs::read("/etc/resolv.conf") {
            let _ = fs::write(etc.join("resolv.conf"), resolv);
        }
        if let Ok(hosts) = fs::read("/etc/hosts") {
            let _ = fs::write(etc.join("hosts"), hosts);
        } else {
            let _ = fs::write(
                etc.join("hosts"),
                "127.0.0.1 localhost unbox\n::1 localhost\n",
            );
        }
    } else {
        let _ = fs::write(
            etc.join("hosts"),
            "127.0.0.1 localhost unbox\n::1 localhost\n",
        );
    }

    if !ld_paths.is_empty() {
        let mut conf = ld_paths.join("\n");
        conf.push('\n');
        let _ = fs::write(etc.join("ld.so.conf"), conf);
    }

    Ok(())
}

/// Extra Landlock read-only paths required for a mounted Flatpak container.
pub fn extra_ro_paths() -> Vec<PathBuf> {
    vec![PathBuf::from("/app"), PathBuf::from("/.flatpak-info")]
}

/// Extra Landlock read-write paths required for a mounted Flatpak container.
pub fn extra_rw_paths() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/var/tmp"),
        PathBuf::from("/var/cache"),
        PathBuf::from("/var/config"),
        PathBuf::from("/var/data"),
    ]
}

/// Apply Flatpak runtime, app, and invocation environment variables on top of
/// UnBox's base clean environment.
pub fn apply_env(
    cmd: &mut std::process::Command,
    launch: &FlatpakLaunch,
    mounted: &MountedFlatpakEnv,
    home: &Path,
    gpu: bool,
) {
    cmd.env("PATH", "/app/bin:/usr/bin:/bin");
    cmd.env("FLATPAK_ID", &launch.app_id);

    // Match standard Flatpak per-app XDG directory layout under
    // `$HOME/.var/app/<app-id>` so mounted `--ro`/`--cow`/`--rw` Flatpak data
    // directories are picked up automatically by every packaged app.
    // Only pre-create subdirectories when `$HOME/.var/app/<app-id>` already
    // exists (e.g. from a user mount) so an unused scratch `$HOME` stays clean.
    let app_var_dir = home.join(".var/app").join(&launch.app_id);
    let xdg_config = app_var_dir.join("config");
    let xdg_data = app_var_dir.join("data");
    let xdg_cache = app_var_dir.join("cache");
    let xdg_state = app_var_dir.join(".local/state");
    if app_var_dir.is_dir() {
        for dir in [&xdg_config, &xdg_data, &xdg_cache, &xdg_state] {
            let _ = fs::create_dir_all(dir);
        }
        // Honor standard Flatpak `[Context] persistent=<rel1>;<rel2>` metadata
        // by symlinking `$HOME/<rel>` -> `$HOME/.var/app/<app-id>/<rel>` when
        // the target does not already exist.
        if let Some(persistent) = launch.app_meta.get("Context", "persistent") {
            for raw_rel in persistent
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let rel = Path::new(raw_rel);
                if rel.is_absolute()
                    || rel.components().any(|c| {
                        matches!(
                            c,
                            std::path::Component::ParentDir
                                | std::path::Component::RootDir
                                | std::path::Component::Prefix(_)
                        )
                    })
                {
                    continue;
                }
                let src = app_var_dir.join(rel);
                let dst = home.join(rel);
                if fs::create_dir_all(&src).is_ok()
                    && dst.symlink_metadata().is_err()
                    && let Some(parent) = dst.parent()
                    && fs::create_dir_all(parent).is_ok()
                {
                    let _ = symlink(&src, &dst);
                }
            }
        }
    }
    cmd.env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CACHE_HOME", &xdg_cache)
        .env("XDG_STATE_HOME", &xdg_state)
        .env("XDG_DATA_DIRS", "/app/share:/usr/share");

    let mut env_map: BTreeMap<String, String> = BTreeMap::new();
    let mut unset_keys: HashSet<String> = HashSet::new();

    // Runtime [Environment] first, then App [Environment], then explicit launch overrides.
    for (k, v) in launch.runtime_meta.section_entries("Environment") {
        env_map.insert(k.clone(), v.clone());
    }
    for (k, v) in launch.app_meta.section_entries("Environment") {
        env_map.insert(k.clone(), v.clone());
    }

    if let Some(unset_list) = launch.app_meta.get("Context", "unset-environment") {
        for k in unset_list
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            unset_keys.insert(k.to_string());
        }
    }
    for k in &launch.unset_env {
        unset_keys.insert(k.clone());
    }

    // Merge LD_LIBRARY_PATH from mounted extension add-ld-path entries + metadata.
    let mut ld_merged: Vec<String> = mounted.ld_paths.clone();
    if let Some(meta_ld) = env_map.remove("LD_LIBRARY_PATH") {
        for p in meta_ld.split(':').map(str::trim).filter(|s| !s.is_empty()) {
            push_unique(&mut ld_merged, p.to_string());
        }
    }

    // Explicit caller overrides (`KEY=VAL` or `flatpak run --env=...`).
    for (k, v) in &launch.extra_env {
        unset_keys.remove(k);
        if k == "LD_LIBRARY_PATH" {
            for p in v.split(':').map(str::trim).filter(|s| !s.is_empty()) {
                push_unique(&mut ld_merged, p.to_string());
            }
        } else {
            env_map.insert(k.clone(), v.clone());
        }
    }

    for k in &unset_keys {
        cmd.env_remove(k);
        env_map.remove(k);
    }

    for (k, v) in env_map {
        if v.is_empty() {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }

    if !ld_merged.is_empty() {
        cmd.env("LD_LIBRARY_PATH", ld_merged.join(":"));
    }

    if !gpu {
        apply_software_renderer_env(cmd);
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.iter().any(|x| x == &item) {
        vec.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_flatpak_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "unbox-flatpak-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let app_commit = root.join("app/org.example.Demo/x86_64/stable/commit1");
        fs::create_dir_all(app_commit.join("files/bin")).unwrap();
        fs::write(app_commit.join("files/bin/demoapp"), "#!/bin/sh\necho hi\n").unwrap();
        fs::write(
            app_commit.join("metadata"),
            "[Application]\nname=org.example.Demo\nruntime=org.example.Runtime/x86_64/1.0\ncommand=demoapp\n\n[Environment]\nFOO=bar\n",
        )
        .unwrap();
        let active_link = root.join("app/org.example.Demo/x86_64/stable/active");
        symlink("commit1", &active_link).unwrap();
        let current_link = root.join("app/org.example.Demo/current");
        symlink("x86_64/stable", &current_link).unwrap();

        let rt_commit = root.join("runtime/org.example.Runtime/x86_64/1.0/commit2");
        fs::create_dir_all(rt_commit.join("files/bin")).unwrap();
        fs::create_dir_all(rt_commit.join("files/etc")).unwrap();
        fs::write(
            rt_commit.join("metadata"),
            "[Runtime]\nname=org.example.Runtime\nruntime=org.example.Runtime/x86_64/1.0\n",
        )
        .unwrap();
        symlink(
            "commit2",
            root.join("runtime/org.example.Runtime/x86_64/1.0/active"),
        )
        .unwrap();
        root
    }

    #[test]
    fn resolves_flatpak_run_app_id_and_bare_command() {
        let root = temp_flatpak_root("resolve");
        let roots = vec![root.clone()];

        let l1 = resolve_command_in_roots(
            "flatpak run --filesystem=host --env=A=1 org.example.Demo --flag 'hello world'",
            &roots,
        )
        .expect("flatpak run should resolve");
        assert_eq!(l1.app_id, "org.example.Demo");
        assert_eq!(l1.inner_command, "demoapp --flag 'hello world'");
        assert_eq!(l1.extra_env, vec![("A".to_string(), "1".to_string())]);

        let l2 = resolve_command_in_roots("org.example.Demo --version", &roots)
            .expect("app id should resolve");
        assert_eq!(l2.app_id, "org.example.Demo");
        assert_eq!(l2.inner_command, "demoapp --version");

        let l3 = resolve_command_in_roots("X=2 demoapp --check 2>&1", &roots)
            .expect("bare command should resolve");
        assert_eq!(l3.app_id, "org.example.Demo");
        assert_eq!(l3.inner_command, "demoapp --check 2>&1");
        assert_eq!(l3.extra_env, vec![("X".to_string(), "2".to_string())]);

        assert!(resolve_command_in_roots("flatpak list --app", &roots).is_none());
        assert!(resolve_command_in_roots("echo demoapp", &roots).is_none());
        assert!(resolve_command_in_roots("", &roots).is_none());
        assert!(resolve_command_in_roots("   ", &roots).is_none());
        assert!(resolve_command_in_roots("/usr/bin/demoapp --version", &roots).is_none());
        assert!(resolve_command("/usr/bin/demoapp --version", &[]).is_none());
        assert!(resolve_command("", &[]).is_none());

        // Explicit `flatpak run` for an uninstalled app returns Error instead of NotFlatpak
        match resolve_command_checked_in_roots("flatpak run org.example.Missing", &roots) {
            ResolveOutcome::Error(msg) => assert!(msg.contains("org.example.Missing")),
            other => panic!("expected ResolveOutcome::Error, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keyfile_parses_extensions_and_environment() {
        let kf = KeyFile::parse(
            "[Application]\nname=org.example.App\ncommand=appbin\n\n\
             [Environment]\nLD_LIBRARY_PATH=/app/lib\n\n\
             [Extension org.freedesktop.Platform.GL]\n\
             directory = lib/GL\n\
             subdirectories = true\n\
             versions = 26.08;1.4\n\
             add-ld-path = lib:default/lib\n\
             merge-dirs = vulkan/icd.d;lib/dri\n",
        );
        assert_eq!(kf.get("Application", "command"), Some("appbin"));
        let exts = kf.extensions();
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].name, "org.freedesktop.Platform.GL");
        assert!(exts[0].subdirectories);
        assert_eq!(exts[0].versions, vec!["26.08", "1.4"]);
        assert_eq!(exts[0].merge_dirs, vec!["vulkan/icd.d", "lib/dri"]);
        assert_eq!(exts[0].add_ld_path, vec!["lib", "default/lib"]);
    }

    #[test]
    fn apply_env_sets_flatpak_id_and_var_app_xdg_dirs() {
        let root = temp_flatpak_root("env");
        let roots = vec![root.clone()];
        let launch = resolve_command_in_roots("org.example.Demo", &roots).expect("should resolve");
        let home = root.join("fake-home");
        fs::create_dir_all(&home).unwrap();
        let mounted = MountedFlatpakEnv::default();
        let mut cmd = std::process::Command::new("/bin/sh");
        apply_env(&mut cmd, &launch, &mounted, &home, true);

        let envs: BTreeMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        let var_app = home.join(".var/app/org.example.Demo");
        assert_eq!(
            envs.get("FLATPAK_ID").map(String::as_str),
            Some("org.example.Demo")
        );
        assert_eq!(
            envs.get("XDG_CONFIG_HOME").map(PathBuf::from),
            Some(var_app.join("config"))
        );
        assert_eq!(
            envs.get("XDG_DATA_HOME").map(PathBuf::from),
            Some(var_app.join("data"))
        );
        assert_eq!(
            envs.get("XDG_CACHE_HOME").map(PathBuf::from),
            Some(var_app.join("cache"))
        );
        assert_eq!(
            envs.get("XDG_STATE_HOME").map(PathBuf::from),
            Some(var_app.join(".local/state"))
        );
        assert_eq!(
            envs.get("XDG_DATA_DIRS").map(String::as_str),
            Some("/app/share:/usr/share")
        );
        // Empty scratch home should remain clean until the app writes or mounts `.var/app/<id>`.
        assert!(!home.join(".var").exists());

        // When `.var/app/<id>` is mounted/present, standard XDG subdirs and
        // `[Context] persistent=...` relative paths are wired automatically.
        fs::create_dir_all(&var_app).unwrap();
        let mut launch_with_persistent = launch.clone();
        launch_with_persistent.app_meta = KeyFile::parse(
            "[Application]\nname=org.example.Demo\ncommand=demoapp\n\n\
             [Context]\npersistent=.local/state;../escape;/abs/path;.my-app\n",
        );
        let mut cmd2 = std::process::Command::new("/bin/sh");
        apply_env(&mut cmd2, &launch_with_persistent, &mounted, &home, true);
        assert!(var_app.join("config").is_dir());
        assert!(var_app.join("data").is_dir());
        assert!(var_app.join("cache").is_dir());
        assert!(var_app.join(".local/state").is_dir());
        assert_eq!(
            fs::read_link(home.join(".local/state")).unwrap(),
            var_app.join(".local/state")
        );
        assert_eq!(
            fs::read_link(home.join(".my-app")).unwrap(),
            var_app.join(".my-app")
        );
        assert!(!home.join("../escape").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_branch_arch_traversal_symlink_escape_and_rw_roots() {
        let root = temp_flatpak_root("sec");
        let outside = std::env::temp_dir().join(format!(
            "unbox-flatpak-outside-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(outside.join("active/files")).unwrap();
        fs::write(
            outside.join("active/metadata"),
            "[Application]\nname=org.example.Demo\nruntime=org.example.Runtime/x86_64/1.0\ncommand=/bin/sh\n",
        )
        .unwrap();

        let roots = vec![root.clone()];

        // Absolute --branch / --arch traversal must fail closed.
        let abs_cmd = format!(
            "flatpak run --branch={} org.example.Demo",
            outside.display()
        );
        assert!(matches!(
            resolve_command_checked_in_roots(&abs_cmd, &roots),
            ResolveOutcome::Error(_)
        ));
        assert!(matches!(
            resolve_command_checked_in_roots(
                "flatpak run --branch=../../outside org.example.Demo",
                &roots
            ),
            ResolveOutcome::Error(_)
        ));
        assert!(matches!(
            resolve_command_checked_in_roots(
                "flatpak run --arch=../../outside org.example.Demo",
                &roots
            ),
            ResolveOutcome::Error(_)
        ));

        // Symlinked active/files pointing outside the Flatpak root must be rejected.
        let escaped_commit = root.join("app/org.example.Escaped/x86_64/stable/commit1");
        fs::create_dir_all(&escaped_commit).unwrap();
        symlink(&outside, escaped_commit.join("files")).unwrap();
        fs::write(
            escaped_commit.join("metadata"),
            "[Application]\nname=org.example.Escaped\nruntime=org.example.Runtime/x86_64/1.0\ncommand=/bin/sh\n",
        )
        .unwrap();
        symlink(
            "commit1",
            root.join("app/org.example.Escaped/x86_64/stable/active"),
        )
        .unwrap();
        assert!(resolve_command_in_roots("flatpak run org.example.Escaped", &roots).is_none());

        // Extension metadata with traversal or absolute paths must be filtered out.
        let bad_kf = KeyFile::parse(
            "[Extension ../../evil]\ndirectory=lib/ok\n\n\
             [Extension org.example.BadDir]\ndirectory=../../../etc\n\n\
             [Extension org.example.AbsDir]\ndirectory=/etc/evil\n\n\
             [Extension org.example.Good]\ndirectory=lib/ext\nmerge-dirs=../escape;/abs;good/dir\nversions=../1;2.0\n",
        );
        let exts = bad_kf.extensions();
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].name, "org.example.Good");
        assert_eq!(exts[0].merge_dirs, vec!["good/dir"]);
        assert_eq!(exts[0].versions, vec!["2.0"]);

        // discover_roots must ignore --rw and --cow mounts even if they have app/runtime/repo.
        fs::create_dir_all(root.join("repo")).unwrap();
        let rw_mount = MountSpec::new(&root, MountMode::Rw).unwrap();
        let cow_mount = MountSpec::new(&root, MountMode::Cow).unwrap();
        let ro_mount = MountSpec::new(&root, MountMode::Ro).unwrap();
        let canon_root = fs::canonicalize(&root).unwrap();
        assert!(!discover_roots(&[rw_mount]).contains(&canon_root));
        assert!(!discover_roots(&[cow_mount]).contains(&canon_root));
        assert!(discover_roots(&[ro_mount]).contains(&canon_root));

        // UTF-8 tokens in scan_leading_tokens must not be corrupted to Latin-1.
        let utf8 = resolve_command_in_roots(
            "GREET=héllo_世界 flatpak run --env=NAME=日本語 org.example.Demo",
            &roots,
        )
        .expect("utf8 command should resolve");
        assert_eq!(
            utf8.extra_env,
            vec![
                ("GREET".to_string(), "héllo_世界".to_string()),
                ("NAME".to_string(), "日本語".to_string()),
            ]
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
