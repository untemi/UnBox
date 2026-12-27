# UnBox 2.0

UnBox is a single-binary headless Wayland desktop and Linux kernel sandbox for
AI agents, exposed over CLI and MCP. It embeds a Rust Wayland compositor
(Smithay with optional headless GLES/dmabuf and Pixman CPU fallback) and a
built-in Linux kernel sandbox so agents can run arbitrary Linux shell and GUI
workloads safely.

Zero external runtime binaries are required. (See
[Release Notes](docs/RELEASE.md) for the v1 external-binary stack replaced in
2.0.)

## Highlights

- **Single binary (`unbox`)**: self-contained compositor, sandbox, capture,
  input injection, clipboard, and MCP server with no external runtime helpers.
- **Embedded headless Wayland compositor (`unbox-compositor`)**: powered by
  Smithay with automatic headless hardware GLES + `zwp_linux_dmabuf_v1`
  rendering (falling back cleanly to Pixman CPU rendering when no `/dev/dri`
  node is available or `--no-gpu` is passed). Direct in-memory framebuffer
  capture, pure-Rust PNG/JPEG encoding, coordinate grids, crosshair marks,
  direct pointer and keyboard delivery, exact PID tracking (`SO_PEERCRED`), and
  in-process clipboard.
- **Defense-in-depth kernel sandbox (`unbox-sandbox`)**: built directly on Linux
  namespaces (user, mount, PID, IPC, UTS, and network disabled by default),
  `pivot_root` with read-only host `/`, invisible host `$HOME`, Landlock LSM
  filesystem allowlist, cBPF seccomp filter (kills non-native ABIs and x32,
  blocks `ptrace`, `mount`, `unshare`, `setns`, `io_uring`, `bpf`, `TIOCSTI`),
  `RLIMIT_NPROC`, `RLIMIT_CORE=0`, and `PR_SET_PDEATHSIG(SIGKILL)`.
- **Safe for careless models**: security policy is declared once by the host
  user (`--ro`, `--cow`, `--rw`, `--net`, `--gpu`). The MCP server has no tool
  to widen host access. Copy-on-write overlays (`--cow`) let a model edit or
  delete freely without touching host files, and `--rw` mounts protect common
  VCS, environment, and editor config paths (`.git/hooks`, `.git/config`,
  `.envrc`, `.vscode`, and `.idea`) read-only by default.
- **10-tool MCP server (`unbox mcp`)**: `session`, `exec`, `windows`,
  `screenshot`, `click`, `type`, `wait`, `clipboard`, `files`, `batch`.
- **Live preview (`unbox watch` / `unbox live`)**: automatically
  discovers all running CLI and MCP sessions across custom `--base` /
  `UNBOX_BASE` paths via a user-private session registry, streams zero-copy
  shared-memory frames and agent action events over `ctl.sock` without blocking
  RPCs, and renders them in a GPU-accelerated `egui` (`eframe` + `wgpu`) desktop
  window with vector kinetic cursor comet trails, click ripples, drag vectors, a
  toggleable spring-damped follow-cam ("Skydive mode"), and a resizable,
  scrollable live action ticker.
- **Native and packaged app compatibility**: runs standard Linux binaries and
  GUI apps directly inside UnBox's kernel sandbox. Installed packaged runtimes
  such as Flatpak are mounted directly without nested sandboxes while still
  enforcing UnBox's immutable security policy. For X11-only GUI, CEF, Electron,
  or Flatpak apps, opt-in `--xwayland` (or MCP `session {action: "start", xwayland: true}`)
  spawns an isolated headless Xwayland + `X11Wm` instance inside UnBox's
  compositor (requires `Xwayland` on the host; never exposes host X11).

## Build and install

Build dependencies on Linux: Rust toolchain, `libpixman-1`, and `libxkbcommon`.

```sh
cargo build --release --workspace --locked
cargo install --path crates/unbox --locked --force
unbox doctor
```

## Quick start

```sh
# Start an isolated session with a copy-on-write view of a project
unbox start --res 1280x720 --cow ~/project

# Run a shell command or launch a GUI app inside the sandbox
unbox exec "ls -la ~"
unbox exec --bg <gui-app>

# Inspect windows and capture a screenshot with a 100px grid
unbox windows
unbox shot --grid 100 --out /tmp/shot.png

# List all active sessions across the host and watch an agent live in the GUI window
unbox sessions
unbox watch --follow

# Stop the session and wipe ephemeral state
unbox stop
```

## MCP configuration

Configure your MCP client to launch `unbox mcp` with the exact policy you want
to grant for that agent:

```json
{
  "command": "unbox",
  "args": ["mcp", "--res", "1280x720", "--cow", "/path/to/project"]
}
```

## Documentation

- [Architecture](docs/ARCHITECTURE.md)
- [MCP Contract](docs/MCP.md)
- [Safety Model](docs/SAFETY.md)
- [Release Notes](docs/RELEASE.md)
