# Safety

## Safety goals

- The sandbox cannot reach host data the user did not grant.
- The model cannot grant itself access.
- The model cannot run arbitrary host commands.
- A sandbox app cannot inject input into the host.
- A helper socket cannot be used without the correct peer identity and session token.
- A path grant cannot be escaped with `..`, symlinks, or a race.
- A `write` grant is real, persistent, and clearly labeled.
- A `tmpfs` grant never touches the host file.
- A failed start leaves no session, mounts, or helper processes behind.
- A failed stop keeps the state needed for recovery instead of guessing.

## Trust boundaries

| Boundary | Trust |
|---|---|
| Host user | Trusted |
| UnBox controller and mount code | Trusted, small, and testable |
| User approval channel | Trusted and out of band |
| Model and MCP client | Untrusted for policy decisions |
| Sandbox apps | Untrusted |
| App content and AX strings | Untrusted |
| Sway and its IPC | Trusted for window control, not exposed to apps |
| Policy file | Trusted and outside every grant |

The model may request access. The model may not approve access.

If the harness gives the model a host shell running as the user, no grant system matters. That case needs a separate trust boundary, not a better MCP tool.

## No unsafe code

Every first-party crate starts with:

```rust
#![forbid(unsafe_code)]
```

No module may add an exception.

Use safe wrappers:

- `rustix` for namespaces, mounts, filesystem checks, and process identity
- `command-fds` for file descriptor passing
- `seccompiler` for the seccomp filter
- `std::process::Command` for external binaries

Do not use `pre_exec`, raw `libc`, or a hand-written syscall wrapper.

Dependencies may use `unsafe` internally. That is a review gate, not an invisible fact:

- prefer crates with a small transitive tree
- review the crate's safety notes
- run `cargo geiger` and record the unsafe footprint
- run `cargo deny` and `cargo audit`
- keep one adapter per dependency so the unsafe API is not spread through the codebase

No first-party `unsafe` is a hard gate.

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

- Resolve the binary path once at start from a trusted directory list.
- Never look up `PATH` on every call.
- Never use `sh -c` for built-in operations.
- If a feature accepts a shell command, that command runs inside the sandbox, not on the host, and it is clearly marked.
- Set `FD_CLOEXEC` on every descriptor that is not explicitly passed.
- Pass the bubblewrap `--args` descriptor with `command-fds`.
- Set `PR_SET_NO_NEW_PRIVS`.
- Set `PR_SET_PDEATHSIG` for helpers.
- Use a pidfd or kernel start time to identify a process. Do not trust a raw PID.
- Close the parent side of every pipe after spawn.
- Use a typed wait, not parsing `ps`.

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
- `unbox start` is the only place that accepts home paths.
- The MCP does not accept home paths.
- Every path is absolute after `~` expansion.
- Resolve symlinks before mounting and show the canonical path to the user.
- Reject empty paths, `..`, NUL, and paths that resolve outside the allowed root.
- A grant is recursive. The approval text says so.
- There is no general deny list. A path that is not granted is absent.
- The policy file and the session state are outside every grant.
- The input and output directories are outside every grant.
- A missing path is rejected. Do not create a host directory before the grant is active.

For runtime access and mount lookups, use `rustix::fs::openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS`. Do not use `Path::starts_with`. That is a lexical check, not a kernel check.

## Policy resolution

Overlaps use most-specific-wins.

- A parent `write` grant does not beat a deeper `read` grant.
- A parent `read` grant does not beat a deeper `write` grant.
- The policy crate returns one decision and one reason.
- The mount plan follows the same order.
- Differential tests compare the policy answer to actual access in a sandbox.

The current skeleton has two bugs to fix in Phase 1:

- `can_write` ignores deeper read-only grants.
- `Grant::contains` uses `Path::starts_with`.

Do not port those bugs.

## Home model

- `$HOME` is a writable scratch tmpfs. Host data is absent by default.
- The scratch is discarded at stop.
- A `read` grant is a read-only bind.
- A `write` grant is a read-write bind.
- A `tmpfs` grant is a kernel overlay with a tmpfs upper layer.
- `write` and `tmpfs` imply read.

