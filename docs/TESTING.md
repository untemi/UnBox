# Testing

## Principle

A feature is not done when it compiles. It is done when a test fails without it.

The Rust binary is the only runtime. Parity suites exercise it through the MCP and CLI.

The smoke parity suite is not enough on its own. It makes four CLI calls and about fifty MCP calls. The CLI needs its own tests for every command.

## Test layers

### Unit tests

Live next to the code in each crate.

Cover:

- `Resolution` parsing and range checks
- `Grant` validation
- path containment
- overlap resolution and most-specific-wins
- mount plan generation
- error mapping
- Sway IPC request and response encoding
- MCP request and response encoding
- tool schema serialization
- request queue state
- write guard selection

### Policy differential tests

This is the main test for the home model.

- Generate random grant sets.
- Run the policy crate against each path.
- Start a real sandbox with the same grants.
- Check whether the path is readable, writable, or absent.
- Compare the policy answer to the real result.
- Include nested grants, file grants, aliases, symlinks, `..`, missing paths, and write guards.

A policy answer that disagrees with the sandbox is a failure, even if both look plausible.

### Adapter tests

Each external interface gets a fake or a local fixture.

- Sway: a fake Unix socket server that speaks the IPC framing and returns a fixed tree.
- Bubblewrap: a command builder test that asserts the argv, environment, and file descriptors without starting a sandbox.
- Live mounts: a throwaway sandbox with a pinned namespace.
- Wayland input: a fake `Pointer` and `Keyboard` backend for tool tests.
- D-Bus and AX: a private session bus and a test AT-SPI app.
- Seccomp: unit tests that decode the cBPF program, plus a probe that attempts blocked syscalls.

### CLI tests

Use `assert_cmd` and `predicates`.

Cover:

- help and version
- invalid arguments
- `start` with each grant mode
- `start` with aliases and file grants
- `start` with write guards
- `stop` with no session
- `status` before and after start
- `exec` exit behavior
- `windows` output shape
- `shot` output path and format
- `grant add`, `grant list`, and `grant revoke` for each mode
- MCP lifecycle, resolution, `sandbox_exec`, `app`, `windows`, `wait`,
  `window`, `observe`, `screenshot`, input, clipboard, log, `copy_in`, and
  `copy_out`
- `request_access` records a request and creates no grant in headless mode
- the approval dialog text names the path, mode, and reason
- only one approval dialog can be open
- clicking Approve applies the grant and clicking Deny changes nothing
- a denial with a reason stores and returns the reason
- a denial without a reason stores no reason
- `unbox grant add` without a click times out and applies nothing
- a direct helper call without a click times out and applies nothing
- a host virtual-keyboard client approves a zenity question dialog (this is a
  bypass, not a pass criterion)
- a host virtual-keyboard client can key the GTK4 approval dialog for the same reason
- a custom namespace helper can mount without the dialog (bypass)
- `/usr/bin/zenity` is used directly so `PATH` changes do not redirect it
- `unbox-approval` is built next to `unbox` and is what the helper runs first
- the dialog runs with `NO_AT_BRIDGE=1` and `GTK_A11Y=none`
- `grant` with a valid and invalid request
- `doctor` with each missing tool and each version mismatch

### MCP tests

Use a stdio client, not an in-process handler, for the protocol tests.

Cover:

- `initialize`
- `tools/list`
- every `tools/call`
- invalid tool names
- malformed JSON
- oversized requests
- missing arguments
- wrong argument types
- error codes and `isError`
- `notifications/initialized`
- `ping`

The GUI control and fuzz parity suites are the primary protocol tests. They run against the Rust MCP binary path.

Input is fully Rust: a virtual pointer and a virtual keyboard with an embedded US keymap. AX uses the Rust `atspi`/`zbus` bridge behind a Rust JSON-line client.

Batch access requests open one overlay dialog for up to 16 paths. The dialog is
a layer-shell surface, so a fullscreen window cannot cover it. Each row has an
Approve checkbox and a severity-colored left border (green read, yellow tmpfs,
red write). Only checked paths are applied; unchecked paths are recorded as
denied. A denial applies to the whole batch. Partial application is reported
per path. Each selected path is applied by a separate child process, because
applying a grant joins the sandbox mount namespace and its private `/tmp`.
Live tests use a scripted dialog to apply a full batch and a selected subset,
then check that only the selected paths appear in `grants`. A missing selection
file approves the whole batch; an invalid one fails closed. The GTK checkbox
click itself is user-only and is not synthesized; the test dialog writes the
same selection file the real dialog writes. Pending requests are expired by
stop and by a new session, and a dialog that cannot start records `error`
instead of `pending`.

GPU passthrough is on by default when a usable `/dev/dri` node is present. The
suite starts CPU-only when no node is usable and GPU-enabled when one is. Set
`gpu: false` to force CPU mode.

