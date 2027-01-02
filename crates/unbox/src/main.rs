#![forbid(unsafe_code)]

//! UnBox single-binary CLI and MCP server.

mod prompt;
mod watch;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use unbox_compositor::daemon::{self, DaemonConfig};
use unbox_compositor::session;
use unbox_core::{
    AccessPromptSpec, DaemonRequest, DaemonResponse, ENV_PROMPT_SPEC, ImageFormat, MountMode,
    MountSpec, Resolution, SandboxPolicy, WindowOp,
};
use unbox_mcp::{InlineImagePolicy, Server};
use unbox_sandbox::{ENV_SPEC, LaunchSpec, landlock_policy, ns, seccomp};
use watch::WatchOptions;

#[derive(Parser)]
#[command(
    name = "unbox",
    version,
    about = "Self-contained headless Wayland compositor & kernel sandbox for AI agents (zero external binaries)."
)]
struct Cli {
    /// Session base directory (defaults to /tmp/unbox-<uid> or $UNBOX_BASE).
    #[arg(long, global = true)]
    base: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct PolicyArgs {
    /// Virtual display resolution (WIDTHxHEIGHT).
    #[arg(long, default_value = "1280x720")]
    res: Resolution,

    /// Mount host path read-only inside the sandbox (repeatable).
    #[arg(long = "ro", value_name = "PATH")]
    ro: Vec<String>,

    /// Mount host directory copy-on-write via kernel overlayfs (repeatable; host untouched).
    #[arg(long = "cow", value_name = "PATH")]
    cow: Vec<String>,

    /// Mount host path read-write inside the sandbox (repeatable; guarded by default).
    #[arg(long = "rw", value_name = "PATH")]
    rw: Vec<String>,

    /// Disable read-only write guards (.git/hooks, .git/config, .envrc, .vscode, .idea) on --rw mounts.
    #[arg(long)]
    no_write_guards: bool,

    /// Allow outbound network access inside the sandbox (disabled by default).
    #[arg(long)]
    net: bool,

    /// Enable GPU passthrough (/dev/dri + hardware GLES/dmabuf; enabled automatically when available).
    #[arg(long, conflicts_with = "no_gpu")]
    gpu: bool,

    /// Disable GPU passthrough and force Pixman CPU software rendering.
    #[arg(long, conflicts_with = "gpu")]
    no_gpu: bool,

    /// Start an isolated Xwayland server and X11 WM for X11-only GUI apps (requires Xwayland on host).
    #[arg(long)]
    xwayland: bool,

    /// Allow 32-bit i386 syscalls inside the seccomp filter.
    #[arg(long)]
    allow_32bit: bool,

    /// Allow `type {text_file: ...}` to read files inside this host directory without prompting (repeatable).
    #[arg(long = "allow-type-file", value_name = "DIR")]
    allow_type_file: Vec<String>,

    /// Maximum processes allowed inside each sandbox launch (RLIMIT_NPROC).
    #[arg(long, default_value_t = 512)]
    max_procs: u64,

    /// Disable kernel sandboxing (runs apps directly against the isolated compositor).
    #[arg(long)]
    no_sandbox: bool,
}

fn parse_flag_mount(raw: &str, mode: MountMode) -> Result<MountSpec> {
    let path_str = match raw.rsplit_once(':') {
        Some((p, m)) => {
            let lower = m.to_ascii_lowercase();
            let parsed = match lower.as_str() {
                "ro" | "read" => Some(MountMode::Ro),
                "cow" | "tmpfs" | "overlay" => Some(MountMode::Cow),
                "rw" | "write" => Some(MountMode::Rw),
                _ => None,
            };
            match parsed {
                Some(suffix_mode) if suffix_mode != mode => {
                    let flag = match mode {
                        MountMode::Ro => "--ro",
                        MountMode::Cow => "--cow",
                        MountMode::Rw => "--rw",
                    };
                    bail!(
                        "mount flag {flag} conflicts with mode suffix ':{m}' in '{raw}'; use the matching flag instead"
                    );
                }
                Some(_) => p,
                None => raw,
            }
        }
        None => raw,
    };
    let expanded = unbox_core::config::expand_tilde(path_str)?;
    Ok(MountSpec::new(expanded, mode)?)
}

impl PolicyArgs {
    fn to_policy(&self) -> Result<SandboxPolicy> {
        let mut mounts = Vec::new();
        for p in &self.ro {
            mounts.push(parse_flag_mount(p, MountMode::Ro)?);
        }
        for p in &self.cow {
            mounts.push(parse_flag_mount(p, MountMode::Cow)?);
        }
        for p in &self.rw {
            mounts.push(parse_flag_mount(p, MountMode::Rw)?.with_guards(!self.no_write_guards));
        }
        let gpu = if self.no_gpu {
            false
        } else if self.gpu {
            true
        } else {
            unbox_compositor::gpu_available()
        };
        let mut allow_type_file_dirs = Vec::new();
        for p in &self.allow_type_file {
            let expanded = unbox_core::config::expand_tilde(p)?;
            unbox_core::config::validate_mount_path(&expanded)?;
            allow_type_file_dirs.push(expanded);
        }
        Ok(SandboxPolicy {
            mounts,
            net: self.net,
            gpu,
            xwayland: self.xwayland,
            allow_32bit: self.allow_32bit,
            allow_type_file_dirs,
            max_procs: self.max_procs,
            tmp_size_mb: 2048,
            enabled: !self.no_sandbox,
        })
    }
}

#[derive(Subcommand)]
enum Command {
    /// Start a headless UnBox session.
    Start(PolicyArgs),

