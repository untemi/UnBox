# Safety model

UnBox 2.0 is designed so that even a careless, hallucinating, or prompt-injected
model cannot damage the host system or read private host data.

## Defense-in-depth layers

1. **Linux namespaces (built-in, zero `bwrap`)**:
   - **User namespace (`CLONE_NEWUSER`)**: unprivileged UID/GID mapping, all
     capabilities dropped via `drop_all_caps`.
   - **Mount namespace (`CLONE_NEWNS`) + `pivot_root`**: host `/` is mounted
     read-only; host `$HOME` is completely invisible and replaced by an
     ephemeral session scratch directory; `/mnt`, `/media`, `/root`, `/srv`,
     `/boot`, `/var/log`, and `/var/tmp` are hidden.
   - **PID namespace (`CLONE_NEWPID`)**: fresh `/proc`; host processes cannot be
     seen or signaled. Killing PID 1 atomically kills every descendant in the
     namespace.
   - **Network namespace (`CLONE_NEWNET`)**: isolated loopback-only by default.
     Outbound network requires explicit `--net` from the host user.
   - **IPC & UTS namespaces**: isolated SysV IPC and hostname (`unbox`).
2. **Landlock LSM**:
   - Enforces a kernel-level read-only / read-write allowlist across the
     sandboxed filesystem as a second independent boundary on top of mount
     namespaces.
3. **Seccomp-BPF**:
   - Hand-built cBPF filter (`crates/unbox-sandbox/src/seccomp.rs`) kills
     non-native ABIs and x32 syscalls (`SECCOMP_RET_KILL_PROCESS`) and returns
     `EPERM` for `ptrace`, `mount`, `umount2`, `pivot_root`, `unshare`, `setns`,
     `open_tree`, `move_mount`, `fsopen`/`fsconfig`/`fsmount`/`fspick`,
     `mount_setattr`, `io_uring_*`, `bpf`, `kexec_*`, `userfaultfd`,
     `process_vm_readv`/`writev`, and `ioctl(TIOCSTI)`.
4. **Resource limits and cleanup**:
   - `RLIMIT_CORE = 0`, `RLIMIT_NPROC = 512` (configurable via `--max-procs`),
     and `PR_SET_PDEATHSIG(SIGKILL)` prevent fork bombs and orphan processes.
5. **Host-side compositor isolation**:
   - The embedded Wayland compositor runs on the host; its control socket
     (`ctl.sock`, mode `0600`) is never mounted into the sandbox.
   - Only `wayland-0` is exposed via a single-file bind mount so sandbox apps
     cannot replace the socket or reach host desktop windows or clipboard.
   - When optional `--xwayland` (or MCP `session {action: "start", xwayland: true}`)
     is enabled, Xwayland runs rootless with abstract sockets disabled
     (`open_abstract_socket = false`) and connects exclusively to UnBox's
     embedded headless Wayland compositor. Only that single isolated
     `/tmp/.X11-unix/X<N>` socket file is bind-mounted into the sandbox's
     private `/tmp`; host X11 displays and sockets are never exposed.
6. **Declarative human-only policy & interactive host approval**:
   - Host paths are only exposed when the human passes `--ro`, `--cow`, or
     `--rw` at launch, or explicitly approves a runtime
     `session {action: "request_access"}` prompt on the host desktop.
   - `--cow` uses kernel overlayfs so writes never touch host files (when
     multiple commands run concurrently in the same session, fallback
     per-launch `upper`/`work` directories keep writes ephemeral inside the
     session work directory while leaving the host strictly untouched).
   - `--rw` mounts protect common VCS, environment, and editor config paths
     (`.git/hooks`, `.git/config`, `.envrc`, `.vscode`, and `.idea`) read-only
     by default (write guards), and runtime requests can never disable write
     guards or disable the sandbox.
   - Mounting `/` or entire `$HOME` is rejected. Runtime requests also
     hard-block sensitive credential/system paths (including symlink targets
     resolving to `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `~/.docker`,
     `~/.config/gcloud`, `~/.config/gh`, `~/.password-store`,
     `~/.local/share/keyrings`, `~/.netrc`, `/etc/shadow`, `/etc/sudoers`,
     `/proc`, `/sys`, `/dev`, and UnBox's own session directory) before any
     popup is shown.
   - The approval overlay (`unbox internal-prompt`) runs strictly on the host's
     real Wayland/X11 display (outside UnBox's headless compositor so sandboxed
     apps and MCP input tools cannot see or click it), uses Wayland
     `zwlr_layer_shell_v1` `Layer::Overlay` with exclusive keyboard focus when
     supported so it renders above fullscreen applications (falling back to a
     `winit` always-on-top window otherwise), enforces a 500ms arming cooldown
     before `Allow` activates, quarantines the agent's stated reason as
     untrusted text, allows one-click `Safe COW` downgrade on `rw` requests,
     binds responses with a 128-bit random nonce, rate-limits retries after
     denial, and fails closed (auto-deny) on timeout, window close, or error.
   - `type {text_file: "..."}` allows typing credentials or secrets from a host
     file directly into the focused sandbox window without exposing the file's
     contents to the agent (always sent via keystrokes, never clipboard, and
     redacted from MCP responses, errors, and watch events). It enforces the
     same sensitive-path blocklist and 4096-byte regular-file cap; files inside
     `/sandbox/in` or human-declared `--allow-type-file <DIR>` directories are
     preapproved, while any other regular host file requires explicit approval
     via the host-side `unbox internal-prompt` overlay.
   - Flatpak manifest permissions and `flatpak run` permission-widening flags
     (`--filesystem`, `--share`, `--device`, `--socket`) are ignored; UnBox's
     human-approved `SandboxPolicy`, Landlock allowlist, and seccomp filter
     always govern access (while `[Context] persistent=...` relative paths map
     only within the sandboxed `$HOME` to `$HOME/.var/app/<app-id>/<rel>` when
     that app data directory is already present, rejecting absolute paths and
     `..` traversal).

## Unsafe code policy

Every crate in the workspace sets `#![forbid(unsafe_code)]` except
`crates/unbox-sys`, which wraps only the small set of Linux syscalls lacking
safe wrappers in `rustix`/`nix`.

## Residual risks

- Host `/etc` and `/usr` are mounted read-only so normal Linux binaries and
  libraries work; secrets stored in world-readable paths under `/etc` remain
  readable inside the sandbox.
- GPU passthrough (`/dev/dri` + headless GLES/dmabuf) is enabled by default
  when a usable render node is present without GPU VRAM isolation; pass
  `--no-gpu` to restrict a session to CPU-only Pixman rendering.
- Enabling `--net` allows sandboxed processes to reach the network.
- If the agent harness also gives the model an unsandboxed host shell as the
  same user, no MCP-level sandbox can restrict that separate host shell.