The AX bridge is verified with zenity (tree, bounds, click, text insertion,
selection, slider value) and Chromium with accessibility flags (tree and
pointer clicks). A canvas benchmark exposes no tree in Wayland or X11; both
`observe` calls return `ax_unavailable` and fall back to screenshots.
Chromium's ATK bridge can abort after text input in the headless sandbox; that
is an application bug, not a bridge failure.

### Security tests

These are negative tests. They must fail closed.

- `read` grant write returns `Read-only file system`.
- `write` grant changes the host file.
- `tmpfs` grant leaves the host file unchanged.
- a non-granted host path is absent.
- the scratch home is writable and discarded.
- `--strict-home` rejects non-granted writes.
- `/mnt`, `/media`, and `/run/media` are hidden by default.
- `..` is rejected.
- a symlink escape is rejected.
- a policy file inside a grant is rejected.
- an input or output directory inside a grant is rejected.
- a write guard path is read-only.
- a helper socket with the wrong UID is rejected.
- a helper socket without the session token is rejected.
- a model request cannot approve itself.
- a pending request changes nothing.
- pending requests are capped at sixteen.
- a failed approval dialog records `error`, not `pending`.
- a successful approval clears a stale `status_reason`.
- stop and a new session expire pending requests.
- a revoked grant stops serving.
- a live `read` mount is read-only.
- a live `tmpfs` mount is discarded.
- a live mount survives an open file and a rename test.
- a failed start leaves no processes.
- a failed stop keeps state for recovery.
- the seccomp filter kills a non-native ABI attempt by default.
- `--allow-32bit` runs a 32-bit binary and still denies 32-bit ptrace.
- x32 remains killed in both modes.

### Live mount tests

- Record the sandbox child pid and start time at start.
- Open `/proc/<sandbox-pid>/ns/mnt` at grant time and verify the start time.
- Resolve the owning user namespace with `NS_GET_USERNS` in `unbox-sys`.
- Join the owning user namespace.
- Unshare a private mount namespace with private propagation.
- Compose and clone the grant with `open_tree` in `unbox-sys`.
- Join the sandbox mount namespace, create the mountpoint, and attach with
  `move_mount`.
- Confirm the app sees the path without a restart.
- Confirm `read` writes fail with `Read-only file system`.
- Confirm `write` changes the host.
- Confirm `tmpfs` changes do not reach the host.
- Confirm a write guard path is read-only.
- Confirm the host mount table is not polluted.
- Confirm nested user namespaces remain allowed.
- Confirm no stage exists inside the sandbox.
- Confirm a nested grant can override a parent grant.
- Confirm revoking the parent removes nested grants and their state entries.
- Confirm revoke with an open file.
- Confirm inotify works.
- Confirm git can read and write inside a `write` grant.
- Confirm rename and delete behavior.
- Confirm a 32-bit probe is killed with SIGSYS by default.
- Confirm the same probe runs with `--allow-32bit`.
- Confirm a 32-bit `ptrace(PTRACE_TRACEME)` returns EPERM with `--allow-32bit`.
- Confirm x32 is still killed in both modes.
- Confirm `ptrace(PTRACE_TRACEME)` returns EPERM inside the sandbox.

The controller slice was verified on Arch with bubblewrap 0.13.1 and Sway. The
manual cycle used a temporary `AGENT_SANDBOX_BASE`, `foot` as the app, a
screenshot, and this order:

```sh
unbox start --res 1280x720 --grant ~/project:read
unbox exec foot
unbox windows
unbox shot --format jpeg
unbox grant add ~/project --mode read
unbox grant add ~/project/build --mode write
unbox grant revoke ~/project
unbox stop
```

The same run checked that no sandbox processes remain after `stop`, and that a
second `start` refuses while a session is running.

The MCP control path was verified in fresh processes: `sandbox_start`,
`app launch foot`, `wait_window`, `windows`, `observe`, `screenshot`,
`resolution`, `copy_in`, `sandbox_exec` to copy the staged file to `/tmp/out`,
`copy_out`, `sandbox_log`, `clipboard` read/write, `type` and `key` into a
running terminal, pointer `move`/`click`/`scroll`/`drag`/`stroke`,
`wait window_gone`, `app close`, `sandbox_stop`, and a final `sandbox_status`.
The screenshot returned an image block at the new resolution, the typed text
and copied text round-tripped, and no processes were left behind.
- Confirm the sandbox has no mount capability.

### Input tests

- Type 30,000 and 60,000 characters in `auto` mode. The text must be byte-identical and the target app must stay alive.
- Repeat four large pastes in one terminal. End each paste with the hotkey tool and `ctrl+d`. All four results must match and later commands must still run.
- Modifier combos must not stay stuck.
- `type` with `method:"keys"` must reject non-ASCII characters.
- `type` without a `ref` must return `verified:false` when it cannot confirm insertion.
- `releasekeys` must clear held keys after a partial input failure.

