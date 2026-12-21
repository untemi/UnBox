# Architecture

UnBox 2.0 compiles into a single self-contained binary (`unbox`) built from six
workspace crates with a strict acyclic dependency tree.

```text
unbox (binary)
  ├── unbox-mcp
  │     ├── unbox-compositor
  │     ├── unbox-sandbox
  │     └── unbox-core
  ├── unbox-compositor
  │     ├── unbox-sandbox
  │     └── unbox-core
  ├── unbox-sandbox
  │     ├── unbox-sys
  │     └── unbox-core
  └── unbox-core
```

Every first-party crate enforces `#![forbid(unsafe_code)]` except `unbox-sys`,
which contains minimal audited wrappers for Linux syscalls (`pivot_root`,
`set_pdeathsig`, `set_no_new_privs`, `seccomp_load`, `drop_all_caps`,
`fork_single_threaded`, `waitpid`) and optional headless EGL/GLES initialization
(`create_headless_gles_renderer`).

## Runtime topology

Unlike v1 (which ran Sway inside bubblewrap and exposed Sway IPC inside the
sandbox), UnBox 2.0 separates the trusted host compositor from untrusted
sandboxed applications:

```text
Host
 ├── unbox internal-daemon (embedded Smithay + Pixman Wayland compositor)
 │    ├── <work>/ctl.sock      (0600, host-only JSON-line RPC, NEVER mounted in sandbox)
 │    └── <work>/wayland-0     (0600, single-file bind-mounted into sandbox)
 │
 └── unbox internal-sandbox (per-launch isolated Linux namespace)
      ├── User + Mount + PID + IPC + UTS (+ Net when --net is off) namespaces
      ├── pivot_root into clean tmpfs root (host / RO, host $HOME hidden)
      ├── /run/user/<uid>/wayland-0 -> host compositor Wayland socket
      ├── /sandbox/in (RO) and /sandbox/out (RW)
      ├── Declarative --ro / --cow (overlayfs) / --rw (+ write guards)
      ├── Landlock LSM + cBPF seccomp + RLIMITs + drop_all_caps
      └── PID 1 runs user command / GUI app
```

## Embedded compositor (`unbox-compositor`)

- **Protocols**: `wl_compositor`, `wl_shm`, `zwp_linux_dmabuf_v1` (with v4
  default feedback when GPU is active), `xdg_shell`,
  `zxdg_decoration_manager_v1` (server-side decorations), `wl_seat` (pointer +
  XKB keyboard), `wl_data_device_manager` (in-process clipboard), `wl_output`,
  `wp_viewporter`.
- **Rendering & capture**: uses headless Smithay `GlesRenderer` (via
  `EGL_EXT_platform_device`) when a usable `/dev/dri` GPU is present (enabled by
  default, disable with `--no-gpu`), and automatically falls back to
  `PixmanRenderer` on CPU-only hosts. Renders either the full `Space<Window>`
  or an individual window's surface tree directly into an offscreen RGBA buffer.
  `capture.rs` crops, scales, draws optional coordinate grids and crosshair
  marks with a built-in bitmap font, and encodes PNG/JPEG using pure-Rust
  `image`.
- **Input & windows**: Pointer and keyboard events go directly into Smithay's
  `Seat`. Window metadata uses exact client PIDs from `SO_PEERCRED`.
- **Event loop & capture fast paths**: The daemon uses `rustix::event::poll`
  over its control socket, Wayland listener, and display fd, keeps RPC sockets
  alive across calls, executes `batch` sequences natively in-process, caches
  offscreen render targets behind a commit-dirty frame generation counter, and
  uses fast PNG / single-pass RGBA-to-RGB JPEG encoding with edge-narrowing
  framebuffer diffs.
- **No external binaries**: replaces `sway`, `grim`, `convert`, `import`,
  `xdotool`, `wl-copy`, `wl-paste`, and `xkbcli`.

## Built-in sandbox (`unbox-sandbox`)

- Replaces `bwrap` completely using `nix::sched::unshare`, `rustix::mount`,
  `landlock`, and `unbox-sys`.
- Each launch forks once after `unshare(CLONE_NEWPID)` so the sandboxed process
  becomes PID 1 inside its own PID namespace with a fresh `/proc`.
- When a session stops (or the daemon dies), `PR_SET_PDEATHSIG(SIGKILL)` kills
  PID 1 and the kernel atomically terminates every descendant process in that
  namespace.

### Optional packaged-runtime support

- For installed Flatpak applications (`flatpak run <app-id>`, `<app-id>`, or
  an app's `command=` binary when absent from host `PATH`), `flatpak.rs`
  replaces the host root mirror with the Flatpak runtime (`/usr`), app (`/app`),
  declared runtime/app extensions (GL, Vulkan, codecs, locales, themes),
  synthetic `/etc`, private `/var`, and read-only `/run/host/{fonts,share/icons}`
  directly before `pivot_root`, avoiding nested `bwrap` while keeping every
  UnBox sandbox layer active.
