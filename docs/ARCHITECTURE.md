# Architecture

## Target shape

UnBox has one main binary, one approval binary, and five library crates.

```text
unbox (binary)
  ├── unbox-mcp
  │     ├── unbox-core
  │     └── unbox-platform
  ├── unbox-core
  └── unbox-platform
        ├── unbox-core
        └── unbox-sys

unbox-approval (binary, GTK4)
```

`unbox-sys` is the only crate with `unsafe`. It exposes three syscall wrappers
(`open_tree`, `move_mount`, `NS_GET_USERNS`) that have no safe wrapper in
`rustix` or `nix`.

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

The workspace uses this layout. `unbox-platform` contains the bubblewrap
planner, seccomp filter, session lifecycle, live grants, Sway IPC, input
clients, the AX client, and the grant helper. `unbox` and `unbox-approval`
are the binaries.
FUSE and `unbox-broker` are removed.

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
  audit.rs
  bwrap.rs
  grants.rs
  requests.rs
  seccomp.rs
  session.rs
  sway/
    client.rs
    mod.rs
  ax.rs
  input.rs
```

Responsibilities:

- bubblewrap argv and lifecycle
- sandbox child identity and start time
- live bind mounts and overlays
- seccomp filter
- Sway IPC
- input and AX adapters

Each file stays small. A module that passes 500 lines is split.

### `unbox-mcp`

MCP server:

- JSON-RPC over stdio
- request and response types
- tool registry
- hand-written tool schemas, with the `schemars` difference recorded in `CHECKLIST.md`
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

### `unbox-sys`

The only crate that contains `unsafe`:

- `open_tree` (syscall 428)
- `move_mount` (syscall 429)
- `ns_get_userns` (`NS_GET_USERNS` ioctl)

Each function validates its arguments, checks the return value, and wraps the
resulting descriptor in `OwnedFd`. The crate has `#![deny(unsafe_op_in_unsafe_fn)]`
and a unit test for the ioctl. Nothing else in the workspace may use `unsafe`.

### `unbox-approval`

The GTK4 approval dialog. It is a separate binary so the MCP server and the CLI
do not link a GUI toolkit. The grant helper finds it next to `unbox` and spawns
it with a single request or a batch file. Batch rows have Approve checkboxes,
and checked request IDs are written to a selection file. Exit codes are the
decision: `0` approve, `1` deny, `5` timeout, `2` error. The window is a
Wayland layer-shell surface on the overlay layer.

If the sibling binary is missing, the helper falls back to `zenity`. The zenity
fallback has no per-row checkboxes and approves or denies the whole batch.

### `unbox`

The binary:

- `start`, `stop`, `status`, `exec`, `windows`, `shot`, `grant`, `mcp`
- argument parsing
- process exit codes
- top-level error reporting with `anyhow`

Command implementations call `unbox-core` and `unbox-platform`. The binary does
not own policy logic. It also has one hidden command, `internal-grant`, used by
the CLI's short-lived grant helper. `internal-grant batch-add` runs the dialog,
then spawns `internal-grant apply-one` once per selected job and writes a
per-path result file.

Each `apply-one` child applies exactly one grant. `apply_job` ends by joining
the sandbox mount namespace, where `/tmp` is a private tmpfs. A process that
did that could no longer see the host batch directory, so the parent must stay
on the host and each child must exit after its single mount.

## Dependency direction

- `unbox-core` has no adapter dependencies.
- `unbox-sys` depends only on `libc`.
- `unbox-platform` depends on `unbox-core` and `unbox-sys`.
- `unbox-mcp` depends on `unbox-core` and `unbox-platform`.
- `unbox-approval` depends on GTK4 and gtk4-layer-shell.
- `unbox` depends on the libraries.
- No library depends on a binary. The grant helper execs the sibling dialog.

The graph stays a tree.

## Session state

The state file is the source of truth for a running session:

- state version
- session id
- boot id
- monitor PID and PID start time
- process group
- sandbox child PID and start time
- Sway socket
- helper sockets
- cgroup path, if used
- work, out, input, and shots paths
- resolution
- GPU and network flags; GPU defaults on when a usable DRM node is present
- `pass_env` names for CLI-started sessions only
- grants

The state file is written atomically with mode `0600`.

