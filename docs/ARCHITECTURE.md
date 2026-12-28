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
      ├── /sandbox/in (RO) and /sandbox/out (RW, persisted under <base>/out)
      ├── Declarative --ro / --cow (overlayfs) / --rw (+ write guards)
      ├── Landlock LSM + cBPF seccomp + RLIMITs + drop_all_caps
      └── PID 1 runs user command / GUI app
```

## Embedded compositor (`unbox-compositor`)

- **Protocols**: `wl_compositor`, `wl_shm`, `zwp_linux_dmabuf_v1` (with v4
  default feedback when GPU is active), `xdg_shell`,
  `zxdg_decoration_manager_v1` (server-side decorations), `wl_seat` (pointer +
  XKB keyboard), `zwp_relative_pointer_manager_v1`,
  `zwp_pointer_constraints_v1` (locked and confined pointer surfaces),
  `zwp_virtual_keyboard_manager_v1`, `xwayland_shell_v1` + optional `XWayland`
  and `X11Wm` (when `--xwayland` or MCP `xwayland: true` is enabled),
  `wl_data_device_manager` (in-process clipboard bridged with X11 clipboard),
  `wl_output`, `wp_viewporter`.
- **Rendering & capture**: uses headless Smithay `GlesRenderer` (via
  `EGL_EXT_platform_device`) when a usable `/dev/dri` GPU is present (enabled by
  default, disable with `--no-gpu`), and automatically falls back to
  `PixmanRenderer` on CPU-only hosts. Renders either the full `Space<Window>`
  or an individual window's surface tree directly into an offscreen RGBA buffer.
  `capture.rs` crops, scales, draws optional coordinate grids and crosshair
  marks with a built-in bitmap font, and encodes PNG/JPEG using pure-Rust
  `image`.
- **Input & windows**: Pointer and keyboard events go directly into Smithay's
  `Seat` (supporting both `compat` and low-latency `fast` pacing profiles, plus
  optional fused `after` crop/full/thumbnail capture). Window metadata uses
  exact client PIDs from `SO_PEERCRED` and exposes live `PopupManager` popup
  bounds alongside toplevel windows.
- **Event loop & capture fast paths**: The daemon uses `rustix::event::poll`
  over its control socket, Wayland listener, and display fd, keeps RPC sockets
  alive across calls (retrying only pre-delivery stale socket resets, never
  read timeouts), executes parameterized `batch` sequences natively in-process
  (bypassing encode on intermediate unsaved screenshots and `no_image` probes),
  caches offscreen render targets behind a commit-dirty frame generation
  counter and full screenshot cache key, and uses fast PNG / single-pass
  RGBA-to-RGB JPEG encoding with edge-narrowing framebuffer diffs.
- **Live preview streaming and session registry**: `session.rs` maintains a
  user-private (`0700`) session registry under `$XDG_RUNTIME_DIR/unbox-sessions`
  (falling back to `/tmp/unbox-sessions-<uid>`) updated on start/stop with live
  PID pruning so `unbox watch` / `unbox live` and `unbox sessions` discover
  every running session across custom `--base` / `UNBOX_BASE` directories.
  Each live `unbox mcp` process also acquires a non-blocking `flock` lease
  (`mcp-owner.lock`) on its preferred base directory (`McpLease`); concurrent
  MCP servers pointing at the same base automatically isolate under
  `<base>/agents/mcp-<pid>` so parallel agents never hijack or stop each
  other's sessions, while every isolated session still appears in `unbox watch`
  and `unbox sessions`.
  `watch.rs` upgrades `DaemonRequest::Subscribe` connections on `ctl.sock` into
  non-blocking observers that receive delta-gated frames (zero render or work
  while idle) and real-time `AgentEvent` telemetry without blocking or starving
  MCP/CLI RPCs. Local watchers opt into double-buffered host-only shared-memory
  streaming (`watch-fb-*.shm` mapped atomically via `unbox-sys::ShmWriter` /
  `ShmReader`, bypassing JPEG/base64 encode and decode completely, with JPEG
  fallback for non-SHM subscribers), skip full-frame diff scans unless Skydive
  follow-cam is active, and automatically drop/unlink the SHM ring and scratch
  buffers when the last watcher disconnects. The live viewer
  (`crates/unbox/src/watch/`) opens a GPU-accelerated `egui` (`eframe` + `wgpu`
  on Wayland/X11) native Linux desktop window driven by a dedicated background
  I/O thread (`unbox-watch-io`) communicating over a bounded, drop-oldest shared
  mailbox (`WatchMailbox`: single-slot latest-frame overwrite with 2 recycled
  RGBA buffers, capped event queue, and coalesced repaint notifications) so
  session discovery and stream connects never block the UI and Wayland
  occluded/DPMS-off throttling can never queue unbounded frames. When the UI
  stops rendering or is occluded, `unbox-watch-io` automatically sends
  `WatchControl { paused: Some(true) }` to halt daemon readback and resumes
  immediately on the next UI frame. The viewer uploads SHM RGBA frames directly
  to a GPU texture with vector kinetic overlays (`egui::Painter`), clickable
  session tabs/picker, a resizable scrollable action ticker, and the toggleable
  spring follow-cam ("Skydive mode").
- **Human-approved runtime access overlay**: `access.rs` validates runtime
  `session {action: "request_access"}` proposals against hard-blocked
  credential/system paths and canonicalizes symlinks before spawning
  `unbox internal-prompt` (`crates/unbox/src/prompt.rs`) directly on the host
  desktop (using Wayland `zwlr_layer_shell_v1` `Layer::Overlay` with
  `KeyboardInteractivity::Exclusive` so the approval card renders centered
  above fullscreen applications, falling back to a `winit` always-on-top window
  on X11 or compositors without layer-shell; 500ms arming cooldown, optional
  one-click `Safe COW` downgrade, 128-bit nonce verification, 60s auto-deny).
  Approved capabilities update the daemon's `SandboxPolicy` and take effect on
  the next `exec` launch without restarting the compositor.
- **No external binaries required by default**: replaces `sway`, `grim`,
  `convert`, `import`, `xdotool`, `wl-copy`, `wl-paste`, and `xkbcli`. When
  `--xwayland` (or MCP `session {action: "start", xwayland: true}`) is
  explicitly enabled for X11-only applications, UnBox spawns the host's
  `Xwayland` binary rootless with abstract sockets disabled, manages its windows
  via Smithay's `X11Wm`, single-file bind-mounts only `/tmp/.X11-unix/X<N>` into
  the sandbox's private `/tmp`, and sets `DISPLAY=:<N>`, `GDK_BACKEND=wayland,x11`,
  and `QT_QPA_PLATFORM=wayland;xcb`.

## Built-in sandbox (`unbox-sandbox`)

- Replaces `bwrap` completely using `nix::sched::unshare`, `rustix::mount`,
  `landlock`, and `unbox-sys`.
- Each launch forks once after `unshare(CLONE_NEWPID)` so the sandboxed process
  becomes PID 1 inside its own PID namespace with a fresh `/proc`.
- For `--cow` mounts, launches share the session's `upper`/`work` directories
  sequentially and transparently fall back to per-launch `upper`/`work`
  directories on overlayfs `EBUSY` when another background process holds the
  mount active, cleaning up per-launch directories when the child exits.
- When a session stops (or the daemon dies), `PR_SET_PDEATHSIG(SIGKILL)` kills
  PID 1 and the kernel atomically terminates every descendant process in that
  namespace.

### Optional packaged-runtime support

- For installed Flatpak applications (`flatpak run <app-id>`, `<app-id>`, or
  an app's `command=` binary when absent from host `PATH`), `flatpak.rs`
  replaces the host root mirror with the Flatpak runtime (`/usr`), app (`/app`),
  declared runtime/app extensions (GL, Vulkan, codecs, locales, themes),
  synthetic `/etc`, private `/var`, and read-only `/run/host/{fonts,share/icons}`
  directly before `pivot_root`, sets standard `FLATPAK_ID` and per-app
  `$HOME/.var/app/<app-id>` XDG environment paths (including `[Context] persistent=...`
  relative path symlinks when that per-app directory is present), and avoids nested
  `bwrap` while keeping every UnBox sandbox layer active.
