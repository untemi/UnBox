# UnBox agent instructions

## Project

UnBox 2.0 is a single-binary headless Wayland compositor and Linux kernel
sandbox exposed over CLI and MCP. The workspace version in `Cargo.toml` is the
single source of truth and must match `unbox --version`, `docs/MCP.md`, and
`docs/RELEASE.md`.

## Layout

| Path | Responsibility |
|---|---|
| `crates/unbox-core` | Pure domain types: `Resolution`, `MountMode`, `MountSpec`, `SandboxPolicy`, `SessionState`, RPC messages, typed errors. No OS/process/Wayland/MCP code. |
| `crates/unbox-sys` | The only crate with `unsafe`: `pivot_root`, `set_pdeathsig`, `set_no_new_privs`, `seccomp_load`, `drop_all_caps`, `fork_single_threaded`, `waitpid`, and optional `create_headless_gles_renderer`. |
| `crates/unbox-sandbox` | Built-in Linux kernel sandbox: namespaces, `pivot_root`, `--ro`/`--cow`/`--rw` + write guards, Landlock LSM, cBPF seccomp filter, rlimits. |
| `crates/unbox-compositor` | Embedded headless Smithay Wayland compositor (headless GLES + dmabuf with Pixman CPU fallback), pure-Rust capture/overlays, keycode mapping, host-only Unix RPC daemon, session lifecycle. |
| `crates/unbox-mcp` | Stdio JSON-RPC 2.0 MCP server with 10 tools. |
| `crates/unbox` | Single-binary CLI (`start`, `stop`, `status`, `exec`, `windows`, `shot`, `doctor`, `mcp`, plus hidden `internal-daemon`, `internal-sandbox`, `internal-probe-userns`). |

## Build and check

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Release and install

Use release builds for installed binaries.

```sh
cargo build --release --workspace --locked
cargo install --path crates/unbox --locked --force
```

Remove `target/` when an install or release build is complete so no build
artifacts remain in the repository.

## Docs

Update documentation in the same change as any behavior change:

- `README.md`: overview, install, usage.
- `docs/MCP.md`: tool count (10), schemas, arguments, defaults, errors.
- `docs/ARCHITECTURE.md`: crate graph, compositor and sandbox data flow.
- `docs/SAFETY.md`: threat model, kernel layers, write guards, residual risks.
- `docs/RELEASE.md`: version and changelog.

## Rules

- No app-specific hardcoding. Do not add special cases for named applications.
- Keep `#![forbid(unsafe_code)]` on every first-party crate except `unbox-sys`.
- Keep the dependency direction a tree. No library depends on a binary.
- Keep security policy human-declared only. Never add an MCP tool that widens
  host mounts, enables network, or disables the sandbox.
- Prefer targeted edits and avoid em dashes in prose.