    /// Stop a running session and wipe ephemeral state.
    Stop {
        /// Optional session ID, prefix, or display name (searches all active sessions).
        session: Option<String>,

        /// Stop all running UnBox sessions across the host.
        #[arg(long, conflicts_with = "session")]
        all: bool,
    },

    /// Show session status.
    Status,

    /// Run a command inside the sandbox.
    Exec {
        /// Launch in background (for GUI apps).
        #[arg(long)]
        bg: bool,

        /// Timeout in milliseconds for foreground commands.
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,

        /// Wait up to N ms for a new window when using --bg.
        #[arg(long, default_value_t = 3_000)]
        wait_window_ms: u64,

        /// Shell command to execute inside the sandbox.
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// List open windows in the embedded compositor.
    Windows,

    /// Take a screenshot from the embedded compositor framebuffer.
    Shot {
        /// Optional output file path (defaults to <base>/shots/shot.png).
        #[arg(long, short)]
        out: Option<PathBuf>,

        /// Optional window id or title/app_id query.
        #[arg(long)]
        window: Option<String>,

        /// Optional coordinate grid spacing in pixels.
        #[arg(long, default_value_t = 0)]
        grid: u32,
    },

    /// List all running UnBox sessions across the host.
    Sessions {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Watch running UnBox sessions live in a native GUI window with kinetic overlays.
    #[command(visible_alias = "live")]
    Watch {
        /// List all active sessions across the host and exit.
        #[arg(long, short)]
        list: bool,

        /// Output machine-readable JSON (with --list).
        #[arg(long)]
        json: bool,

        /// Attach to a specific session by index (1-9), session ID prefix, name, or base path.
        #[arg(long, short)]
        session: Option<String>,

        /// Target live stream frame rate (1-60).
        #[arg(long, default_value_t = 30)]
        fps: u32,

        /// Start with kinetic Skydive follow-cam enabled (toggle with 'f').
        #[arg(long)]
        follow: bool,

        /// Start with the HUD and action ticker hidden (toggle with 'o').
        #[arg(long)]
        no_hud: bool,

        /// Start with cursor trails and click ripples hidden (toggle with 'c').
        #[arg(long)]
        no_trails: bool,

        /// Open the interactive session picker on startup (toggle with 'l').
        #[arg(long)]
        picker: bool,
    },

    /// Run kernel and renderer readiness checks (zero external binaries required).
    Doctor,

    /// Start the stdio MCP JSON-RPC 2.0 server with the given fixed security policy.
    Mcp {
        #[command(flatten)]
        policy: PolicyArgs,

        /// Cap inline MCP image blocks to at most N bytes via a compact WebP preview with progressive JPEG fallback (full capture still saved at meta.path).
        #[arg(long, value_name = "BYTES", conflicts_with = "no_inline_images")]
        max_inline_bytes: Option<usize>,

        /// Never attach inline base64 image blocks to MCP tool responses (always save to meta.path and return JSON metadata only).
        #[arg(long, conflicts_with = "max_inline_bytes")]
        no_inline_images: bool,
    },

    #[command(hide = true, name = "internal-daemon")]
    InternalDaemon,

    #[command(hide = true, name = "internal-sandbox")]
    InternalSandbox,

    #[command(hide = true, name = "internal-probe-userns")]
    InternalProbeUserns,

    #[command(hide = true, name = "internal-prompt")]
    InternalPrompt,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let explicit_base = cli.base.clone();
    let base = cli.base.unwrap_or_else(session::default_base);

    match cli.command {
        Command::Start(args) => {
            let policy = args.to_policy()?;
            let state = session::start(&base, args.res, policy)?;
            println!("{}", serde_json::to_string_pretty(&state)?);
        }
        Command::Stop {
            session: selector,
            all,
        } => {
            if all {
                let extra = explicit_base.into_iter().collect::<Vec<_>>();
                let live = session::discover_sessions(&extra);
                let mut stopped_ids = Vec::new();
                let mut errors = Vec::new();
                for reg in live {
                    match session::stop(&reg.state.paths.base) {
                        Ok(true) => stopped_ids.push(reg.state.session_id),
                        Ok(false) => {}
                        Err(e) => errors.push(format!("{}: {e}", reg.state.session_id)),
                    }
                }
                println!(
                    "{}",
                    serde_json::json!({
                        "stopped": stopped_ids.len(),
                        "sessions": stopped_ids,
                        "errors": errors,
                    })
                );
                if !errors.is_empty() {
                    bail!(
                        "failed to stop {} session(s): {}",
                        errors.len(),
                        errors.join("; ")
                    );
                }
            } else if let Some(sel) = selector {
                let extra = explicit_base.into_iter().collect::<Vec<_>>();
                let live = session::discover_sessions(&extra);
                if let Some(idx) = watch::select_session_unique(&live, &sel)? {
                    let target = &live[idx].state;
                    let stopped = session::stop(&target.paths.base)?;
                    println!(
                        "{}",
                        serde_json::json!({
                            "stopped": stopped,
                            "session_id": target.session_id,
                            "base": target.paths.base.display().to_string(),
                        })
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::json!({
                            "stopped": false,
                            "session": sel,
                        })
                    );
                }
            } else {
                let stopped = session::stop(&base)?;
                println!("{}", serde_json::json!({"stopped": stopped}));
            }
        }
        Command::Status => match session::load(&base)? {
            Some(state) if session::is_alive(&state) => {
                let resp = session::send(&base, &DaemonRequest::Status)?;
                print_response(resp)?;
            }
            _ => println!("{}", serde_json::json!({"running": false})),
        },
        Command::Exec {
            bg,
            timeout_ms,
            wait_window_ms,
            command,
        } => {
            let cmd_str = command.join(" ");
            let resp = session::send(
                &base,
                &DaemonRequest::Exec {
                    command: cmd_str,
                    background: bg,
                    timeout_ms,
                    cwd: None,
                    wait_window_ms: if bg { wait_window_ms } else { 0 },
                    maximize: false,
                    after: unbox_core::AfterAction::None,
                    grid: 0,
                },
            )?;
            print_response(resp)?;
        }
        Command::Windows => {
            let resp = session::send(
                &base,
                &DaemonRequest::WindowAction {
                    action: WindowOp::List,
                    window_id: None,
                    query: None,
                    x: None,
                    y: None,
                    width: None,
                    height: None,
                },
            )?;
            print_response(resp)?;
        }
        Command::Shot { out, window, grid } => {
            let (window_id, window_query) = match window {
                Some(w) => match w.trim().parse::<u64>() {
                    Ok(id) => (Some(id), None),
                    Err(_) => (None, Some(w)),
                },
                None => (None, None),
            };
            let save_path = out
                .map(|p| p.display().to_string())
                .or_else(|| Some("shot.png".into()));
            let resp = session::send(
                &base,
                &DaemonRequest::Screenshot {
                    window_id,
                    window_query,
                    region: None,
                    regions: Vec::new(),
                    format: ImageFormat::Png,
                    quality: 90,
                    scale: 1.0,
                    grid,
                    mark: None,
                    save_path,
                    sample: Vec::new(),
                    find_color: None,
                    no_image: false,
                    if_changed: false,
                    cursor: true,
                },
            )?;
            match resp {
                DaemonResponse::Image { meta, .. } => {
                    println!("{}", serde_json::to_string_pretty(&meta)?);
                }
                other => print_response(other)?,
            }
        }
        Command::Sessions { json } => {
            watch::list_sessions(explicit_base.as_deref(), json)?;
        }
        Command::Watch {
            list,
            json,
            session: session_selector,
            fps,
            follow,
            no_hud,
            no_trails,
            picker,
        } => {
            watch::run_watch(WatchOptions {
                extra_base: explicit_base,
                list,
                json,
                session_selector,
                fps: fps.clamp(1, 60),
                follow,
                hud: !no_hud,
                trails: !no_trails,
                picker,
            })?;
        }
        Command::Doctor => run_doctor()?,
        Command::Mcp {
            policy: args,
            max_inline_bytes,
            no_inline_images,
        } => {
            let policy = args.to_policy()?;
            let inline_images = if no_inline_images {
                InlineImagePolicy::Disabled
            } else if let Some(limit) = max_inline_bytes {
                if limit == 0 {
                    bail!(
                        "--max-inline-bytes must be greater than 0 (use --no-inline-images to disable inline images)"
                    );
                }
                InlineImagePolicy::MaxBytes(limit)
            } else {
                InlineImagePolicy::Unlimited
            };
            let mut server = Server::with_inline_images(base, args.res, policy, inline_images);
            server.run_stdio()?;
        }
        Command::InternalDaemon => {
            let raw =
                std::env::var(session::ENV_DAEMON_CONFIG).context("missing UNBOX_DAEMON_CONFIG")?;
            let config: DaemonConfig = serde_json::from_str(&raw)?;
            daemon::run(config)?;
        }
        Command::InternalSandbox => {
            let raw = std::env::var(ENV_SPEC).context("missing UNBOX_SANDBOX_SPEC")?;
            let spec: LaunchSpec = serde_json::from_str(&raw)?;
            let code = ns::run_internal(spec)?;
            std::process::exit(code);
        }
        Command::InternalProbeUserns => {
            if ns::run_userns_probe() {
                std::process::exit(0);
            } else {
                std::process::exit(1);
            }
        }
        Command::InternalPrompt => {
            let raw = std::env::var(ENV_PROMPT_SPEC).context("missing UNBOX_PROMPT_SPEC")?;
            let spec: AccessPromptSpec = serde_json::from_str(&raw)?;
            let result = prompt::run_prompt(spec)?;
            println!("{}", serde_json::to_string(&result)?);
        }
    }
    Ok(())
}

fn print_response(resp: DaemonResponse) -> Result<()> {
    match resp {
        DaemonResponse::Ok { data } | DaemonResponse::Batch { data, .. } => {
            println!("{}", serde_json::to_string_pretty(&data)?);
            Ok(())
        }
        DaemonResponse::Image { meta, .. } => {
            println!("{}", serde_json::to_string_pretty(&meta)?);
            Ok(())
        }
        DaemonResponse::Err { code, message, .. } => bail!("{code}: {message}"),
    }
}

fn run_doctor() -> Result<()> {
    let mut failures = 0;

    println!(
        "UnBox {} doctor (zero external runtime binaries required)",
        env!("CARGO_PKG_VERSION")
    );

    if ns::probe_userns() {
        println!("ok   user namespaces: unprivileged user+mount namespaces work");
    } else {
        println!("FAIL user namespaces: unshare(CLONE_NEWUSER) failed");
        failures += 1;
    }

    let ll = landlock_policy::probe_support();
    println!("ok   landlock LSM: {ll}");

    match seccomp::filter_bytes(false) {
        Ok(b) => println!("ok   seccomp (x86_64): {} bytes", b.len()),
        Err(e) => {
            println!("FAIL seccomp (x86_64): {e}");
            failures += 1;
        }
    }
    match seccomp::filter_bytes(true) {
        Ok(b) => println!("ok   seccomp (x86_64+i386): {} bytes", b.len()),
        Err(e) => {
            println!("FAIL seccomp (i386): {e}");
            failures += 1;
        }
    }

    match unbox_compositor::probe_renderer() {
        Ok(()) => println!("ok   embedded compositor (CPU): Smithay PixmanRenderer ready"),
        Err(e) => {
            println!("FAIL embedded compositor (CPU): {e}");
            failures += 1;
        }
    }

    if unbox_compositor::gpu_available() {
        match unbox_compositor::probe_gles_renderer() {
            Ok(node) => println!(
                "ok   embedded compositor (GPU): Smithay GlesRenderer + dmabuf ready ({})",
                node.map(|p| p.display().to_string())
                    .unwrap_or_else(|| "/dev/dri".into())
            ),
            Err(e) => println!("info embedded compositor (GPU): {e} (will fall back to Pixman)"),
        }
    } else {
        println!("info gpu: no usable /dev/dri node (will use Pixman CPU fallback)");
    }

    if let Some(path) = find_in_path("Xwayland") {
        println!(
            "ok   xwayland (optional): {} (enable with --xwayland)",
            path.display()
        );
    } else {
        println!("info xwayland (optional): Xwayland not found on PATH (--xwayland unavailable)");
    }

    if failures > 0 {
        bail!("{failures} doctor check(s) failed");
    }
    Ok(())
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(binary);
        if cand.is_file()
            && cand
                .metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
        {
            return Some(cand);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_flag_mount_rejects_conflicting_mode_suffixes() {
        assert!(parse_flag_mount("/tmp/data:rw", MountMode::Ro).is_err());
        assert!(parse_flag_mount("/tmp/data:RW", MountMode::Ro).is_err());
        assert!(parse_flag_mount("/tmp/data:write", MountMode::Cow).is_err());
        assert!(parse_flag_mount("/tmp/data:ro", MountMode::Rw).is_err());
        assert!(parse_flag_mount("/tmp/data:overlay", MountMode::Ro).is_err());

        let ro = parse_flag_mount("/tmp/data", MountMode::Ro).unwrap();
        assert_eq!(ro.mode, MountMode::Ro);
        assert_eq!(ro.source, PathBuf::from("/tmp/data"));

        let ro_same = parse_flag_mount("/tmp/data:ro", MountMode::Ro).unwrap();
        assert_eq!(ro_same.mode, MountMode::Ro);
        assert_eq!(ro_same.source, PathBuf::from("/tmp/data"));

        let colon_path = parse_flag_mount("/tmp/dir:2026", MountMode::Ro).unwrap();
        assert_eq!(colon_path.mode, MountMode::Ro);
        assert_eq!(colon_path.source, PathBuf::from("/tmp/dir:2026"));
    }
}
