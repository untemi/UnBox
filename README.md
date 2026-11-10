# UnBox

UnBox is the Rust rewrite of `agent-sandbox`. It runs a headless Sway
session inside bubblewrap, controls windows and applications, reads the
accessibility tree, sends pointer and keyboard input, shares files and the
clipboard, and applies user-approved host grants without restarting the
sandbox.

The Python implementation in `agent-sandbox` is the oracle and stays archived
for parity checks. The migration record is in [docs/MIGRATION.md](docs/MIGRATION.md).

## Documentation

- [Plan](docs/PLAN.md)
- [Implementation checklist](docs/CHECKLIST.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Safety](docs/SAFETY.md)
- [Home access](docs/HOME_ACCESS.md)
- [Testing](docs/TESTING.md)
- [MCP tools](docs/MCP.md)
- [Dependencies](docs/DEPENDENCIES.md)
- [Compatibility](docs/COMPATIBILITY.md)
- [Packaging](docs/PACKAGING.md)
- [Release](docs/RELEASE.md)
- [Security review](docs/SECURITY-REVIEW.md)
- [Migration](docs/MIGRATION.md)

## Layout

| Crate | Responsibility |
|---|---|
| `unbox-core` | Policy, grants, state, paths, shared errors |
| `unbox-platform` | Bubblewrap, session lifecycle, live mounts, seccomp, Sway IPC, AX client, input, capture, requests, audit |
| `unbox-mcp` | MCP JSON-RPC server, tool schemas, tool handlers |
| `unbox-sys` | The only crate with `unsafe`: `open_tree`, `move_mount`, `NS_GET_USERNS` |
| `unbox-approval` | GTK4 approval dialog, separate binary |
| `unbox` | CLI, `mcp` subcommand, hidden grant helper |

Both binaries must be built together so the approval dialog sits next to the
CLI:

```sh
cargo build --workspace
```

## Commands

```text
unbox start
unbox restart
unbox stop
unbox status
unbox exec
unbox windows
unbox shot
unbox grant
unbox doctor
unbox mcp
unbox internal-grant   (hidden, used by the grant helper)
unbox script           (hidden, oracle compatibility)
```

`unbox mcp` exposes 32 tools:

- lifecycle: `sandbox_status`, `sandbox_start`, `sandbox_attach`,
  `sandbox_restart`, `sandbox_stop`, `resolution`, `sandbox_exec`,
  `sandbox_log`
- observe: `windows`, `wait_window`, `wait`, `observe`, `screenshot`
- windows and apps: `window`, `app`
- input: `move`, `click`, `scroll`, `drag`, `stroke`, `type`, `key`, `hotkey`,
  `releasekeys`
- files and clipboard: `copy_in`, `copy_out`, `clipboard`
- control: `set_value`, `run`, `guide`
- access: `grants`, `request_access`

`observe` returns an accessibility tree with stable refs. `type`, `click`, and
`set_value` accept those refs. When an application has no accessibility tree,
`observe` falls back to an image unless `image=none` is set.

`sandbox_restart` changes flags such as `allow_32bit`, `gpu`, and `net` while
preserving every grant already approved in the session. `sandbox_exec` with
`capture: true` returns stdout, stderr, and the exit code, and stops the
command at `timeout_ms`.

Host access is the only user-gated part. `request_access` opens a modal
Approve/Deny dialog, and only the user can click Approve. The agent cannot
approve through a command, input injection, a namespace tool, or the dialog.
Write grants keep hooks, editor tasks, and direnv read-only unless the caller
explicitly disables the guards, which produces a warning.

## Rules

- Keep files small. Split by domain, not by type.
- Put reusable behavior in library crates. The binary parses arguments and calls libraries.
- Use typed errors.
- Every first-party crate uses `#![forbid(unsafe_code)]`, except `unbox-sys`.
  Its reviewed syscall wrappers are the only `unsafe` in the workspace.
- Test the binaries through the MCP and CLI interfaces.
- No `unwrap` in library code outside tests.
- No FUSE broker. Live grants use kernel bind mounts.

## Build and test

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p unbox -- doctor
```

The test suite starts real headless Sway sessions for CLI, MCP, input, AX, and
escape tests. Tests skip when `bwrap`, `sway`, `zenity`, `foot`, or Python GI
is unavailable.

The workspace uses the installed stable Rust toolchain. The current compiler
is 1.99.1 and the edition is 2024. There is no fixed MSRV.

Add packages only with cargo:

```sh
cargo add -p unbox-core some-package
cargo update
```
