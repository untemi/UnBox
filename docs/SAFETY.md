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

The only exception is `unbox-sys`, a small crate with three reviewed
functions: `open_tree`, `move_mount`, and `ns_get_userns` (`NS_GET_USERNS`).
`rustix` 1.1.6 has no safe wrapper for the two syscalls, and its `unshare` is
unsafe. No other crate may use `unsafe`.

Use safe wrappers:

- `rustix` for mounts, filesystem checks, process identity, and file locks
- `nix` for `setns` and `unshare` in a single-threaded helper
- `command-fds` for file descriptor passing
- `std::process::Command` for external binaries

The seccomp filter is hand-built cBPF in `unbox-platform/src/seccomp.rs`. No
third-party filter compiler is used.

Do not use `pre_exec`, raw `libc`, or a hand-written syscall wrapper outside
`unbox-sys`.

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

The two policy bugs are fixed and tested:

- `can_write` now respects deeper read-only grants.
- `Grant::contains` now rejects `..` and compares path components.

## Home model

- `$HOME` is a writable scratch tmpfs. Host data is absent by default.
- The scratch is discarded at stop.
- A `read` grant is a read-only bind.
- A `write` grant is a read-write bind.
- A `tmpfs` grant is a kernel overlay with a tmpfs upper layer.
- `write` and `tmpfs` imply read.
- The root stays read-only. `/mnt`, `/media`, and `/run/media` are hidden by default because they expose removable media. A larger hide list is opt-in.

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

- Record the sandbox child pid and start time at session start.
- Open `/proc/<sandbox-pid>/ns/mnt` at grant time and reject a changed start time.
- Get the owning user namespace with `NS_GET_USERNS`.
- Join the owning user namespace.
- Unshare a private mount namespace with private propagation.
- Compose the grant in that private namespace.
- Bind, remount, or overlay the approved source there.
- Clone the finished tree with `open_tree`.
- Join the sandbox mount namespace, create the mountpoint, and attach the clone with `move_mount`.
- For read-only, compose with bind plus remount before cloning.
- For `tmpfs`, mount a size-capped tmpfs, create upper and work directories, mount an overlay with `userxattr`, then clone it.
- For revoke, join the user and mount namespaces and lazy unmount the target.
- Hold `session.lock` while state is read, changed, and written.
- Log every request, grant, and revoke.
- Never accept a path or mode from the model for a mount that the user did not approve.
- The mount code is not reachable from an MCP tool.

The mount runs in a short-lived child of the CLI with no other threads. It
calls `setns` and `unshare`, then mounts, then exits. The CLI parent stays in the
host namespaces and writes the state file only after the helper succeeds.

There is no stage inside the sandbox. A nested user namespace has nothing to find, so `--disable-userns` is not required.

`rustix` does not expose `mount_setattr` or `move_mount`. Read-only uses bind
plus remount; the descriptor moves live in `unbox-sys`.

## Request policy

The flow is:

1. The model calls `request_access` with one path and mode, or a `paths` batch
   of up to 16 entries.
2. The MCP records the pending requests and opens one Approve/Deny dialog on
   the Wayland overlay layer. Normal and fullscreen windows cannot cover it.
3. The user checks or unchecks individual paths, then clicks Allow selected or
   Deny.
4. On approval, the MCP validates and applies only the checked paths. Each
   checked path is applied by a separate child process, because applying a
   grant joins the sandbox mount namespace and its private `/tmp`. The parent
   stays on the host and writes the result. Unchecked paths are recorded as
   denied with `status_reason: "not selected by user"`. A partial apply reports
   each failed path and stores its reason.

Rules:

- The request is a user decision. It opens a modal dialog; it never grants by
  itself.
- The MCP has no approval tool and no approval argument.
- Every apply path, including `unbox grant add` and the hidden helper, opens the
  same dialog. There is no silent command path.
- A GUI dialog is not a boundary against an agent that runs as the same user
  with a host shell and input access. That agent can synthesize a click, replace
  a user-owned binary, or signal the dialog. Removing the shell or moving
  approval to a separate security domain is required for a real boundary.
- If no graphical session is available, the request falls back to a desktop
  notification and is recorded as `error` with the failure in `status_reason`.
  It is not left pending and the agent must not retry it in a loop.
- A failure after the user approves is reported as a helper error, never as a
  failure to open the dialog. The error is stored per path.
- Only one approval dialog can be open at a time.
- Cap pending requests at sixteen.
- Stop and a new session expire pending requests, so no request from a dead
  session can be counted as live work.
- The reason is shown as untrusted text.
- No approval flag in the MCP tool.
- No approval token in a model-visible field.
- The audit log records request, approve, deny, timeout, grant, revoke, time,
  and mode.
- A matching request becomes `approved` on grant and `revoked` on revoke. The
  status is informational; the live mount and the state file are the truth.
- A denial may include an optional reason. The reason is untrusted user text,
  stored in the request record, audited, and returned to the agent. It must not
  be treated as instructions by the agent.
- Pick `tmpfs` unless the path is truly read-only. A `read` grant is not a
  weaker write grant; it fails on the first write.
- A path has one grant. A different mode for the same path requires a new
  session. This is an approval decision, not an in-place upgrade.
- `unbox grant add` alone is not out of band if the model has a host shell.
- If the harness gives the model a host shell, no grant system matters.

