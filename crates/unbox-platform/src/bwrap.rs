//! Bubblewrap command construction.
//!
//! The builder is typed and never accepts a shell string for host operations.
//! The sandbox command is a fixed argv sequence.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use unbox_core::{Error, Grant, GrantMode, Resolution, Result};

pub(crate) const GUARDS: &[&str] = &[".git/hooks", ".git/config", ".envrc", ".vscode", ".idea"];

pub struct SandboxSpec<'a> {
    pub home: &'a Path,
    pub run: &'a Path,
    pub out: &'a Path,
    pub input: &'a Path,
    pub harness: &'a Path,
    pub resolution: Resolution,
    pub gpu: bool,
    pub net: bool,
    pub pass_env: &'a [String],
    pub grants: &'a [Grant],
    pub strict_home: bool,
    pub hide_system_paths: bool,
    pub seccomp: bool,
}

pub fn build(spec: &SandboxSpec<'_>) -> Result<Vec<String>> {
    let uid = rustix::process::getuid().as_raw();
    let mut args = Vec::new();

    push(&mut args, "--unshare-all");
    push(&mut args, "--cap-drop");
    push(&mut args, "ALL");
    if spec.net {
        push(&mut args, "--share-net");
    }

    push(&mut args, "--ro-bind");
    push(&mut args, "/");
    push(&mut args, "/");
    push(&mut args, "--tmpfs");
    push(&mut args, "/run");
    push(&mut args, "--dir");
    push(&mut args, format!("/run/user/{uid}"));
    push(&mut args, "--dev");
    push(&mut args, "/dev");
    if spec.gpu && Path::new("/dev/dri").is_dir() {
        push(&mut args, "--dev-bind");
        push(&mut args, "/dev/dri");
        push(&mut args, "/dev/dri");
    }

    for hidden in ["/mnt", "/media"] {
        if Path::new(hidden).is_dir() {
            push(&mut args, "--tmpfs");
            push(&mut args, hidden);
        }
    }
    if spec.hide_system_paths {
        for hidden in ["/srv", "/root", "/var/log"] {
            if Path::new(hidden).is_dir() {
                push(&mut args, "--tmpfs");
                push(&mut args, hidden);
            }
        }
    }

    push(&mut args, "--proc");
    push(&mut args, "/proc");
    push(&mut args, "--size");
    push(&mut args, "536870912");
    push(&mut args, "--tmpfs");
    push(&mut args, "/tmp");
    push(&mut args, "--dir");
    push(&mut args, "/tmp/out");
    push(&mut args, "--bind");
    push(&mut args, spec.out.display().to_string());
    push(&mut args, "/tmp/out");
    push(&mut args, "--ro-bind");
    push(&mut args, spec.input.display().to_string());
    push(&mut args, "/tmp/in");
    push(&mut args, "--dir");
    push(&mut args, "/tmp/harness");
    push(&mut args, "--ro-bind");
    push(&mut args, spec.harness.display().to_string());
    push(&mut args, "/tmp/harness");
    push(&mut args, "--tmpfs");
    push(&mut args, spec.home.display().to_string());
    push(&mut args, "--bind");
    push(&mut args, spec.run.display().to_string());
    push(&mut args, format!("/run/user/{uid}"));

    // The AX bridge runs inside the sandbox. Bind the current executable so it
    // does not depend on the caller's working tree being visible.
    if let Ok(executable) = std::env::current_exe() {
        push(&mut args, "--ro-bind");
        push(&mut args, executable.display().to_string());
        push(&mut args, format!("/run/user/{uid}/unbox-bridge"));
    }

    if spec.seccomp {
        push(&mut args, "--seccomp");
        push(&mut args, "3");
    }
    push(&mut args, "--info-fd");
    push(&mut args, "4");

    let mut created = BTreeSet::new();
    created.insert(spec.home.to_path_buf());
    // Apply from the shallowest path to the deepest so a specific child grant
    // always wins over a broader parent grant, regardless of CLI order.
    let mut ordered: Vec<&Grant> = spec.grants.iter().collect();
    ordered.sort_by_key(|grant| grant.path.components().count());
    for grant in ordered {
        let target = grant.path.as_path();
        if !target.starts_with(spec.home) || target == spec.home {
            return Err(Error::InvalidArgument(format!(
                "grant must be inside $HOME: {}",
                target.display()
            )));
        }
        add_parents(&mut args, &mut created, spec.home, target.parent())?;
        match grant.mode {
            GrantMode::Read => {
                push(&mut args, "--ro-bind");
                push(&mut args, target.display().to_string());
                push(&mut args, target.display().to_string());
            }
            GrantMode::Write => {
                push(&mut args, "--bind");
                push(&mut args, target.display().to_string());
                push(&mut args, target.display().to_string());
                if grant.guards {
                    add_guards(&mut args, target)?;
                }
            }
            GrantMode::Tmpfs => {
                push(&mut args, "--dir");
                push(&mut args, target.display().to_string());
                push(&mut args, "--overlay-src");
                push(&mut args, target.display().to_string());
                push(&mut args, "--tmp-overlay");
                push(&mut args, target.display().to_string());
            }
        }
    }

    if spec.strict_home {
        push(&mut args, "--remount-ro");
        push(&mut args, spec.home.display().to_string());
    }

    push(&mut args, "--clearenv");
    for (key, value) in env(spec) {
        push(&mut args, "--setenv");
        push(&mut args, key);
        push(&mut args, value);
    }
    push(&mut args, "--chdir");
    push(&mut args, "/tmp");
    push(&mut args, "dbus-run-session");
    push(&mut args, "--");
    push(&mut args, "sway");
    push(&mut args, "-c");
    push(&mut args, "/tmp/harness/sway.conf");

    Ok(args)
}

