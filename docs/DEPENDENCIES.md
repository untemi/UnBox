# Dependencies

## Policy

- Add packages with `cargo add -p <crate> <package>`.
- Refresh with `cargo update`.
- Do not hand-edit dependency versions.
- Do not add a fixed MSRV. The workspace uses the installed stable toolchain.
- Keep the transitive tree small.
- Prefer a crate with a safe API and a clear maintainer.
- Avoid two crates that solve the same problem.
- Record why a dependency exists.

Cargo writes `Cargo.lock`. Treat it as generated state. `cargo update` refreshes it to the latest compatible versions.

## Current dependencies

| Crate | Used by | Why |
|---|---|---|
| `serde` | core, platform, mcp | Serialization and data types |
| `serde_json` | platform, mcp, binary | JSON for Sway IPC, state, and MCP |
| `thiserror` | core, platform | Typed errors |
| `clap` | binary | Command-line parsing |
| `anyhow` | binary | Top-level reporting |
| `rustix` | platform | Filesystem, mount, and process calls |
| `command-fds` | platform | Descriptor passing to bubblewrap |
| `nix` | platform | Safe `setns` and `unshare` wrappers |
| `libc` | unbox-sys only | Raw syscall and ioctl numbers |
| `unbox-sys` | platform | `open_tree`, `move_mount`, `NS_GET_USERNS` |
| `gtk4`, `gtk4-layer-shell` | `unbox-approval` | Native approval dialog on the overlay layer |
| `base64` | `unbox-mcp` | Image content blocks for screenshots |
| `wayland-client` | platform | Sandbox pointer input |
| `wayland-protocols-wlr` | platform | Sandbox virtual pointer protocol |
| `glib` | `unbox-approval` | GTK main loop and timeouts |

`seccompiler` was evaluated and is not used. The filter is a small hand-built
cBPF program so every instruction and branch is visible and tested.

## Target dependencies

### `unbox-core`

- `serde`
- `thiserror`

No process spawning, no mounts, no Sway, Wayland, or MCP dependencies.

### `unbox-platform`

Now:

- `rustix` with `fs`, `process`, `mount`, and `thread` features
- `command-fds` for descriptor passing to bubblewrap
- `nix` with the `sched` feature for `setns` and `unshare`
- `serde` and `serde_json`
- `thiserror`
- `unbox-core`
- `unbox-sys`

Shipped adapters:

- `wayland-client`, `wayland-protocols-wlr`, `wayland-backend` for the virtual
  pointer
- `wayland-scanner` for the virtual-keyboard client, generated at compile time
- `sha2` for screenshot and click digests
- `atspi` and `zbus` for the Rust AT-SPI bridge, with a JSON-line socket client

`rustix` 1.1.6 has safe wrappers for:

- `mount`
- `mount_bind`
- `mount_bind_recursive`
- `mount_remount`
- `mount_change`
- `unmount`
- `flock`

It does **not** expose `open_tree`, `move_mount`, or `mount_setattr`. It also
marks `unshare` unsafe. `nix` provides safe `setns` and `unshare` wrappers for
single-threaded helper processes. The two descriptor syscalls and the namespace
ioctl live in `unbox-sys`.

### `unbox-mcp`

- `serde`
- `serde_json`
- `base64` for screenshot image blocks
- `sha2` for screenshot and click digests
- `unbox-core`, `unbox-platform`
- `tracing`

The MCP layer starts hand-rolled. `rmcp` is a candidate after the tool schema is frozen. It is not a default because it pulls an async runtime and a larger tree.

### `unbox`

- `clap`
- `anyhow`
- `toml` for the config file
- `tracing` and `tracing-subscriber` for logs

### `unbox-approval`

- `gtk4` and `gtk4-layer-shell` for the approval window
- `glib` for the main loop and timeout

This is a separate binary. The MCP server, CLI, and platform crates do not link
GTK. The dialog is deliberately isolated so the rest of the tree stays small.

### `unbox-sys`

- `libc`
- `open_tree` (syscall 428)
- `move_mount` (syscall 429)
- `ns_get_userns` (`NS_GET_USERNS` ioctl)
- `#![deny(unsafe_op_in_unsafe_fn)]`
- a unit test for the ioctl wrapper and argument validation

