# Plan

## Purpose

UnBox is the Rust rewrite of `agent-sandbox`. The goal is not a different product. The goal is the same sandbox, the same MCP tools, and the same safety model, with smaller modules, typed interfaces, no first-party `unsafe`, and a test suite that grows with the code.

The Python implementation stays in the `agent-sandbox` repository as the reference until each parity gate passes.

## Status

The current workspace is a skeleton.

- Workspace crates exist.
- `cargo check`, `cargo fmt --check`, and `cargo test` pass.
- `unbox-mcp` answers `initialize` and `tools/list` with one sample tool.
- `unbox-cli` parses its command surface.
- No sandbox lifecycle, Sway IPC, input, FUSE, or AX behavior is implemented.

## Goals

- Match the current Python tool behavior before adding new behavior.
- Split the control plane into small crates and domain modules.
- Keep every first-party crate free of `unsafe`.
- Use typed errors and stable error codes.
- Keep external process execution behind typed adapters.
- Make the home access model explicit, user-approved, and testable.
- Support live grants while a session is running.
- Keep the dependency set small and current.
- Make every security decision testable.

## Non-goals

- Replacing bubblewrap or Sway.
- Running on macOS or Windows.
- Removing every C library. `libxkbcommon` remains unless a pure Rust XKB implementation is chosen.
- Adding a network control plane.
- Letting the model approve its own access.
- Rewriting the Python test suite before the Rust binary can be tested against it.

## Delivery phases

### Phase 0: skeleton

Scope:

- Cargo workspace and crates.
- Typed domain types in `unbox-core`.
- CLI and MCP skeletons.
- Documentation, formatting, and test commands.
- No first-party `unsafe`.

Acceptance gate:

- `cargo check`, `cargo fmt --check`, and `cargo test` pass.
- `unbox-mcp` answers `initialize` and `tools/list`.
- `unbox-cli --help` works.
- The repository has no build artifacts or generated lockfile drift.

### Phase 1: core and CLI

Scope:

- `unbox-core`: session state, paths, resolution, errors, state file permissions.
- `unbox-sway`: direct Sway IPC, window list, focus, close, resize, move, fullscreen, floating, events.
- `unbox-cli`: `start`, `stop`, `status`, `exec`, `windows`, `shot`.
- Bubblewrap adapter with typed argv, `--args` fd, cleared environment, and closed descriptors.
- Signal handling and cleanup.
- Session log.

Acceptance gate:

- The Python smoke suite passes against the Rust CLI where the suite does not depend on MCP.
- `start` and `stop` leave no orphan processes.
- The state file is `0600`.
- The Sway IPC socket is hidden from the sandbox.
- `cargo clippy --workspace --all-targets -- -D warnings` passes.
- No first-party `unsafe`.

### Phase 2: home access modes

Scope:

- `read`, `write`, and `tmpfs` grants in the start request.
- CLI flags and TOML config.
- `$HOME` tmpfs, grant mount points, and `remount-ro`.
- Path validation, canonical paths, recursive grants, and overlap resolution.
- Grant reporting in `sandbox_status`.

Acceptance gate:

- `read` writes fail with `Read-only file system`.
- `write` changes hit the real host and survive stop.
- `tmpfs` changes disappear at stop and leave the host unchanged.
- A path that is not granted is absent.
- A grant to a directory includes hidden files.
- Overlapping grants follow the documented rule.
- A policy file inside a grant is rejected.

See [HOME_ACCESS.md](HOME_ACCESS.md).

### Phase 3: MCP parity

Scope:

- JSON-RPC server with the current 24 tools.
- Tool schemas, titles, descriptions, annotations, and `isError` behavior.
- Lifecycle, observe, windows, input, files, and control handlers.
- Structured error codes and stable details.
- `initialize` instructions.

Acceptance gate:

- The Python `compute_use` suite passes against the Rust MCP binary.
- The Python fuzz suite passes against the Rust MCP binary.
- Tool count and names match.
- No `pass_env` input surface is added.
- Every tool has a negative test for invalid input.

### Phase 4: live grant broker

Scope:

- Host-side FUSE broker.
- `request_access` tool that creates a request only.
- Host approval command.
- Policy updates while a session is running.
- `read`, `write`, and `tmpfs` modes through the broker.
- Audit log and request expiry.
- Rate limiting.

Acceptance gate:

- The agent can request a path while an app is running.
- The user approves on the host.
- The app sees the new path without a restart.
- The app can read or write according to the granted mode.
- Denied and expired requests change nothing.
- The broker crash path is tested.
- No sandbox process gets mount privileges or `/dev/fuse`.

### Phase 5: Rust input

Scope:

- Rust replacement for `vptr` and `vkey`.
- `wayland-client` protocol clients.
- `xkbcommon` keymap handling.
- Modifier key events, text, clipboard paste, release all.
- Removal of the C helpers and the C build step.

Acceptance gate:

- Pointer movement, clicks, drag, stroke, scroll, and horizontal scroll match the Python behavior.
- Key tap, down, up, hotkey, Unicode, and long text match the Python behavior.
- Modifier combos work in Blender and a GTK app.
- Long text does not wedge the keyboard helper.
- The C helpers are removed only after the Rust tests pass.

### Phase 6: AX bridge

Scope:

- Rust `atspi` and `zbus` bridge, or a documented decision to keep the Python sidecar.
- Tree snapshots, refs, actions, set value, waits, and diffs.
- Untrusted AX strings and prompt-injection handling.

Acceptance gate:

- The AX tests from `compute_use` pass.
- The bridge survives junk clients and abrupt disconnects.
- The Python sidecar can be removed without losing behavior.
- If Rust AT-SPI is not ready, the decision to keep the sidecar is recorded with a reason.

### Phase 7: release

Scope:

- Versioned release artifacts.
- Packaging notes for supported distributions.
- CI on stable Rust and at least two distributions.
- Compatibility matrix for Sway, bubblewrap, Flatpak, and GPU modes.
- License decision.
- Security review.

Acceptance gate:

- A clean machine can install and run the release.
- The release notes list supported and unsupported behavior.
- The security review has no open high-severity findings.
- The Python implementation is archived or removed with a migration note.

## Parity gates

The Python implementation is the reference. A Rust phase is not complete until the relevant Python tests pass against the Rust binary.

- CLI parity: smoke tests.
- MCP parity: `compute_use` and `fuzz`.
- Input parity: input-specific tests and Blender checks.
- AX parity: AX tests and security tests.
- Home access: mode tests and negative tests.
- Broker: live grant, revoke, crash, and race tests.

Do not delete Python code because the Rust code compiles. Delete it when the parity gate is green.

## Versioning

| Version | Meaning |
|---|---|
| `0.1` | Skeleton and documentation |
| `0.2` | Core and CLI parity |
| `0.3` | Home access modes |
| `0.4` | MCP parity |
| `0.5` | Live grant broker |
| `0.6` | Rust input helpers |
| `0.7` | Rust AX bridge or a recorded sidecar decision |
| `1.0` | Release gate, security review, and compatibility matrix |

## Risks

| Risk | Mitigation |
|---|---|
| A rewrite introduces behavior drift | Use the Python suite as a black-box oracle and gate each phase |
| The MCP surface is large | Port by domain and keep the schema identical |
| FUSE adds latency and failure modes | Measure before making it the default; keep the static mount path |
| AT-SPI in Rust is incomplete | Keep the Python sidecar until parity is proven |
| The broker becomes a privileged helper | Run it as the user, use `fuser` and `fusermount3`, never give the sandbox mount privileges |
| Dependencies add unsafe code | Review and minimize dependencies; use `cargo geiger`, `cargo deny`, and `cargo audit` |
| A refactor hides security regressions | Require negative tests for every grant, path, and socket rule |
| The tool schema changes during the port | Freeze the schema at Phase 3 and version changes after that |

## Definition of done for 1.0

- All parity gates pass.
- Every first-party crate has `#![forbid(unsafe_code)]`.
- Every external process goes through a typed adapter.
- Every grant mode has positive and negative tests.
- Live grants work without a restart.
- The broker cannot be approved by the model.
- The Sway IPC socket, helper sockets, and policy file are protected by permissions and peer checks.
- CI passes on stable Rust and the supported distributions.
- The release has a security review and a compatibility matrix.
- The documentation matches the shipped behavior.

## Open decisions

- Keep the hand-rolled MCP JSON-RPC or move to `rmcp` after Phase 3.
- Keep the Python AX sidecar or finish the Rust `atspi` port.
- Use `openat2` directly or use `cap-std` for directory handles.
- Add `schemars` for tool schema generation or keep hand-written schemas.
- Decide the supported distribution list for the 1.0 compatibility matrix.
