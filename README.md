# UnBox

Rust rewrite of `agent-sandbox`. This is the main UnBox repository. The
controller is working: sandbox lifecycle, Sway control, screenshots, pointer and
keyboard input, clipboard, and user-approved live grants. The accessibility
bridge is still a placeholder.

The Python implementation in the `agent-sandbox` repository stays as the reference until each parity gate passes.

## Documentation

Read [docs/PLAN.md](docs/PLAN.md) first. The full set:

- [Plan](docs/PLAN.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Safety](docs/SAFETY.md)
- [Home access](docs/HOME_ACCESS.md)
- [Testing](docs/TESTING.md)
- [MCP tools](docs/MCP.md)
- [Dependencies](docs/DEPENDENCIES.md)

## Target layout

| Crate | Responsibility |
|---|---|
| `unbox-core` | Policy, grants, state, paths, shared errors |
| `unbox-platform` | Bubblewrap, session lifecycle, live mounts, seccomp, Sway IPC, requests, audit |
| `unbox-mcp` | MCP JSON-RPC server, tool schemas, tool handlers |
| `unbox-sys` | The only crate with `unsafe`: `open_tree`, `move_mount`, `NS_GET_USERNS` |
| `unbox-approval` | GTK4 approval dialog, separate binary |
| `unbox` | CLI, `mcp` subcommand, hidden grant helper |

One binary:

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

The workspace uses the six-crate layout. `start`, `stop`, `status`, `exec`,
`windows`, `shot`, live `read`/`write`/`tmpfs` grants, the GTK4 approval
dialog, and the MCP control surface work against a real headless Sway. Pointer
and keyboard input use the sandbox Wayland protocols. AX trees are not
implemented. Firefox, Chromium, Electron, and Flatpak are untested.

Build the whole workspace so the approval dialog is built next to the CLI:

```sh
cargo build --workspace
```

## Rules

- Keep files small. Split by domain, not by type. Treat 500 lines as a warning, not a target.
- Put reusable behavior in library crates. The binary parses arguments and calls libraries.
- Use typed errors. Do not add string-prefix error handling.
- Every first-party crate uses `#![forbid(unsafe_code)]`, except `unbox-sys`.
  Its three reviewed syscall wrappers are the only `unsafe` in the workspace.
  If another feature seems to need `unsafe`, redesign or use a safe dependency.
- Test the binaries through the MCP and CLI interfaces. Do not rewrite the Python test suite first.
- No `unwrap` in library code outside tests.
- Add packages with `cargo add -p <crate> <package>`. Do not hand-edit dependency versions.
- Refresh the lockfile with `cargo update`. The workspace uses the installed Rust toolchain; there is no fixed MSRV.
- No FUSE broker. Live grants use kernel bind mounts.

## Migration order

1. Freeze the Python version as the oracle, write the threat model, and add `unbox doctor`.
2. `unbox-core` policy plus CLI, with static `read`, `tmpfs`, and `write` modes.
3. Rust controller under the Python MCP, with live grants through kernel bind mounts.
4. Rust MCP parity with the Python suites.
5. Rust input, replacing the C helpers.
6. Rust AX bridge or a recorded sidecar decision.
7. Hardening, packaging, CI, and release.

## Toolchain and dependencies

The workspace uses the installed Rust toolchain. The current compiler is 1.99.1 and the edition is 2024.

There is no fixed MSRV. Cargo resolves packages against the installed toolchain, so a low `rust-version` cannot hold packages back.

Add packages only with cargo:

```sh
cargo add -p unbox-core some-package
cargo update
```

Do not hand-edit dependency versions. The workspace uses caret ranges. Cargo resolves them into `Cargo.lock`, and `cargo update` refreshes that file to the latest compatible versions.

Update the compiler with `rustup update stable`.

## Commands

```sh
cargo update
cargo check
cargo fmt --check
cargo test
cargo run -p unbox -- --help
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"review","version":"1"}}}' | cargo run -p unbox -- mcp
```

`unbox mcp` exposes the sandbox control surface:

- lifecycle: `sandbox_start`, `sandbox_stop`, `sandbox_status`, `resolution`,
  `sandbox_log`
- run and apps: `sandbox_exec`, `app`, `windows`, `wait_window`, `wait`,
  `window`
- observe: `observe`, `screenshot`
- input: `move`, `click`, `scroll`, `drag`, `stroke`, `type`, `key`, `hotkey`,
  `releasekeys`
- files and clipboard: `copy_in`, `copy_out`, `clipboard`
- access: `grants`, `request_access`
- docs: `guide`

Host access is the only user-gated part: `request_access` opens the approval
dialog and only the user can click Approve.
