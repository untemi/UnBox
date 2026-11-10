# Plan

## Purpose

UnBox is the Rust rewrite of `agent-sandbox`. The goal is the same sandbox, the same MCP tools, and a stronger home access model, with smaller modules, typed interfaces, no first-party `unsafe`, kernel-enforced live grants, and tests that grow with the code.

The Python implementation stays in the `agent-sandbox` repository as the oracle until each parity gate passes.

## Status

The workspace is a skeleton.

- The workspace builds, formats, and tests in the target four-crate layout.
- `unbox mcp` answers `initialize` and `tools/list` with `sandbox_status` and `grants`.
- The `unbox` binary exposes `start`, `stop`, `status`, `exec`, `windows`, `shot`, `grant`, `doctor`, and `mcp`.
- The policy fixes and tests for most-specific-wins and component containment are in place.
- No sandbox lifecycle, Sway IPC, input, live grant, or AX behavior is implemented.

## Verified assumptions

- `rustix` 1.1.6 exposes safe wrappers for `open_tree`, `move_mount`, `mount`, `mount_bind`, `mount_remount`, `openat2`, and `setns` under the names `move_into_link_name_space` and `move_into_thread_name_spaces`.
- `rustix` 1.1.6 does not expose `mount_setattr`. Read-only composition uses a bind mount plus `mount_remount`.
- `fuser` 0.15 defaults to `libfuse`; `fuser` 0.18 defaults to no features. FUSE is removed either way.
- The skeleton policy had two real bugs: `can_write` ignored most-specific-wins, and `Grant::contains` used `Path::starts_with`. Both are fixed and tested.
- `command-fds` 0.3.3, `seccompiler` 0.5.0, and `schemars` 1.2.3 are available.
- The private namespace flow works on Arch: join the owning user namespace, unshare a private mount namespace, compose the grant, clone it with `open_tree`, join the sandbox mount namespace, and attach it with `move_mount`.
- The private namespace flow was tested with `read`, `write`, `tmpfs`, and a `write` grant with a read-only `hooks/` guard. The app saw the new paths without a restart, nested user namespaces stayed allowed, and the host mount table was not polluted.

## Not verified on this host

- Revocation under the private namespace flow.
- Inotify and git behavior on live grants.
- Overlay on btrfs, xfs, encrypted, or network filesystems.
- Firefox, Chromium, Electron, and Flatpak under the final sandbox arguments.
- `NS_GET_USERNS` from safe Rust. `rustix` has no wrapper, and `/proc/<bwrap-pid>/ns/user` is not the owning namespace. Phase 2 must choose the controller-created user namespace or a single reviewed ioctl exception.
- The seccomp `int 0x80` bypass is a known risk in the current filter. The Rust filter must prove it is closed.

## Locked decisions

### Home access

- `$HOME` is an empty writable scratch tmpfs. Host data is denied by default.
- Deny means host data is absent, not that apps cannot write config or cache. Writes to the scratch are discarded at stop.
- The user grants host folders at start.
- The user can grant more while the session is running.
- Modes:

| Mode | What it is | Host changed | Survives stop |
|---|---|---|---|
| `read` | read-only bind | no | no |
| `tmpfs` | kernel overlay with a tmpfs upper layer | no | no |
| `write` | read-write bind | yes | yes |

- `write` and `tmpfs` imply read.
- Everything not granted is absent. There is no general deny list.
- Grants are recursive. The approval text says so.
- A grant can target a file.
- A grant can use a sandbox alias, for example `~/Dev/proj` becomes `/work/proj`.
- Overlaps use most-specific-wins. The policy crate is the only source of truth.
- Path checks use `openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS`. No string `starts_with`.
- A missing path is rejected. Do not create a host directory before approval.
- The policy file, state file, and input/output paths are outside every grant.

### Write mode guards

A `write` grant can plant code that runs on the host later. By default, these paths are mounted read-only inside a `write` grant:

- `.git/hooks`
- `.git/config`
- `.envrc`
- `.vscode`
- `.idea`

This is a write-mode safety default, not a general deny list. It can be overridden per grant.

### Live grants

