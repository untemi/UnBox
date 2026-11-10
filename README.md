# UnBox

Rust rewrite of `agent-sandbox`. This is the main UnBox repository. The workspace is still a skeleton, but the plan is locked.

The Python implementation in the `agent-sandbox` repository stays as the reference until each parity gate passes.

## Documentation

Read [docs/PLAN.md](docs/PLAN.md) first. The full set:

- [Plan](docs/PLAN.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Safety](docs/SAFETY.md)
- [Home access](docs/HOME_ACCESS.md)
- [Testing](docs/TESTING.md)
- [Dependencies](docs/DEPENDENCIES.md)

## Target layout

| Crate | Responsibility |
|---|---|
| `unbox-core` | Policy, grants, state, paths, mount plan, shared errors |
| `unbox-platform` | Bubblewrap, namespaces, live mounts, Sway IPC, Wayland input, capture, AX adapter |
| `unbox-mcp` | MCP JSON-RPC server, tool schemas, tool handlers |
| `unbox` | CLI, `mcp` subcommand, approval command |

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

The skeleton now uses the four-crate layout. The platform, MCP, and CLI behavior are still placeholders. Live grants, Sway control, input, and AX are not implemented yet.

## Rules

- Keep files small. Split by domain, not by type. Treat 500 lines as a warning, not a target.
- Put reusable behavior in library crates. The binary parses arguments and calls libraries.
- Use typed errors. Do not add string-prefix error handling.
- Every first-party crate uses `#![forbid(unsafe_code)]`. Do not add `unsafe`. If a feature seems to need it, redesign or use a safe dependency.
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

`unbox mcp` answers `initialize` and `tools/list` with `sandbox_status` and `grants`. Every other call returns `not implemented`.