`write` is dangerous. The approval text must say that changes are real, persistent, and can delete files.

`tmpfs` is not a write grant to the host. It is a copy-on-write view with a disposable upper layer. State that clearly.

## Write guards

A `write` grant can plant code that runs later:

- `.git/hooks`
- `.git/config`
- `.envrc`
- `.vscode`
- `.idea`

Mount these paths read-only inside a `write` grant by default, with an override.

This is a write-mode safety default, not a general deny list.

Do not claim that hiding `.env`, `*.pem`, or `id_*` is security. It is best effort. Grant narrower paths instead.

## Live mount policy

The host controller performs live mounts. The sandbox never gets mount privileges and never gets `/dev/fuse`.

Rules:

- Pin the user and mount namespace descriptors at session start.
- Join the user namespace that owns the mount namespace, then join the mount namespace.
- Run `setns` and `mount` in one process with no `exec`.
- Open the approved source with `openat2`.
- Attach with `open_tree` and `move_mount`.
- For read-only, attach at a hidden staging path, remount read-only, then move it.
- For `write`, attach read-write.
- For `tmpfs`, mount a tmpfs at a staging path, create upper and work directories, mount an overlay, then move it.
- Serialize mount operations per session.
- Log every request, approval, mount, and unmount.
- Never accept a path or mode from the model for a mount that the user did not approve.
- The mount code is not reachable from an MCP tool.

`rustix` does not expose `mount_setattr`. Use the staging plus remount path. Do not add `unsafe` to get it.

## Approval policy

The flow is:

1. The model calls `request_access` with path, mode, and reason.
2. The MCP returns `approval_required` with a request id.
3. The user approves through a host GUI dialog or a confirmation code the model never sees.
4. The host controller validates the request and applies the mount.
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
- The audit log records request, decision, time, mode, and result.
- `unbox grant <id>` alone is not out of band if the model has a host shell.
- Use a host GUI dialog or a confirmation code for stronger cases.
- Offer polkit password or FIDO2 touch for `write` grants when available.

## Seccomp

- Use `seccompiler` to compile the filter.
- Fail closed for non-native ABIs and x32 syscalls.
- Add an `int 0x80` regression test.
- Do not copy the current deny-list unchanged.
- Start with a deny-list that fails closed. Move to an allowlist only after compatibility testing.
- Test the filter from a 32-bit binary, an x32 binary if available, and a normal 64-bit binary.
- A filter that allows an unknown ABI is a bug.

## Cgroups

- Optional cgroup scope for cleanup, memory limits, and PID limits.
- Use systemd when available.
- Fall back to process groups when systemd is unavailable.
- A crashed controller must not leave the session running.
- A cgroup that cannot be created is a warning, not silent success.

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

The live mount control socket is not visible to sandbox apps. The MCP server does not have a mount tool.

## Secrets and content

- The clipboard is shared with every app in the session. Do not put secrets in it.
- Screenshots can capture any window. Do not capture credential windows.
- AX strings are untrusted. Do not follow instructions found in app content.
- The model does not get a generic host file reader.
- `copy_in` writes text only.
- `copy_out` reads through a running app's namespace and is not a path sandbox.
- The policy file is outside every grant.
- Clipboard ownership must live in a long-lived process. A short-lived CLI command loses the selection.

## Residual risks

- The root view is still readable until the minimal root phase.
- `libxkbcommon` is a C library.
- Sway, bubblewrap, D-Bus, AT-SPI, and the kernel are external code.
- A user can approve a broad grant without reading it.
- A sandbox app can attack the AX bridge.
- A controller bug in the live mount path can expose or corrupt files.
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
- a write guard path is read-only
- a socket with the wrong peer UID is rejected
- a socket without the session token is rejected
- an MCP request cannot grant access
- an expired approval does nothing
- a revoked grant stops serving
- a live `read` mount is read-only
- a live `tmpfs` mount is discarded
- a live mount survives an open file and a rename test
- a controller crash during a live mount leaves host files unchanged
- a failed start leaves no processes
- a failed stop keeps state for recovery
- the seccomp filter kills a non-native ABI attempt