- No FUSE. No broker daemon. No stage inside the sandbox.
- Pin the user and mount namespace file descriptors at session start.
- The helper joins the user namespace that owns the mount namespace.
- The helper unshares a private mount namespace with private propagation.
- The helper composes the grant in that private namespace: bind, read-only remount, overlay, or guard paths.
- The helper clones the finished tree with `open_tree`.
- The helper joins the sandbox mount namespace and attaches the clone with `move_mount`.
- The running app sees the new path without a restart.
- The host mount table is not polluted.
- The sandbox never gets mount privileges. The host controller performs the mount.
- The model cannot call the mount path.
- Revoke uses a lazy unmount and then mounts a read-only empty tmpfs on the same path. Already-open files stay readable; this is documented.

### Approval

- The model may request access. It never approves.
- The request is notification-only. It writes a pending request; it does not change the grant set.
- The user runs `unbox grant add PATH --mode MODE`.
- The `grants` MCP tool lists active grants and pending requests. Cap pending requests at five.
- The reason is shown as untrusted text.
- No approval tiers, TTLs, or rate-limit machinery in v1.
- If the harness gives the model a host shell as the user, no grant system matters. The threat model says so.

### Architecture

- One binary: `unbox`.
- Subcommands: `start`, `stop`, `status`, `exec`, `windows`, `shot`, `grant`, `mcp`.
- Four crates:

| Crate | Responsibility |
|---|---|
| `unbox-core` | Policy, grants, state, paths, mount plan, errors |
| `unbox-platform` | Bubblewrap, namespaces, live mounts, Sway IPC, Wayland input, capture, AX adapter |
| `unbox-mcp` | JSON-RPC server, tool schemas, tool handlers |
| `unbox` | CLI and binary |

- Delete `unbox-broker`. No FUSE.
- The Python AX bridge stays a sidecar until the Rust bridge passes parity.
- The C input helpers stay sidecars until the Rust input path passes parity.
- Use `schemars` for tool schemas.
- Defer `rmcp`. The hand-rolled JSON-RPC server is enough until the schema freezes.

### Safety and supervision

- Every first-party crate uses `#![forbid(unsafe_code)]`. The only possible exception is a single-purpose `unbox-sys` crate for `NS_GET_USERNS`; it is not added yet, and no other crate may use `unsafe`.
- Use `rustix` for namespaces, mounts, filesystem checks, and process identity.
- Use `command-fds` for file descriptor passing to bubblewrap. Do not use `pre_exec`.
- Use `seccompiler` for the seccomp filter.
- Fail closed for non-native ABIs and x32 syscalls. Add an `int 0x80` regression test.
- Start with a deny-list that fails closed. Move to an allowlist only after app compatibility testing.
- Defer cgroup supervision to after the first release.
- Keep the root read-only, with `/mnt`, `/media`, and `/run/media` hidden by default. A larger hide list and a minimal root are opt-in later.
- Keep `cargo geiger` in CI. Defer `cargo vet` and the 24-hour soak until after 1.0.

## Goals

- Match the Python tool behavior before changing the MCP surface.
- Split the control plane into small crates and domain modules.
- Keep `unsafe` out of first-party crates, except a single reviewed `unbox-sys` ioctl wrapper if Phase 2 proves it is necessary.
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
- A userspace filesystem or FUSE broker.
- Letting the model approve its own access.
- Rewriting the Python test suite before the Rust binary can be tested against it.
- OCR, network allowlists, multi-session, trace and replay in the first release.

## Delivery phases

### Phase 0: freeze and doctor

Scope:

- Tag the Python version as the oracle.
- Write the threat model.
- Build `unbox doctor` to check bubblewrap version, user-namespace access, 32-bit ABI behavior, cgroup delegation, and external tool versions.
- Record the supported kernel, Sway, bubblewrap, D-Bus, AT-SPI, and libxkbcommon versions.

Acceptance gate:

- The oracle tag exists.
- `unbox doctor` reports each dependency and fails with a clear message when one is missing or too old.
- `cargo fmt --check`, `cargo clippy`, and `cargo test --workspace` pass.
- No first-party `unsafe`.

### Phase 1: policy and CLI

Scope:

- Keep the target four-crate layout.
- `unbox-core`: policy, grants, state, paths, mount plan, errors.
- Fix most-specific-wins in `can_read` and `can_write`.
- Replace lexical `starts_with` with `openat2` checks.
- `unbox-platform`: bubblewrap adapter, Sway IPC, session lifecycle, state file.
- `unbox`: `start`, `stop`, `status`, `exec`, `windows`, `shot`.
- Static `read`, `tmpfs`, and `write` modes.
- Writable scratch `$HOME`.
- Write guards.
- State fields: boot id, PID start time, process group, grants, paths, resolution, GPU, network, `pass_env` for CLI only. Namespace descriptors live in the supervisor, not in the state file.
- `pass_env` is not an MCP input.

Acceptance gate:

- The workspace compiles in the target four-crate layout with one `unbox` binary.
- `read` writes fail with `Read-only file system`.
- `write` changes the host and survives stop.
- `tmpfs` changes disappear at stop and leave the host unchanged.
- A path that is not granted is absent.
- The scratch home is writable and discarded.
- A write guard path is read-only inside a write grant.
- The state file is `0600`.
- `start` and `stop` leave no orphan processes.
- The Python smoke suite passes where it does not depend on MCP.
- New CLI tests cover the gaps in the Python smoke suite.
- No first-party `unsafe`.

### Phase 2: Rust controller under the Python MCP

Scope:

- Keep the Python MCP as the front end.
- Route lifecycle, windows, and grants to the Rust controller.
- Pin namespace file descriptors at start.
- Add the private namespace grant helper.
- Implement `read` live grants first.
- Implement `write` live grants next.
- Implement `tmpfs` live grants after the overlay path is proven.
- Add `request_access` as a notification-only request. Cap pending requests at five.
- Add the `grants` tool with active grants and pending requests.
- Add the append-only audit log for grant add and revoke.
- Resolve `NS_GET_USERNS` with either a controller-created user namespace or a single reviewed `unbox-sys` ioctl crate.

Acceptance gate:

- The agent can request a path while an app is running.
- The user runs `unbox grant add` to approve it.
- The app sees the new path without a restart.
- `read`, `write`, and `tmpfs` modes work after approval.
- Pending requests change nothing until the user acts.
- Revocation is tested, including an already-open file.
- The model cannot approve.
- The live path is tested for inotify, git, rename, and open files.
- No FUSE dependency.
- No stage exists inside the sandbox.

### Phase 3: Rust MCP parity

Scope:

- `unbox-mcp` with the current 24 Python tools plus the read-only `grants` tool.
- Tool schemas generated with `schemars`.
- JSON-RPC transport over stdio.
- Typed errors and stable codes.
- `unbox mcp` subcommand.
- The C input helpers and Python AX bridge remain sidecars.
- Python `compute_use` and `fuzz` suites run against the Rust binary.

Acceptance gate:

- The 24 parity tools match by name and meaning.
- The `grants` tool is present and read-only.
- Schemas match or have a recorded intentional difference.
- The Python `compute_use` suite passes.
- The Python fuzz suite passes.
- Input and AX tests pass through the sidecars.
- No `pass_env` input surface.
- Every tool has a negative test for invalid input.

### Phase 4: Rust input

Scope:

- Replace `vptr` and `vkey`.
- Wayland virtual pointer and keyboard clients.
- xkbcommon keymap handling.
- Modifier key events, text, clipboard paste, release all.
- Remove the C helpers and the C build step.

Acceptance gate:

- Pointer movement, clicks, drag, stroke, scroll, and horizontal scroll match.
- Key tap, down, up, hotkey, Unicode, and long text match.
- Type 30,000 and 60,000 characters in `auto` mode without wedging the app or losing bytes.
- Four large pastes in one terminal work, and later commands still run.
- Modifier combos work in Blender and a GTK app and do not stay stuck.
- The C helpers are removed only after the Rust tests pass.

### Phase 5: AX bridge

Scope:

- Rust `atspi` and `zbus` bridge, or a recorded decision to keep the Python sidecar.
- Tree snapshots, refs, actions, set value, waits, and diffs.
- Untrusted AX strings and prompt-injection handling.

Acceptance gate:

- The AX tests from `compute_use` pass.
- The bridge survives junk clients and abrupt disconnects.
- The Python sidecar can be removed without losing behavior.
- If Rust AT-SPI is not ready, the sidecar decision is recorded with a reason.

### Phase 6: hardening and release prep

Scope:

- Optional minimal root view.
- Secret warnings and write guard overrides.
- Clipboard ownership that survives a short-lived command.
- Packaging, CI on Arch and one other distribution, and the compatibility matrix.

Acceptance gate:

- The default root hides `/mnt`, `/media`, and `/run/media`, and the larger hide list is opt-in.
- Clipboard ownership is tested from a long-lived process.
- The escape suite passes.
- A clean machine can install and run the release.
- The compatibility matrix records what was tested and what was not.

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
- Release notes list supported and unsupported behavior.
- The security review has no open high-severity findings.
- The Python implementation is archived or removed with a migration note.

## Parity gates

The Python implementation is the oracle. A Rust phase is not complete until the relevant Python tests pass against the Rust binary.

- CLI parity: smoke tests plus the new CLI tests.
- MCP parity: `compute_use` and `fuzz`.
- Input parity: input tests and Blender checks.
- AX parity: AX tests and security tests.
- Home access: mode tests and negative tests.
- Live grants: bind mount, overlay, revoke, crash, and race tests.

The Python smoke suite alone is not enough. It makes four CLI calls. The Rust CLI needs its own tests for every command.

Do not delete Python code because the Rust code compiles. Delete it when the parity gate is green.

## Versioning

| Version | Meaning |
|---|---|
| `0.1` | Skeleton and documentation |
| `0.2` | Policy, core, CLI, and static home modes |
| `0.3` | Rust controller under the Python MCP and live grants |
| `0.4` | MCP parity |
| `0.5` | Rust input |
| `0.6` | Rust AX bridge or a recorded sidecar decision |
| `0.7` | Hardening, packaging, and release prep |
| `1.0` | Release gate, security review, compatibility matrix |

## Risks

| Risk | Mitigation |
|---|---|
| The port changes behavior | Use the Python suite as a black-box oracle and gate each phase |
| The MCP surface is large | Keep the Python MCP as the front end until the controller and grants are stable |
| Live bind mounts need privilege | Keep the mount code in the host controller, pin namespace fds, and never give the sandbox mount rights |
| The live overlay path is complex | Prove read and write modes first, then tmpfs |
| Write grants can plant code | Write guards for hooks, editor tasks, and direnv |
| Seccomp fails open | Use `seccompiler`, fail closed on non-native ABIs, and test `int 0x80` |
| A dependency adds unsafe code | Review, isolate, and run `cargo geiger`, `cargo deny`, and `cargo audit` |
| A request is mistaken for a grant | Requests are notification-only, pending requests are capped, and the user runs `unbox grant add` |
| The policy and the mount disagree | Differential tests against a real sandbox |
| The tool schema changes during the port | Freeze the schema at Phase 3 and version later changes |

## Definition of done for 1.0

- All parity gates pass.
- Every first-party crate has `#![forbid(unsafe_code)]`, except a single reviewed `unbox-sys` ioctl crate if Phase 2 proves it is necessary.
- Every external process goes through a typed adapter.
- Every grant mode has positive and negative tests.
- Live grants work without a restart, without FUSE, and without a stage inside the sandbox.
- The model cannot approve a grant.
- The policy and the real sandbox agree in differential tests.
- The Sway IPC socket, helper sockets, and policy file are protected by permissions and peer checks.
- The seccomp filter fails closed and the escape suite passes.
- CI passes on stable Rust and the supported distributions.
- The release has a security review and a compatibility matrix.
- The documentation matches the shipped behavior.

## Open decisions

- License choice.
- Whether the seccomp policy stays a deny-list or moves to an allowlist.
- Whether the minimal root ships at 1.0 or stays opt-in.
- Whether the AX bridge becomes Rust or stays a Python sidecar.
- Whether `NS_GET_USERNS` is solved by controller-created user namespaces or a single reviewed `unbox-sys` ioctl crate.
- Whether the default root hide list stays at `/mnt`, `/media`, and `/run/media` or grows later.
