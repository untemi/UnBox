# Architecture

## Shape

UnBox is a Rust workspace with library crates and three binaries.

```text
unbox (CLI)
  └── unbox-core
        ├── unbox-sway
        ├── unbox-input
        └── unbox-ax

unbox-mcp
  └── unbox-core
        ├── unbox-sway
        ├── unbox-input
        └── unbox-ax

unbox-broker
  └── unbox-core
```

The broker is separate because it owns the FUSE mount and the grant policy. The MCP server and CLI do not mount anything.

## Crates

### `unbox-core`

Domain types and shared behavior:

- `SessionState`
- `SessionPaths`
- `Resolution`
- `Grant`
- `GrantMode`
- typed errors
- path validation
- state file permissions

It does not know about Sway, Wayland, FUSE, or MCP. It has no process-spawning code.

### `unbox-sway`

Direct Sway IPC:

- connect to the Sway socket
- `get_tree`
- window list and focused window
- focus, close, resize, move, fullscreen, float, tile
- `exec`
- output resolution
- window events

It does not use `swaymsg`. It does not parse command output. It speaks the IPC protocol and uses typed response structs.

### `unbox-input`

Wayland input:

- `Pointer` trait for move, click, drag, scroll, and stroke
- `Keyboard` trait for tap, down, up, hotkey, text, and release all
- Wayland virtual pointer client
- Wayland virtual keyboard client
- xkbcommon keymap handling

The trait boundary lets tests use a fake input backend.

### `unbox-mcp`

MCP server:

- JSON-RPC transport over stdio
- request and response types
- tool registry
- tool schemas and annotations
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

Each module owns its tools and its tests. The server does not grow into one file.

### `unbox-cli`

The `unbox` binary:

- `start`
- `stop`
- `status`
- `exec`
- `windows`
- `shot`
- `grant`

Argument parsing only. The command implementations call libraries.

### `unbox-broker`

The host-side FUSE broker:

- grant policy
- access requests
- approval state
- FUSE filesystem
- read, write, and tmpfs modes
- policy updates without a restart

It does not run inside the sandbox. It does not expose mount privileges to the sandbox.

### `unbox-ax`

AT-SPI bridge:

- tree snapshot
- refs
- actions
- set value
- waits
- diffs

The first implementation can spawn the Python bridge. The Rust `atspi` implementation replaces it only after parity.

## Dependency direction

- `unbox-core` currently depends on `serde` and `thiserror` only. It may add `rustix` for checked filesystem calls, but it never spawns a process.
- Adapter crates depend on `unbox-core` types, not on each other.
- `unbox-mcp` depends on `unbox-core` and the adapters it exposes.
- `unbox-cli` depends on `unbox-core` and the adapters it exposes.
- `unbox-broker` depends on `unbox-core` only.
- No crate depends on a binary crate.

This keeps the dependency graph a tree, not a mesh.

## Data flow

### CLI start

```text
unbox start --read ~/project --write ~/build
  → unbox-core validates grants and resolution
  → unbox-core creates session paths and state
  → bwrap adapter builds typed argv
  → bwrap starts Sway and the helpers
  → unbox-sway connects to the IPC socket
  → unbox-core writes state with 0600
```

### MCP tool call

```text
JSON-RPC request
  → unbox-mcp parses and validates the tool arguments
  → tool handler calls unbox-core or an adapter
  → adapter returns a typed result or error
  → unbox-mcp serializes a stable response
```

### Live grant

```text
agent requests access
  → unbox-mcp creates an access request
  → host user approves with `unbox grant <id>`
  → unbox-broker updates the policy
  → the running app sees the new path
```

The MCP server does not own the approval. The broker does not accept an approval from the model.

## State

The state file is the source of truth for a running session:

- session id
- PID and start time
- process group and namespace identity
- Sway socket
- helper sockets
- work, out, input, and shots paths
- resolution
- GPU and network flags
- grants

It is written atomically and has mode `0600`.

The state file is trusted. A corrupt state file is an error, not a reason to guess.

## Errors

Library crates use `thiserror` and typed error enums.

Binary crates may use `anyhow` for top-level reporting, but they do not pass `anyhow::Error` through the library API.

MCP errors have:

- a stable code
- a short message
- structured details when useful

The MCP layer does not parse prose to decide what happened. It matches on the error variant.

## External process adapters

Every external binary has one adapter.

### Bubblewrap

- absolute path resolved at start
- argv array, never a shell string
- `--args` file descriptor for large command lines
- cleared environment
- only required variables passed
- close-on-exec for every other descriptor
- `PR_SET_NO_NEW_PRIVS`
- `PR_SET_PDEATHSIG`
- pidfd or start-time checks for identity

### Sway

- spawned by the bwrap adapter
- controlled by direct IPC
- socket path is known
- the IPC socket is not visible to sandbox apps

### D-Bus

- started by `dbus-run-session` or a typed `dbus-daemon` wrapper
- private bus only
- `zbus` connects to the private socket

### FUSE

- `fuser` library
- `fusermount3` helper for non-root mounts
- broker runs as the user
- no `mount` shell command

### AT-SPI

- private D-Bus session
- `atspi` and `zbus` when the Rust bridge is ready
- Python sidecar until then

## Concurrency

The default is blocking std.

- No async runtime in the core, CLI, or broker.
- The MCP stdio loop is blocking.
- Sway events use a dedicated connection or a timed read.
- FUSE uses the `fuser` model and isolates shared policy behind a lock.
- The broker policy is updated atomically.

If a dependency requires an async runtime, it stays inside that adapter and is wrapped in a blocking API. `tokio` does not leak into `unbox-core`.

## Testing seams

- `Pointer` and `Keyboard` traits let input tests use fakes.
- `SwayClient` can point at a fake Unix socket server.
- `unbox-core` has no process spawning, so grant and path tests are pure.
- `unbox-mcp` can be tested over stdio without a sandbox.
- The broker can be tested in a temporary directory.
- The Python suite tests the binary as a black box.

## What stays out of the architecture

- No shell command builder.
- No global mutable state.
- No stringly typed error matching.
- No `unsafe`.
- No direct filesystem access from tool handlers without the path policy.
- No approval path from the model to the broker.
