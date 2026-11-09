# Plan

## Purpose

UnBox is the Rust rewrite of `agent-sandbox`. The goal is the same sandbox, the same MCP tools, and a stronger home access model, with smaller modules, typed interfaces, no first-party `unsafe`, kernel-enforced live grants, and tests that grow with the code.

The Python implementation stays in the `agent-sandbox` repository as the oracle until each parity gate passes.

## Status

The workspace is a skeleton.

- The workspace builds, formats, and tests.
- `unbox-mcp` answers `initialize` and `tools/list` with one sample tool.
- `unbox-cli` parses its command surface.
- No sandbox lifecycle, Sway IPC, input, live grant, or AX behavior is implemented.
- The current seven crates are transitional. Phase 1 merges them into the target four-crate layout.

## Verified assumptions

- `rustix` 1.1.6 exposes safe wrappers for `open_tree`, `move_mount`, `mount`, `mount_bind`, `mount_remount`, `openat2`, and `setns` under the names `move_into_link_name_space` and `move_into_thread_name_spaces`.
- `rustix` 1.1.6 does not expose `mount_setattr`. The live read-only path uses staging plus remount.
- `fuser` 0.15 defaults to `libfuse`; `fuser` 0.18 defaults to no features. FUSE is removed either way.
- The skeleton policy has two real bugs: `can_write` ignores most-specific-wins, and `Grant::contains` uses `Path::starts_with`.
- `command-fds` 0.3.3, `seccompiler` 0.5.0, and `schemars` 1.2.3 are available.

## Not verified on this host

- The live `setns` plus `mount` prototype was reported on another kernel. Phase 2 must repeat it on Arch.
- Live read-only mounts, live tmpfs overlays, inotify behavior, git behavior, and open-file revocation need their own tests.
- The seccomp `int 0x80` bypass is a known risk in the current filter. The Rust filter must prove it is closed.
- Cgroup delegation and systemd scope behavior depend on the host.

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

- No FUSE. No broker daemon.
- Live grants use kernel bind mounts in the running sandbox mount namespace.
- Pin the user and mount namespace file descriptors at session start.
- Join the user namespace that owns the mount namespace, then join the mount namespace.
- Run `setns` and `mount` in one process with no `exec`.
- Open the approved source with `openat2`.
- Attach with `open_tree` and `move_mount`.
- For `read`, attach at a hidden staging path, remount read-only, then move it to the final path.
- For `write`, attach read-write.
- For `tmpfs`, mount a tmpfs at a staging path, create upper and work directories, mount an overlay with the host path as lower, then move it.
- The running app sees the new path without a restart.
- The sandbox never gets mount privileges. The host controller performs the mount.
- The model cannot call the mount path.

### Approval

- The model may request access. It never approves.
- The request shows the canonical path, mode, recursive scope, and whether changes persist.
- `unbox grant <id>` alone is not out of band if the model has a host shell. Use a host GUI dialog or a confirmation code the model never sees.
- Approval tiers are available for stronger cases: polkit password, FIDO2 touch, or an MCP elicitation prompt when the client supports it.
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

- Every first-party crate uses `#![forbid(unsafe_code)]`.
- Use `rustix` for namespaces, mounts, filesystem checks, and process identity.
- Use `command-fds` for file descriptor passing to bubblewrap. Do not use `pre_exec`.
- Use `seccompiler` for the seccomp filter.
- Fail closed for non-native ABIs and x32 syscalls. Add an `int 0x80` regression test.
- Start with a deny-list that fails closed. Move to an allowlist only after app compatibility testing.
- Add an optional cgroup scope for cleanup, memory limits, and PID limits. Fall back to process groups.
- Add a minimal root view later: `/usr` plus a curated `/etc`, not `--ro-bind / /`.
- Keep `cargo geiger` in CI. Defer `cargo vet` and the 24-hour soak until after 1.0.

## Goals

- Match the Python tool behavior before changing the MCP surface.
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

- Merge the skeleton into the target four-crate layout.
- `unbox-core`: policy, grants, state, paths, mount plan, errors.
- Fix most-specific-wins in `can_read` and `can_write`.
- Replace lexical `starts_with` with `openat2` checks.
- `unbox-platform`: bubblewrap adapter, Sway IPC, session lifecycle, state file.
- `unbox`: `start`, `stop`, `status`, `exec`, `windows`, `shot`.
- Static `read`, `tmpfs`, and `write` modes.
- Writable scratch `$HOME`.
- Write guards.
- State fields: boot id, PID start time, process group, user namespace fd, mount namespace fd, cgroup path, grants, paths, resolution, GPU, network, `pass_env` for CLI only.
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
- Add live grants through kernel bind mounts.
- Pin namespace file descriptors at start.
- Implement `read` live grants first.
- Implement `write` live grants next.
- Implement `tmpfs` live grants after the overlay path is proven.
- Add `request_access`, approval state, TTL, and audit log.
- Add host approval through a GUI dialog or a code the model never sees.

Acceptance gate:

- The agent can request a path while an app is running.
- The user approves on the host.
- The app sees the new path without a restart.
- `read`, `write`, and `tmpfs` modes work after approval.
- Denied and expired requests change nothing.
- Revocation is tested.
- The model cannot approve.
- The live path is tested for inotify, git, rename, and open files.
- No FUSE dependency.

### Phase 3: Rust MCP parity

Scope:

- `unbox-mcp` with the current 24 tools.
- Tool schemas generated with `schemars`.
- JSON-RPC transport over stdio.
- Typed errors and stable codes.
- `unbox mcp` subcommand.
- The C input helpers and Python AX bridge remain sidecars.
- Python `compute_use` and `fuzz` suites run against the Rust binary.

Acceptance gate:

- Tool count and names match.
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
- Modifier combos work in Blender and a GTK app.
- Long text does not wedge the keyboard helper.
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

### Phase 6: hardening and staged writes

Scope:

- Minimal root view.
- Optional cgroup scope.
- `unbox diff` and `unbox commit` for `tmpfs` grants.
- Secret warnings and write guard overrides.
- Clipboard ownership that survives a short-lived command.

Acceptance gate:

- The minimal root hides the journal, `/mnt`, `/media`, and other users.
- Cgroup cleanup works on systemd and falls back without it.
- A staged write can be reviewed and committed or discarded.
- Clipboard ownership is tested from a long-lived process.
- The escape suite passes.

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
- Live grants: bind mount, overlay, revoke, TTL, crash, and race tests.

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
| `0.7` | Minimal root, cgroups, staged writes |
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
| Approval is social-engineered | Exact paths, recursive warnings, rate limits, and stronger approval tiers |
| The policy and the mount disagree | Differential tests against a real sandbox |
| The tool schema changes during the port | Freeze the schema at Phase 3 and version later changes |

## Definition of done for 1.0

- All parity gates pass.
- Every first-party crate has `#![forbid(unsafe_code)]`.
- Every external process goes through a typed adapter.
- Every grant mode has positive and negative tests.
- Live grants work without a restart and without FUSE.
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
- The exact approval tier for `write` grants on different desktops.
