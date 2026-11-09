# Architecture

## Target shape

UnBox is one binary with four library crates.

```text
unbox (binary)
  ├── unbox-mcp
  │     ├── unbox-core
  │     └── unbox-platform
  ├── unbox-core
  └── unbox-platform
        └── unbox-core
```

```text
unbox start
unbox stop
unbox status
unbox exec
unbox windows
unbox shot
unbox grant
unbox mcp
```

The current skeleton has separate `unbox-sway`, `unbox-input`, `unbox-broker`, and `unbox-ax` crates plus separate `unbox-mcp` and `unbox-broker` binaries. Phase 1 merges them into this target. `unbox-broker` and FUSE are removed.

## Crates

### `unbox-core`

Domain types and policy:

- `SessionState`
- `SessionPaths`
- `Resolution`
- `Grant`
- `GrantMode`
- `MountPlan`
- typed errors
- path validation
- most-specific-wins resolution
- state file permissions

It does not know about Sway, Wayland, live mounts, or MCP. It does not spawn processes. It may use `rustix` for checked filesystem calls.

### `unbox-platform`

External interfaces:

```text
src/
  bwrap.rs
  namespace.rs
  mounts.rs
  seccomp.rs
  cgroup.rs
  sway/
    client.rs
    events.rs
    window.rs
  wayland/
    pointer.rs
    keyboard.rs
    capture.rs
    clipboard.rs
  ax/
    bridge.rs
    python.rs
```

Responsibilities:

- bubblewrap argv and lifecycle
- namespace descriptors and identity
- live bind mounts and overlays
- seccomp filter
- optional cgroup scope
- Sway IPC
- Wayland input and capture
- AX adapter

Each file stays small. A module that passes 500 lines is split.

### `unbox-mcp`

MCP server:

- JSON-RPC over stdio
- request and response types
- tool registry
- schemas generated with `schemars`
- `initialize`, `tools/list`, `tools/call`
- domain handlers

Tool modules:

```text
src/tools/
  lifecycle.rs
  observe.rs
  windows.rs
  input.rs
  files.rs
  control.rs
```

### `unbox`

The binary:

- `start`, `stop`, `status`, `exec`, `windows`, `shot`, `grant`, `mcp`
- argument parsing
- process exit codes
- top-level error reporting with `anyhow`

Command implementations call `unbox-core` and `unbox-platform`. The binary does not own policy logic.

## Dependency direction

- `unbox-core` has no adapter dependencies.
- `unbox-platform` depends on `unbox-core` for domain types.
- `unbox-mcp` depends on `unbox-core` and `unbox-platform`.
- `unbox` depends on all three.
- No library depends on the binary.

The graph stays a tree.

## Session state

The state file is the source of truth for a running session:

- state version
- session id
- boot id
- PID and PID start time
- process group and start time
- user namespace descriptor path
- mount namespace descriptor path
- Sway socket
- helper sockets
- cgroup path, if used
- work, out, input, and shots paths
- resolution
- GPU and network flags
- `pass_env` names for CLI-started sessions only
- grants

The state file is written atomically with mode `0600`.

`pass_env` is not an MCP input. The MCP only reports it from a CLI-started session.

The namespace descriptors are opened and pinned at start. Live grants never resolve a PID again.

## Data flow

### CLI start

```text
unbox start --read ~/project --write ~/build
  → unbox-core validates grants, paths, aliases, and resolution
  → unbox-core builds a mount plan
  → unbox-platform builds typed bwrap argv
  → bwrap starts Sway and the helpers
  → unbox-platform opens and pins the user and mount namespace fds
  → unbox-platform connects to Sway
  → unbox-core writes state with 0600
```

### MCP tool call

```text
JSON-RPC request
  → unbox-mcp parses and validates the tool arguments
  → tool handler calls unbox-core or unbox-platform
  → adapter returns a typed result or error
  → unbox-mcp serializes a stable response
```

### Start-time grant

```text
read  → --ro-bind source target
write → --bind source target
tmpfs → --overlay-src source --tmp-overlay target
```

The scratch `$HOME` is a writable tmpfs. Host data is absent unless a grant mounts it.

### Live grant

```text
agent calls request_access
  → unbox-mcp creates a request
  → host user approves out of band
  → host controller opens the pinned user namespace
  → controller joins the owning user namespace
  → controller joins the mount namespace
  → controller opens the source with openat2
  → controller open_tree and move_mount at a staging path
  → read: mount_remount read-only, then move to the target
  → tmpfs: mount tmpfs, create upper and work, mount overlay, move to the target
  → the running app sees the target
```

`setns` and `mount` happen in one process with no `exec`. The mount code is not reachable from an MCP tool.

## Live mount model

- Pin namespace descriptors at start.
- Join the user namespace that owns the mount namespace, then the mount namespace.
- Use `rustix::thread::move_into_link_name_space` and `move_into_thread_name_spaces`.
- Use `rustix::mount::open_tree`, `move_mount`, `mount_bind`, `mount_remount`, and `mount`.
- `rustix` does not expose `mount_setattr`. Use staging plus remount for read-only mounts.
- Use `rustix::fs::openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS`.
- Never use a path string check for access.
- The mount controller is trusted host code. The sandbox gets no mount capability.

## External process adapters

### Bubblewrap

- absolute path resolved at start
- argv array, never a shell string
- `--args` file descriptor passed with `command-fds`
- cleared environment
- close-on-exec for every other descriptor
- `PR_SET_NO_NEW_PRIVS`
- `PR_SET_PDEATHSIG`
- pidfd or start-time checks for identity

### Sway

- spawned by the bwrap adapter
- controlled by direct IPC
- socket path is known
- the IPC socket is hidden from sandbox apps

### D-Bus

- started by `dbus-run-session` or a typed `dbus-daemon` wrapper
- private bus only
- `zbus` connects to the private socket

### AT-SPI

- private D-Bus session
- Python sidecar until the Rust bridge passes parity
- `atspi` and `zbus` when the Rust bridge is ready

### Input

- C helpers are sidecars until the Rust input path passes parity
- Rust input uses Wayland virtual pointer and keyboard protocols
- clipboard ownership stays in a long-lived process, not a short-lived CLI call

## Concurrency

The default is blocking std.

- No async runtime in core, CLI, or platform.
- The MCP stdio loop is blocking.
- Sway events use a dedicated connection or a timed read.
- Live mount operations run in the host controller, serialized per session.
- The state file is updated atomically.
- If a dependency requires an async runtime, it stays inside that adapter and is wrapped in a blocking API.

## Testing seams

- `Pointer` and `Keyboard` traits let input tests use fakes.
- `SwayClient` can point at a fake Unix socket server.
- `unbox-core` has no process spawning, so grant and path tests are pure.
- The live mount code can be tested against a real throwaway sandbox.
- `unbox-mcp` can be tested over stdio without a full desktop.
- The Python suite tests the binary as a black box.

## Rejected alternatives

- FUSE broker. It adds a userspace filesystem between apps and the home directory, breaks inotify and inode expectations, and creates a new daemon to secure.
- `swaymsg` command parsing. Direct IPC is typed and avoids text parsing.
- `pre_exec` for descriptor passing. It needs `unsafe`. Use `command-fds`.
- Treating the model as an approver. The model can request, never approve.
- A general deny list. The top-level policy is allowlist only. Write guards are a separate write-mode default.
- A single 3,000-line `main.rs`. The crate and module boundaries are the point.