### Escape suite

Every test runs from inside the sandbox and must fail.

- Symlink, `..`, and hardlink tricks across a grant boundary.
- `kcmp` through `int 0x80`.
- A syscall number with the x32 bit set.
- `ptrace`, `io_uring`, and `open_by_handle_at`.
- Host file descriptors visible in `/proc/self/fd`.
- Environment leaks from the host.
- A nested user namespace trying to reach a private mount.

### Property tests

Use `proptest` for:

- path containment
- grant overlap and most-specific-wins
- grant mode implication
- mount plan ordering
- MCP request and response round trips
- resolution parsing
- request queue state

### Fuzz tests

Use `cargo fuzz` for:

- JSON-RPC parsing
- tool argument parsing
- grant config parsing
- Sway IPC parsing
- AX bridge message parsing
- path strings
- seccomp policy input

A fuzz target must not panic, must not allocate without a limit, and must return a structured error.

### Long-run tests

- 10,000 batched clicks
- 10,000 pointer moves
- 1,000 screenshot frames with hash reuse
- repeated start, stop, and restart cycles
- repeated live grant and revoke cycles
- controller crash and recovery
- cgroup cleanup tests

Run the 24-hour soak nightly after 1.0. Do not put it on every pull request.

### Performance tests

Use `criterion` or an equivalent benchmark harness.

Track:

- `observe` latency
- click latency with and without verification
- type latency for 100 characters
- screenshot latency for a 400x200 JPEG
- window list latency
- `wait text` latency
- 100 clicks in one batch
- two identical screenshots
- live mount latency
- file read and write latency through a live grant
- FUSE is not benchmarked because it is not used

The Rust implementation should meet or beat the recorded baseline numbers on
the same host. Record the host, resolution, GPU mode, and Sway version with
every result.

## Parity baseline

The parity suites are regression tests. They run against the Rust binary:

- CLI tests for every command
- MCP lifecycle, windows, grants, input, screenshots, files, and AX
- live grants through the existing MCP tools

Completed against the Rust binary:

- `tests/fuzz.py`: 164 cases, 0 failures, using a wrapper that runs `unbox mcp`
- GUI control parity, all checks pass
- smoke parity, all checks pass
- Rust `mcp_parity`, `input_parity`, `ax_bridge`, `live_grants`, `escape`,
  `cli`, and `seccomp_32bit` integration tests

Recorded differences are listed in `CHECKLIST.md`. The old C helpers are not used. The AX bridge is Rust and uses `atspi`/`zbus`; the Python sidecar is removed.

## Test matrix

| Dimension | Values |
|---|---|
| Rust | current stable |
| Architecture | x86_64 first, aarch64 later |
| Session | GPU off, GPU on |
| Network | off, on |
| Apps | GTK, terminal, Flatpak, canvas |
| Home modes | read, write, tmpfs, scratch, absent |
| Runtime grants | none, read, tmpfs, write, revoke |
| Controller | normal, crash, restart |
| Filesystem | ext4, btrfs if available |
| Seccomp | native, 32-bit, x32 if available |

Test on at least two distributions before 1.0. Record the distribution, Sway version, bubblewrap version, Flatpak version, and kernel version.

## CI

Required checks:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
cargo audit
cargo geiger
```

`cargo geiger` is a report, not a pass or fail. A first-party `unsafe` block is a hard failure. A dependency with `unsafe` is reviewed and recorded.

The external tool tests need a runner that can:

- create user namespaces
- run bubblewrap
- run a headless Sway session
- run AT-SPI
- run a live bind mount proof

GitHub hosted runners may not allow all of that. Use a self-hosted Arch runner or a small VM. A CI plan that cannot run bubblewrap and Sway is not a real parity gate.

Optional checks:

```sh
cargo llvm-cov --workspace
cargo fuzz run <target>
```

## Coverage

Do not use a single line-coverage number as the gate.

Use coverage to find gaps in:

- error branches
- grant modes
- path rejection
- socket rejection
- live mount updates
- MCP validation
- request queue state

Require:

- every public function has at least one test
- every error variant is reachable in a test
- every security rule has a negative test
- every grant mode has a positive and a negative test
- the policy differential test covers every grant mode and overlap direction

## Artifacts

- Test sessions use a temporary `AGENT_SANDBOX_BASE`.
- Test artifacts go under `/tmp/opencode`, not the repository.
- Do not write to the user's home.
- Remove temporary bases after the test.
- A failed test keeps only the logs needed to diagnose it.

## Acceptance gates

A phase is complete when:

- its unit tests pass
- its adapter tests pass
- its black-box tests pass
- its negative tests pass
- `cargo fmt --check`, `cargo clippy`, and `cargo test --workspace` pass
- the MCP parity suite passes
- no first-party `unsafe` is present
- the docs match the behavior

No phase is complete because the code compiles.