No other crate may use `unsafe`. Every function has a safety comment and
wraps a descriptor in `OwnedFd` immediately.

### Testing

- `assert_cmd`
- `predicates`
- `tempfile`
- `proptest` for path and policy properties
- `criterion` for benchmarks
- `cargo-fuzz` for parser targets

## Removed dependencies

- `fuser`
- `libfuse`
- `fusermount3`
- the `openat2` crate, because `rustix::fs::openat2` is enough
- `rmcp` until the schema is frozen
- `tokio` unless an adapter needs it and the async boundary is isolated

FUSE is not part of the plan. The live grant path uses kernel bind mounts.

## External tools

### Required

| Tool | Why | Replacement |
|---|---|---|
| `bwrap` | Namespaces, mounts, seccomp | None. Keep the binary |
| `sway` | Headless compositor | None in this project |
| `dbus-run-session` / `dbus-daemon` | Private bus | None |
| `at-spi2-core` services | Accessibility | None |
| `libxkbcommon` / `xkbcli` | Named keysym lookup for the Rust virtual keyboard | Embedded US keymap, static fallback |
| `gtk4`, `gtk4-layer-shell` | Approval dialog (`unbox-approval`) and overlay placement | None for the native dialog; zenity is the fallback |
| `grim` | Screenshots and regions | None in this release |
| `import` (ImageMagick) | X11 window screenshots | `grim` window region |
| `xdotool` | X11 keyboard input | Wayland virtual keyboard |
| `wl-copy`, `wl-paste` | Sandbox clipboard | None in this release |
| `atspi`, `zbus` | Rust AT-SPI bridge | None; in-process crate dependencies |
| `wayland-scanner` | Generates the virtual-keyboard client | Compile time |

### Replaced by Rust

| Tool | Replacement |
|---|---|
| `swaymsg` | Direct Sway IPC |
| `wtype` | Rust virtual keyboard |
| C `vptr` / `vkey` helpers | Rust virtual pointer and keyboard |
| `src/vptr.c`, `src/vkey.c` | `unbox-platform` input |
| `gcc`, `make` | Cargo |

### Optional

| Tool | Why |
|---|---|
| `flatpak` | Flatpak app workloads |
| Mesa / llvmpipe | Software OpenGL |
| Fonts and fontconfig | App rendering |
| systemd | Deferred cgroup scope |

### Test only

| Tool | Why |
|---|---|
| `zenity` | Fallback approval dialog and form tests |
| `foot` | Terminal tests |

## Adding a dependency

Before adding a crate, answer:

1. What problem does it solve?
2. Which crate will use it?
3. Can the standard library or an existing dependency do it?
4. How large is the transitive tree?
5. Does it use `unsafe` internally?
6. Is the license compatible?
7. Is it maintained?
8. Does it require a system library or a runtime daemon?
9. What is the fallback if it is removed?
10. What test proves it works?

Use `cargo add` only after those questions are answered.

## Unsafe dependency policy

First-party crates forbid `unsafe`. The only exception is the single-purpose
`unbox-sys` crate described above.

Dependencies may use `unsafe` internally. That is acceptable only when:

- the API we use is safe
- the crate is reviewed
- the unsafe footprint is recorded
- the dependency is isolated behind an adapter
- `cargo geiger`, `cargo deny`, and `cargo audit` are clean enough for the release

No first-party `unsafe` is allowed outside `unbox-sys`. A dependency that would force `unsafe` in any other crate is the wrong dependency.

## Avoided dependencies

- `tokio` unless an adapter requires it and the async boundary is isolated.
- `swayipc` unless direct IPC becomes unmaintainable.
- `rmcp` until the tool schema is frozen.
- `fuser` and any FUSE binding.
- A second mount or namespace abstraction beyond `rustix` plus the three
  `unbox-sys` calls. `nix` is present only because `rustix` marks `unshare`
  unsafe and its `open_tree`/`move_mount` wrappers do not exist.
- `libc` directly except inside `unbox-sys`.
- A GUI toolkit outside `unbox-approval`. The approval UI is the only place a
  GUI dependency is allowed.
- Any crate that wants a global daemon, a network listener, or a second package manager.
