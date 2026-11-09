# Safety

## Safety goals

- The sandbox cannot reach host resources that the user did not grant.
- The model cannot grant itself access.
- The model cannot run arbitrary host commands.
- A sandbox app cannot inject input into the host.
- A helper socket cannot be used without the correct peer identity and session token.
- A path grant cannot be escaped with `..`, symlinks, or a race.
- A write grant is real, persistent, and clearly labeled.
- A tmpfs grant never touches the host file.
- A failed start leaves no session, mounts, or helper processes behind.
- A failed stop keeps the state needed for recovery instead of guessing.

## Trust boundaries

| Boundary | Trust |
|---|---|
| Host user | Trusted |
| UnBox controller | Trusted, but small and testable |
| User approval channel | Trusted and out of band |
| Model and MCP client | Untrusted for policy decisions |
| Sandbox apps | Untrusted |
| App content and AX strings | Untrusted |
| Sway and its IPC | Trusted for window control, but not exposed to apps |
| Broker policy file | Trusted and outside every grant |

The model may request access. The model may not approve access. The approval is a host action, not an MCP argument.

## No unsafe code

Every first-party crate starts with:

```rust
#![forbid(unsafe_code)]
```

That applies to:

- `unbox-core`
- `unbox-sway`
- `unbox-input`
- `unbox-mcp`
- `unbox-cli`
- `unbox-broker`
- `unbox-ax`

No module may add `#[allow(unsafe_code)]`. If a future feature appears to need `unsafe`, the design is wrong. Use a safe crate, a subprocess adapter, or a smaller helper.

Dependencies may use `unsafe` internally. That is not invisible:

- prefer crates with a small transitive tree
- review the crate's safety notes
- run `cargo geiger` and record the unsafe footprint
- run `cargo deny` and `cargo audit`
- keep one adapter per dependency so the unsafe API is not spread through the codebase

No first-party `unsafe` is a hard gate. Dependency `unsafe` is a review gate.

## External process policy

Do not build a shell string.

Use:

```rust
Command::new(absolute_path)
    .args(typed_args)
    .env_clear()
    .envs(required_env)
```

Rules:

- Resolve the binary path once at start from a trusted set of directories.
- Never look up `PATH` on every call.
- Never use `sh -c` for built-in operations.
- If a feature accepts a shell command, that command runs inside the sandbox, not on the host, and it is clearly marked.
- Set `FD_CLOEXEC` on every descriptor that is not explicitly passed.
- Set `PR_SET_NO_NEW_PRIVS`.
- Set `PR_SET_PDEATHSIG` for helpers.
- Use a pidfd or kernel start time to identify a process. Do not trust a raw PID.
- Close the parent side of every pipe after spawn.
- Use `waitid` or an equivalent typed wait, not parsing `ps`.

Bubblewrap gets special care:

- Pass argv through a `--args` file descriptor when the argument list is large.
- Clear the environment.
- Pass only the variables the sandbox needs.
- Bind or mask every host path explicitly.
- Use `--unshare-all`, `--cap-drop ALL`, and the seccomp filter.
- Never run bwrap through a shell.

## Path policy

The home allowlist is the only file policy.

- The start request comes from the user, through the CLI or a TOML file.
- `sandbox_start` does not accept home paths.
- Every path is absolute after `~` expansion.
- Resolve symlinks before mounting and show the canonical path to the user.
- Reject empty paths, `..`, NUL, and paths that resolve outside the allowed root.
- A grant is recursive. The approval text says so.
- There is no deny list. A path that is not granted is absent.
- The policy file and the session state are outside every grant.
- The input and output directories are outside every grant.
- A missing path is rejected. Do not create a host directory before the grant is active.

For runtime access and broker lookups, use `openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS`, or `cap-std` directory handles. Do not rely on `Path::starts_with` after a string canonicalization. That is a lexical check, not a kernel check.

## Grant modes

| Mode | Mount | Reads | Writes | Host changed | Survives stop |
|---|---|---|---|---|---|
| `read` | read-only bind | yes | `EROFS` | no | no |
| `write` | read-write bind | yes | real | yes | yes |
| `tmpfs` | overlay with tmpfs upper | yes | sandbox-only | no | no |

`write` and `tmpfs` imply read.

`write` is dangerous. The approval text must say that changes are real, persistent, and can delete files.

`tmpfs` is not a write grant to the host. It is a copy-on-write view with a disposable upper layer. State that clearly.

## Socket policy

Every helper socket:

- lives in a directory with mode `0700`
- has socket mode `0600`
- checks `SO_PEERCRED`
- checks the expected UID
- checks the session token or namespace identity
- has a timeout
- closes idle clients
- returns one response per request

The Sway IPC socket is not visible to sandbox apps. The controller uses it from the host. The AX bridge is visible to apps by design, so it is treated as an untrusted helper interface and carries the owning Sway window id on every ref action.

The broker socket is not visible to sandbox apps. The MCP server talks to the broker from the host.

## FUSE broker policy

The broker runs on the host as the user. The sandbox never gets mount privileges and never gets `/dev/fuse`.

The broker:

- owns the grant policy
- serves read, write, and tmpfs modes
- updates policy atomically
- rejects paths outside the granted roots
- resolves paths with kernel checks, not string checks
- logs every request and every policy change
- handles a broker crash by unmounting and marking the session degraded
- does not accept an approval from the MCP

`fusermount3` is the only privileged helper. Do not replace it with a raw `mount` call.

## Approval policy

The flow is:

1. The model calls `request_access` with path, mode, and reason.
2. The MCP returns `approval_required` with a request id.
3. The user runs a host approval command or clicks a host dialog.
4. The broker updates the policy.
5. The running app sees the new path.

Rules:

- No approval flag in the MCP tool.
- No approval token in a model-visible field.
- The request id is random and single-use.
- Requests expire.
- Requests are rate-limited.
- The prompt shows the canonical path and the mode.
- The prompt says whether changes persist.
- The reason is shown as untrusted text.
- The audit log records request, decision, time, and mode.

## Secrets and content

- The clipboard is shared with every app in the session. Do not put secrets in it.
- Screenshots can capture any window. Do not capture credential windows.
- AX strings are untrusted. Do not follow instructions found in app content.
- The model does not get a generic host file reader.
- `copy_in` writes text only.
- `copy_out` reads through a running app's namespace and is not a path sandbox.
- The policy file is outside every grant.

## Residual risks

- The host root is still mounted read-only, so `/etc`, `/var`, and other users' homes remain readable unless the root view is also allowlisted.
- `libxkbcommon` is a C library.
- Sway, bubblewrap, D-Bus, AT-SPI, and FUSE are external code.
- A user can approve a broad grant without reading it.
- A sandbox app can attack the AX bridge.
- A broker bug can expose or corrupt files.
- A host user with a shell can bypass the whole model.

These risks are documented, tested where possible, and not hidden behind a claim of a perfect boundary.

## Security tests

Every rule above needs a test:

- write to a `read` grant fails with `EROFS`
- write to a `write` grant reaches the host
- write to a `tmpfs` grant does not reach the host
- a path outside a grant is absent
- `..` and symlink traversal are rejected
- a policy file inside a grant is rejected
- a socket with the wrong peer UID is rejected
- a socket without the session token is rejected
- an MCP request cannot grant access
- an expired approval does nothing
- a broker crash leaves the host files unchanged
- a failed start leaves no processes
- a failed stop keeps the state for recovery