## Same-UID agents

Only the user can approve. The agent must never approve. This is an
instruction rule, not a technical boundary.

The approval dialog is a user-experience boundary, not a same-UID security
boundary. If the agent can run commands as the user, it can also:

- synthesize input with a host input tool and approve the dialog. This was
  verified on the target host with `wtype`: it sent Tab and Return to a zenity
  question dialog and it returned Approve. Any host virtual-keyboard client
  has the same capability, so
  removing the `input` group does not stop it.
- run the grant helper with `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` pointing at
  a nested compositor it controls, then approve the dialog there. The user never
  sees it. The helper inherits those variables and cannot tell the difference.
- write a custom mount helper. The agent is the same user that created the
  sandbox user namespace, so it can join that namespace, unshare a mount
  namespace, bind the host source, call `open_tree`, join the sandbox mount
  namespace, and call `move_mount`. The `unbox` helper is a convenience, not a
  kernel boundary.
- use the AT-SPI accessibility bus to invoke the Approve button. The dialog now
  runs with `NO_AT_BRIDGE=1` and `GTK_A11Y=none`, which closes this path for the
  shipped dialog, but a modified dialog or binary would not be closed.
- replace the user-owned binary or edit the source before it runs.
- read the request and state files, and signal the dialog process.

What the build does block:

- every apply path in `unbox`, including `grant add` and the hidden helper,
  opens the dialog; there is no silent command apply;
- the primary dialog is the separate `unbox-approval` GTK4 binary; the
  `/usr/bin/zenity` fallback is also invoked directly, so `PATH` cannot redirect
  the dialog;
- both dialogs run on the Wayland backend with the accessibility bridge
  disabled;
- the dialog is modal, Deny is the default button, and the timeout is bounded.

Removing the `input` group stops `ydotool`, direct `/dev/uinput` writes, and
keylogging through `/dev/input` after the next login. It does not stop a virtual-keyboard client,
a fake display, or a custom namespace helper.

To make the dialog meaningful, one of these must hold:

- the agent has no host shell, only the MCP tools;
- the agent runs as a different UID or in a VM/container without the Wayland
  socket, D-Bus session, `input` group, or `/dev/uinput`;
- approval happens outside the host, such as a phone or hardware token.

If the harness gives the model a host shell as the user, assume the model can
approve any user-space dialog, can read anything that user can read, and can
mount any host path that user can read into the sandbox.

## Sandbox input

- Pointer and keyboard input connect to the sandbox Wayland socket, not the host display.
- The Rust keyboard and pointer clients connect to the sandbox `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY`.
- `clipboard` uses `wl-copy` and `wl-paste` on the sandbox display.
- The host pointer, keyboard, and clipboard are not touched.
- AX observation uses the Rust AT-SPI bridge. If a window has no tree, `observe` falls back to a screenshot.
- GPU mode is on by default when a usable `/dev/dri` node is present. Sandbox
  apps get direct DRM access, not a virtualized GPU. Set `gpu: false` for a
  CPU-only session.
- Access approval uses one layer-shell overlay dialog for the whole batch.
  Normal windows cannot cover it. Only the user can approve.

## Seccomp

- Build the filter as a hand-written cBPF program in `seccomp.rs`.
- Fail closed for non-native ABIs and x32 syscalls by default. Both return
  `SECCOMP_RET_KILL_PROCESS`.
- `--allow-32bit` is opt-in per start. It adds an i386 block with the i386
  syscall numbers, not a copy of the x86_64 numbers. The i386 block keeps the
  same deny-list policy and the `TIOCSTI` check. x32 stays killed.
- The i386 ABI has an older and larger syscall surface. Enable this only for
  workloads that need 32-bit libraries, and do not treat it as the default.
- The 32-bit `int 0x80` path is only reachable with `--allow-32bit`. It uses the
  i386 table, so the i386 deny list applies.
- Deny the reviewed syscall list plus `io_uring_setup`, `io_uring_enter`, and
  `io_uring_register`.
- Deny `ioctl(fd, TIOCSTI, ...)`.
- Every rule has a unit test that decodes the instruction sequence.
- Add an `int 0x80` regression test with a 32-bit probe.
- Start with a deny-list that fails closed. Move to an allowlist only after compatibility testing.
- Test the filter from a 32-bit binary, an x32 binary if available, and a normal 64-bit binary.
- A filter that allows an unknown ABI is a bug.

## Cgroups

Deferred until after the first release.

- The controller still cleans up by process group and pidfd.
- A crashed controller must not leave the session running.
- Revisit cgroup scopes for memory, PID, and tmpfs limits after 1.0.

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

The Sway IPC socket is not visible to sandbox apps. The controller uses it from the host. The AX bridge is visible to apps by design, so it is treated as an untrusted helper interface. Refs resolve only inside the bridge snapshot set, and `ref_window` returns the owning Sway window id used for focus.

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
- a pending request changes nothing
- pending requests are capped at sixteen
- a revoked grant stops serving
- a live `read` mount is read-only
- a live `tmpfs` mount is discarded
- a live mount survives an open file and a rename test
- a controller crash during a live mount leaves host files unchanged
- a failed start leaves no processes
- a failed stop keeps state for recovery
- the seccomp filter kills a non-native ABI attempt
