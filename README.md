# UnBox

Rust rewrite skeleton for `agent-sandbox`. This is the main UnBox repository. Nothing runs yet. This tree exists to settle the structure before porting behavior.

The Python implementation in the `agent-sandbox` repository stays as the reference until each Rust slice passes the same tests.

## Documentation

Read [docs/PLAN.md](docs/PLAN.md) first. The full set:

- [Plan](docs/PLAN.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Safety](docs/SAFETY.md)
- [Home access](docs/HOME_ACCESS.md)
- [Testing](docs/TESTING.md)
- [Dependencies](docs/DEPENDENCIES.md)

## Layout

| Crate | Responsibility | Old code |
|---|---|---|
| `unbox-core` | Session state, paths, grants, resolution, shared errors | `agent-sandbox` state and helpers |
| `unbox-sway` | Sway IPC, window tree, events, launch verification | `agent-sandbox` and `compute-use-mcp` Sway code |
| `unbox-input` | Virtual pointer and keyboard clients | `src/vptr.c`, `src/vkey.c` |
| `unbox-mcp` | MCP JSON-RPC server, tool registry, tool handlers | `compute-use-mcp` |
| `unbox-cli` | `unbox` command-line tool | `agent-sandbox` CLI |
| `unbox-broker` | Live-grant FUSE broker and policy | New code for the home access modes |
| `unbox-ax` | AT-SPI bridge | `axbridge.py` |

## Rules

- Keep files small. Split by domain, not by type. Treat 500 lines as a warning, not a target.
- Put reusable behavior in library crates. Binaries only parse arguments and call libraries.
- Use typed errors. Do not add string-prefix error handling.
- Every first-party crate uses `#![forbid(unsafe_code)]`. Do not add `unsafe`. If a feature seems to need it, redesign or use a safe dependency.
- Test the binaries through the MCP and CLI interfaces. Do not rewrite the Python test suite first.
- No `unwrap` in library code outside tests.
- Add packages with `cargo add -p <crate> <package>`. Do not hand-edit dependency versions.
- Refresh the lockfile with `cargo update`. The workspace uses the installed Rust toolchain; there is no fixed MSRV.

## Migration order

1. `unbox-core` and `unbox-cli` for `start`, `stop`, `status`, `exec`, `windows`, and `shot`.
2. Home access modes in core and CLI.
3. `unbox-mcp` with the same tool schemas and the new access modes.
4. `unbox-broker` for live grants.
5. `unbox-input`, replacing the C helpers.
6. `unbox-ax`, or keep the Python bridge as a sidecar.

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
cargo run -p unbox-cli -- --help
cargo run -p unbox-mcp
```

`unbox-mcp` currently answers `initialize` and `tools/list` with one placeholder tool. Every other call returns `not implemented`.