`pass_env` is not an MCP input. The MCP only reports it from a CLI-started session.

Live grants open `/proc/<sandbox-pid>/ns/mnt` on demand and verify the
recorded start time before using it. The monitor PID can exit while the
sandbox child lives, so both are recorded and both are checked.

## Data flow

### CLI start

```text
unbox start --read ~/project --write ~/build
  → unbox-core validates grants, paths, aliases, and resolution
  → unbox-core builds a mount plan
  → unbox-platform builds typed bwrap argv
  → bwrap starts Sway and the helpers
  → unbox-platform reads the sandbox child pid from bwrap's info fd
  → unbox-platform waits for the Sway sockets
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
  → unbox-mcp records a pending request
  → unbox-mcp opens a modal Approve/Deny dialog
  → the user clicks Approve
  → unbox-mcp locks the session and validates the request
  → unbox-mcp spawns a short-lived `unbox internal-grant add` helper
  → the helper opens the sandbox child mount namespace
  → the helper gets the owning user namespace
  → the helper joins that user namespace
  → the helper unshares a private mount namespace with private propagation
  → the helper composes the grant: bind, read-only, overlay, or guards
  → the helper clones the finished tree with open_tree
  → the helper joins the sandbox mount namespace
  → the helper creates the mountpoint and attaches the clone with move_mount
  → the running app sees the target
  → unbox-mcp writes the updated state
```

`setns` and `mount` happen in the helper with no `exec` after `setns`. The
mount code is reachable from MCP only through a user-approved request; there is
no approve argument and no way for the agent to click the dialog. There is no
stage inside the sandbox.

## Live mount model

- Record the sandbox child pid and start time at start.
- Open `/proc/<sandbox-pid>/ns/mnt` at grant time and verify the start time.
- Get the owning user namespace with `NS_GET_USERNS`.
- Join the owning user namespace, then unshare a private mount namespace.
- Make propagation private so nothing reaches the host mount table.
- Compose the grant in the private namespace.
- Use `rustix::mount::{mount, mount_bind, mount_remount}` for composition.
- Use `unbox_sys::{open_tree, move_mount}` for the descriptor hand-off.
- `rustix` 1.1.6 does not expose `open_tree`, `move_mount`, or `mount_setattr`.
  Read-only is bind plus remount; descriptor moves go through `unbox-sys`.
- Join the sandbox mount namespace, create the mountpoint, and attach the clone.
- For revoke, join the user and mount namespaces and lazy unmount the target.
  The sandbox path underneath becomes visible again; no host path remains.
- Serialize state changes with an advisory lock on `session.lock`.
- Never use a path string check for access.
- The mount helper is trusted host code. The sandbox gets no mount capability.

## Root view

- The host root is mounted read-only.
- `/mnt`, `/media`, and `/run/media` are hidden with a tmpfs because they expose removable media.
- `/etc` stays readable. That is a known limit, not an oversight.
- A larger hide list and a minimal root are opt-in later.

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
- Rust `atspi`/`zbus` bridge launched inside the sandbox over a Unix socket
- the bridge binary is a read-only bind of the current `unbox` executable at
  `/run/user/<uid>/unbox-bridge`
- the bridge exposes reads and semantic actions only; it never injects input or opens host files

### Input

- Rust virtual pointer and Rust virtual keyboard clients, with no C input helpers
- Rust input uses Wayland virtual pointer and keyboard protocols
- clipboard ownership stays in a long-lived process, not a short-lived CLI call

## Concurrency

The default is blocking std.

- No general async runtime in core, CLI, or platform. The AX bridge uses
  `futures-lite`'s `block_on` over `zbus` for its single-request loop.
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
- The parity suites test the binary as a black box.

## Rejected alternatives

- FUSE broker. It adds a userspace filesystem between apps and the home directory, breaks inotify and inode expectations, and creates a new daemon to secure.
- `swaymsg` command parsing. Direct IPC is typed and avoids text parsing.
- `pre_exec` for descriptor passing. It needs `unsafe`. Use `command-fds`.
- Treating the model as an approver. The model can request, never approve.
- A general deny list. The top-level policy is allowlist only. Write guards are a separate write-mode default.
- A single 3,000-line `main.rs`. The crate and module boundaries are the point.