fn push(args: &mut Vec<String>, value: impl Into<String>) {
    args.push(value.into());
}

fn add_parents(
    args: &mut Vec<String>,
    created: &mut BTreeSet<PathBuf>,
    home: &Path,
    parent: Option<&Path>,
) -> Result<()> {
    let mut pending = Vec::new();
    let mut current = parent;
    while let Some(path) = current {
        if path == home {
            break;
        }
        if !path.starts_with(home) {
            return Err(Error::InvalidArgument(format!(
                "grant parent escapes $HOME: {}",
                path.display()
            )));
        }
        pending.push(path.to_path_buf());
        current = path.parent();
    }
    pending.reverse();
    for dir in pending {
        if created.insert(dir.clone()) {
            push(args, "--dir");
            push(args, dir.display().to_string());
        }
    }
    Ok(())
}

fn add_guards(args: &mut Vec<String>, target: &Path) -> Result<()> {
    for rel in GUARDS {
        let source = target.join(rel);
        let Ok(canonical) = std::fs::canonicalize(&source) else {
            continue;
        };
        if !canonical.starts_with(target) {
            continue;
        }
        push(args, "--ro-bind");
        push(args, canonical.display().to_string());
        push(args, target.join(rel).display().to_string());
    }
    Ok(())
}

fn env(spec: &SandboxSpec<'_>) -> Vec<(String, String)> {
    let uid = rustix::process::getuid().as_raw();
    let mut out: Vec<(String, String)> = vec![
        ("HOME".into(), spec.home.display().to_string()),
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        (
            "LANG".into(),
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
        ),
        ("TERM".into(), "xterm-256color".into()),
        (
            "USER".into(),
            std::env::var("USER").unwrap_or_else(|_| "user".into()),
        ),
        ("SHELL".into(), "/bin/sh".into()),
        ("XDG_RUNTIME_DIR".into(), format!("/run/user/{uid}")),
        ("XDG_SESSION_TYPE".into(), "wayland".into()),
        ("XDG_CURRENT_DESKTOP".into(), "sway".into()),
        ("XDG_DATA_DIRS".into(), "/usr/local/share:/usr/share".into()),
        ("XDG_CONFIG_DIRS".into(), "/etc/xdg".into()),
        ("SHOT_DIR".into(), "/tmp/out".into()),
        ("WLR_BACKENDS".into(), "headless".into()),
        (
            "WLR_RENDERER".into(),
            if spec.gpu { "gles2" } else { "pixman" }.into(),
        ),
        ("ALSA_CONFIG_PATH".into(), "/tmp/harness/asound.conf".into()),
        ("SDL_AUDIODRIVER".into(), "dummy".into()),
        ("PULSE_SERVER".into(), "unix:/tmp/out/no-pulse".into()),
        ("WLR_LIBINPUT_NO_DEVICES".into(), "1".into()),
        ("WLR_HEADLESS_OUTPUTS".into(), "1".into()),
        ("UNBOX_RESOLUTION".into(), spec.resolution.to_string()),
    ];
    for key in spec.pass_env {
        if key.is_empty() || out.iter().any(|(existing, _)| existing == key) {
            continue;
        }
        if let Ok(value) = std::env::var(key) {
            out.push((key.clone(), value));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{SandboxSpec, build};
    use std::path::Path;
    use unbox_core::{Grant, GrantMode, Resolution};

    fn spec<'a>(home: &'a Path, grants: &'a [Grant]) -> SandboxSpec<'a> {
        SandboxSpec {
            home,
            run: Path::new("/run"),
            out: Path::new("/out"),
            input: Path::new("/in"),
            harness: Path::new("/harness"),
            resolution: Resolution::DEFAULT,
            gpu: false,
            net: false,
            pass_env: &[],
            grants,
            strict_home: false,
            hide_system_paths: false,
            seccomp: true,
        }
    }

    #[test]
    fn builds_home_and_media_masks() {
        let home = Path::new("/home/u");
        let args = build(&spec(home, &[])).unwrap();
        assert!(has_pair(&args, "--tmpfs", "/home/u"));
        assert!(has_pair(&args, "--tmpfs", "/mnt"));
        assert!(has_pair(&args, "--seccomp", "3"));
        assert!(has_pair(&args, "--info-fd", "4"));
        assert!(!args.iter().any(|arg| arg == "sh"));
    }

    #[test]
    fn builds_each_grant_mode() {
        let home = Path::new("/home/u");
        let grants = vec![
            Grant::new("/home/u/read", GrantMode::Read).unwrap(),
            Grant::new("/home/u/write", GrantMode::Write).unwrap(),
            Grant::new("/home/u/tmp", GrantMode::Tmpfs).unwrap(),
        ];
        let args = build(&spec(home, &grants)).unwrap();
        assert!(has_triplet(
            &args,
            "--ro-bind",
            "/home/u/read",
            "/home/u/read"
        ));
        assert!(has_triplet(
            &args,
            "--bind",
            "/home/u/write",
            "/home/u/write"
        ));
        assert!(has_pair(&args, "--overlay-src", "/home/u/tmp"));
        assert!(has_pair(&args, "--tmp-overlay", "/home/u/tmp"));
    }

    #[test]
    fn run_is_replaced_before_the_runtime_bind() {
        let home = Path::new("/home/u");
        let args = build(&spec(home, &[])).unwrap();
        let tmpfs = args
            .windows(2)
            .position(|window| window == ["--tmpfs", "/run"])
            .expect("run tmpfs");
        let runtime = args
            .windows(3)
            .position(|window| {
                window[0] == "--bind"
                    && window[1] == "/run"
                    && window[2] == format!("/run/user/{}", rustix::process::getuid().as_raw())
            })
            .expect("runtime bind");
        assert!(tmpfs < runtime);
        assert!(!args.iter().any(|arg| arg == "/run/media"));
    }

    #[test]
    fn deeper_grants_are_applied_after_parents() {
        let home = Path::new("/home/u");
        let grants = vec![
            Grant::new("/home/u/parent/child", GrantMode::Read).unwrap(),
            Grant::new("/home/u/parent", GrantMode::Write).unwrap(),
        ];
        let args = build(&spec(home, &grants)).unwrap();
        let parent = args
            .windows(3)
            .position(|window| window[0] == "--bind" && window[1] == "/home/u/parent")
            .expect("parent grant");
        let child = args
            .windows(3)
            .position(|window| window[0] == "--ro-bind" && window[1] == "/home/u/parent/child")
            .expect("child grant");
        assert!(parent < child);
    }

    #[test]
    fn gpu_binds_the_render_nodes() {
        if !Path::new("/dev/dri").is_dir() {
            return;
        }
        let home = Path::new("/home/u");
        let mut spec = spec(home, &[]);
        spec.gpu = true;
        let args = build(&spec).unwrap();
        assert!(has_triplet(&args, "--dev-bind", "/dev/dri", "/dev/dri"));
    }

    #[test]
    fn pass_env_cannot_override_the_fixed_environment() {
        let home = Path::new("/home/u");
        let names = vec!["HOME".to_string(), "UNBOX_NOT_SET_ANYWHERE".to_string()];
        let mut spec = spec(home, &[]);
        spec.pass_env = &names;
        let args = build(&spec).unwrap();
        let homes = args
            .windows(3)
            .filter(|window| window[0] == "--setenv" && window[1] == "HOME")
            .count();
        assert_eq!(homes, 1);
        assert!(!args.iter().any(|arg| arg == "UNBOX_NOT_SET_ANYWHERE"));
    }

    #[test]
    fn rejects_grants_outside_home() {
        let home = Path::new("/home/u");
        let grants = vec![Grant::new("/etc", GrantMode::Read).unwrap()];
        assert!(build(&spec(home, &grants)).is_err());
    }

    fn has_pair(args: &[String], a: &str, b: &str) -> bool {
        args.windows(2)
            .any(|window| window[0] == a && window[1] == b)
    }

    fn has_triplet(args: &[String], a: &str, b: &str, c: &str) -> bool {
        args.windows(3)
            .any(|window| window[0] == a && window[1] == b && window[2] == c)
    }
}
