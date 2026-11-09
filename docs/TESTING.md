# Testing

## Principle

A feature is not done when it compiles. It is done when a test fails without it.

The Python implementation is the oracle during the port. The Rust binary runs the same black-box tests before any Python code is removed.

## Test layers

### Unit tests

Live next to the code in each crate.

Cover:

- `Resolution` parsing and range checks
- `Grant` validation
- path containment
- overlap resolution
- error mapping
- Sway IPC request and response encoding
- MCP request and response encoding
- tool schema serialization
- policy read and write decisions
- approval state transitions

### Adapter tests

Each external interface gets a fake or a local fixture.

- Sway: a fake Unix socket server that speaks the IPC framing and returns a fixed tree.
- Bubblewrap: a command builder test that asserts the argv, environment, and file descriptors without starting a sandbox.
- Wayland input: a fake `Pointer` and `Keyboard` backend for tool tests.
- D-Bus and AX: a private session bus and a test AT-SPI app.
- FUSE: a temporary mount point and a temporary policy.

### CLI tests

Use `assert_cmd` and `predicates`.

Cover:

- help and version
- invalid arguments
- `start` with each grant mode
- `stop` with no session
- `status` before and after start
- `exec` exit behavior
- `windows` output shape
- `shot` output path and format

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

The existing Python `compute_use` and `fuzz` suites are the primary protocol tests during the port. They run against the Rust binary via the MCP binary path.

### Security tests

These are negative tests. They must fail closed.

- `read` grant write returns `Read-only file system`.
- `write` grant changes the host file.
- `tmpfs` grant leaves the host file unchanged.
- a non-granted path is absent.
- `..` is rejected.
- a symlink escape is rejected.
- a policy file inside a grant is rejected.
- an input or output directory inside a grant is rejected.
- a helper socket with the wrong UID is rejected.
- a helper socket without the session token is rejected.
- a model request cannot approve itself.
- an expired approval does nothing.
- a revoked grant is no longer served.
- a broker crash leaves host files unchanged.
- a failed start leaves no processes.
- a failed stop keeps state for recovery.

### Property tests

Use `proptest` for:

- path containment
- grant overlap and most-specific-wins
- grant mode implication (`write` and `tmpfs` imply read)
- MCP request and response round trips
- resolution parsing

### Fuzz tests

Use `cargo fuzz` for:

- JSON-RPC parsing
- tool argument parsing
- grant config parsing
- Sway IPC parsing
- AX bridge message parsing
- path strings

A fuzz target must not panic, must not allocate without a limit, and must return a structured error.

### Long-run tests

- 10,000 batched clicks
- 10,000 pointer moves
- 1,000 screenshot frames with hash reuse
- 24 hours of start, stop, and restart cycles
- repeated live grant and revoke cycles
- repeated broker crash and recovery cycles

Use the existing Python reliability and soak tests as the baseline.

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

The Rust implementation should meet or beat the current Python numbers on the same host. Record the host, resolution, GPU mode, and Sway version with every result.

## Parity with Python

The Python suite is the black-box oracle.

During Phase 1:

- run the smoke suite against the Rust CLI
- keep the Python CLI available for comparison

During Phase 3:

- set `SANDBOX_MCP` to the Rust binary
- run `compute_use` and `fuzz`
- compare tool names, schemas, error codes, and effects
- do not change the test to match a Rust-only behavior without recording the reason

During Phase 5:

- run the input tests against Rust `vptr` and `vkey`
- check Blender modifier combos and long text
- remove the C helpers only after the Rust path passes

During Phase 6:

- run the AX tests against the Rust bridge or the Python sidecar
- keep the sidecar until parity is proven

## Test matrix

| Dimension | Values |
|---|---|
| Rust | current stable |
| Architecture | x86_64 first |
| Session | GPU off, GPU on |
| Network | off, on |
| Apps | GTK, terminal, Flatpak, Blender |
| Home modes | read, write, tmpfs, absent |
| Runtime grants | none, read, tmpfs, write, revoke |
| Broker | normal, crash, restart |
| Filesystem | ext4, btrfs if available |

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

Optional checks:

```sh
cargo llvm-cov --workspace
cargo fuzz run <target>
```

Run the CLI and MCP black-box suites in a job that has bubblewrap, Sway, and a headless session.

## Coverage

Do not use a single line-coverage number as the gate.

Use coverage to find gaps in:

- error branches
- grant modes
- path rejection
- socket rejection
- broker update paths
- MCP validation

Require:

- every public function has at least one test
- every error variant is reachable in a test
- every security rule has a negative test
- every grant mode has a positive and a negative test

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
- the Python parity suite passes
- no first-party `unsafe` is present
- the docs match the behavior

No phase is complete because the code compiles.
