# Plan

## Purpose

UnBox is the Rust rewrite of `agent-sandbox`. The goal is the same sandbox, the same MCP tools, and a stronger home access model, with smaller modules, typed interfaces, no first-party `unsafe`, kernel-enforced live grants, and tests that grow with the code.

UnBox is the only implementation.

## Status

Version 1.7.1 is implemented on Arch. The current state is tracked in
`CHECKLIST.md`.

- The workspace builds, formats, and tests in the six-crate layout.
- The approval prompt is a separate GTK4 app (`unbox-approval`), with zenity as
  a fallback.
- `unbox mcp` exposes 32 tools: lifecycle, resolution, exec, apps, windows,
  wait, window control, AX observation, screenshot, log, pointer and keyboard
  input, clipboard, file staging, batches, grants, and request_access. Host
  access still requires the user.
- The `unbox` binary exposes `start`, `stop`, `status`, `exec`, `windows`,
  `shot`, `grant`, `doctor`, and `mcp`.
- `start`, `status`, `exec`, `windows`, `shot`, and `stop` were verified against
  a real headless Sway session, including a screenshot with a running app.
- Live `read`, `write`, and `tmpfs` grants work while an app is running.
  Revoke removes the mount.
- `request_access` opens one layer-shell overlay Approve/Deny dialog for a
  batch of up to 16 paths, and has no approval path in MCP. Each row has an
  Approve checkbox and a green/yellow/red severity border. Each selected path
  is applied by its own child process, because applying a grant joins the
  sandbox mount namespace and its private `/tmp`. Pending requests are capped
  at sixteen and expire on stop or a new session. The CLI and helper open the
  same dialog, so there is no silent command apply.
- The policy fixes and tests for most-specific-wins and component containment
  are in place.
- Pointer and keyboard input are Rust clients. AX uses the Rust `atspi`/`zbus`
  bridge. Some apps expose a tree with accessibility flags; canvas apps expose
  no tree in Wayland or X11. Flatpak remains app-specific.

## Verified assumptions

- `rustix` 1.1.6 exposes safe wrappers for `mount`, `mount_bind`,
  `mount_remount`, `mount_change`, `unmount`, and `flock`. It does **not**
  expose `open_tree`, `move_mount`, or `mount_setattr`.
- `rustix` 1.1.6 marks `unshare` unsafe. `nix` 0.31 has safe `setns` and
  `unshare` wrappers.
- Read-only composition uses a bind mount plus `mount_remount`. The descriptor
  hand-off uses `unbox-sys`.
- `fuser` 0.15 defaults to `libfuse`; `fuser` 0.18 defaults to no features. FUSE is removed either way.
- The skeleton policy had two real bugs: `can_write` ignored most-specific-wins, and `Grant::contains` used `Path::starts_with`. Both are fixed and tested.
- `command-fds` 0.3.3 and `schemars` 1.2.3 are available. `seccompiler` was
  evaluated and rejected in favor of a hand-built cBPF program.
- The private namespace flow works on Arch: join the owning user namespace,
  unshare a private mount namespace, compose the grant, clone it with
  `open_tree`, join the sandbox mount namespace, and attach it with
  `move_mount`.
- The live path is tested with `read`, `write`, `tmpfs`, and nested grants. The
  app sees the new paths without a restart, nested user namespaces stay
  allowed, and the host mount table is not polluted.
- The seccomp filter was exercised from a 32-bit binary inside the sandbox: the
  process died with SIGSYS (exit 159) by default. A `ptrace(PTRACE_TRACEME)`
  probe returned EPERM, while a 64-bit app and a screenshot kept working.
  `unbox start --allow-32bit` runs the 32-bit probe and still denies 32-bit
  ptrace. x32 stays killed.
- `/proc/<bwrap-pid>/ns/mnt` is the monitor's host namespace, not the sandbox.
  `/proc/<child-pid>/ns/mnt` is the sandbox, and `NS_GET_USERNS` on it returns
  the setup user namespace. `/proc/<child-pid>/ns/user` is the inner namespace
  and is not the owner.
- `bwrap --info-fd` reports the child pid. The monitor can exit while the child
  lives, so stop checks and signals both.

## Not verified on this host

- Inotify and git behavior on live grants.
- Overlay on btrfs, xfs, encrypted, or network filesystems.
- Firefox, Chromium, Electron, and Flatpak under the final sandbox arguments.
- A live grant on a file that is replaced or renamed by the host.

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
- The `grants` MCP tool lists active grants and pending requests. Cap pending requests at sixteen.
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
- The AX bridge is the Rust `atspi`/`zbus` bridge.
- The C input helpers are removed; input is fully Rust.
- Use `schemars` for tool schemas.
- Defer `rmcp`. The hand-rolled JSON-RPC server is enough until the schema freezes.

### Safety and supervision

- Every first-party crate uses `#![forbid(unsafe_code)]`. The only exception is
  `unbox-sys`, which holds the three syscall wrappers with no safe alternative.
- Use `rustix` for mounts, filesystem checks, process identity, and locks.
- Use `nix` for `setns` and `unshare` in the single-threaded grant helper.
- Use `command-fds` for file descriptor passing to bubblewrap. Do not use `pre_exec`.
- Build the seccomp filter as a hand-written cBPF program in `seccomp.rs`.
- Fail closed for non-native ABIs and x32 syscalls by default. Add an `int 0x80`
  regression test. `--allow-32bit` is the opt-in i386 mode with a separate
  i386 deny list.
- Start with a deny-list that fails closed. Move to an allowlist only after app compatibility testing.
- Defer cgroup supervision to after the first release.
- Keep the root read-only, with `/mnt`, `/media`, and `/run/media` hidden by default. A larger hide list and a minimal root are opt-in later.
- Keep `cargo geiger` in CI. Defer `cargo vet` and the 24-hour soak until after 1.0.

## Goals

- Match the established tool behavior before changing the MCP surface.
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
- Rewriting the parity suite before the binary can be tested against it.
- OCR, network allowlists, multi-session, trace and replay in the first release.

## Delivery phases

### Phase 0: freeze and doctor

Scope:

- Write the threat model.
- Build `unbox doctor` to check bubblewrap version, user-namespace access, 32-bit ABI behavior, cgroup delegation, and external tool versions.
- Record the supported kernel, Sway, bubblewrap, D-Bus, AT-SPI, and libxkbcommon versions.

Acceptance gate:

- `unbox doctor` reports each dependency and fails with a clear message when one is missing or too old.
- `cargo fmt --check`, `cargo clippy`, and `cargo test --workspace` pass.
- No first-party `unsafe`.

### Phase 1: policy and CLI

Scope:

- Keep the target six-crate layout.
- `unbox-core`: policy, grants, state, paths, mount plan, errors.
- Fix most-specific-wins in `can_read` and `can_write`.
- Replace lexical `starts_with` with component-wise containment checks.
- `unbox-platform`: bubblewrap adapter, Sway IPC, session lifecycle, state file.
- `unbox`: `start`, `stop`, `status`, `exec`, `windows`, `shot`.
- Static `read`, `tmpfs`, and `write` modes.
- Writable scratch `$HOME`.
- Write guards.
- State fields: boot id, monitor PID and start time, process group, sandbox child PID and start time, grants, paths, resolution, GPU, network, `pass_env` for CLI only.
- `pass_env` is not an MCP input.

Acceptance gate:

- The workspace compiles in the six-crate layout with one `unbox` binary.
- `read` writes fail with `Read-only file system`.
- `write` changes the host and survives stop.
- `tmpfs` changes disappear at stop and leave the host unchanged.
- A path that is not granted is absent.
- The scratch home is writable and discarded.
- A write guard path is read-only inside a write grant.
- The state file is `0600`.
- `start` and `stop` leave no orphan processes.
- The smoke parity suite passes where it does not depend on MCP.
- New CLI tests cover the gaps in the smoke parity suite.
- No first-party `unsafe`.

### Phase 2: Rust controller under the MCP

Scope:

- Keep the existing MCP front end during the transition.
- Route lifecycle, windows, and grants to the Rust controller.
- Record the sandbox child pid and start time at start.
- Add the private namespace grant helper.
- Implement `read` live grants first.
- Implement `write` live grants next.
- Implement `tmpfs` live grants after the overlay path is proven.
- Add `request_access` with a modal user approval dialog. Cap pending requests at sixteen.
- Add the `grants` tool with active grants and pending requests.
- Add the append-only audit log for grant add and revoke.
- Use the reviewed `unbox-sys` crate for `NS_GET_USERNS`.

Acceptance gate:

- The agent can request a path while an app is running.
- The user clicks Approve in the dialog.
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

- `unbox-mcp` with the 24-tool parity surface plus the read-only `grants` tool.
- Tool schemas generated with `schemars`.
- JSON-RPC transport over stdio.
- Typed errors and stable codes.
- `unbox mcp` subcommand.
- The Rust pointer uses the Wayland virtual-pointer protocol. Keyboard input
  uses the Rust virtual keyboard. The AX bridge is the Rust `atspi`/`zbus`
  bridge.
- GUI control and fuzz parity suites run against the Rust binary.

Acceptance gate:

- The 24 parity tools match by name and meaning.
- The `grants` tool is present and read-only.
- Schemas match or have a recorded intentional difference.
- The GUI control parity suite passes.
- The fuzz parity suite passes.
- Input and AX tests pass through the Rust clients and bridge.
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
- Modifier combos work in a canvas app and a GTK app and do not stay stuck.
- The C helpers are removed only after the Rust tests pass.

### Phase 5: AX bridge

Scope:

- Rust `atspi` and `zbus` bridge.
- Tree snapshots, refs, actions, set value, waits, and diffs.
- Untrusted AX strings and prompt-injection handling.

Acceptance gate:

- The AX parity tests pass.
- The bridge survives junk clients and abrupt disconnects.
- The Python AT-SPI sidecar is removed without losing behavior.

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
- The old prototype is removed from the runtime and docs.

## Parity gates

A phase is not complete until the relevant parity tests pass against the Rust binary.

- CLI parity: smoke tests plus the new CLI tests.
- MCP parity: GUI control and fuzz suites.
- Input parity: input tests and canvas checks.
- AX parity: AX tests and security tests.
- Home access: mode tests and negative tests.
- Live grants: bind mount, overlay, revoke, crash, and race tests.

The smoke parity suite alone is not enough. It makes four CLI calls. The Rust CLI needs its own tests for every command.

The Python AX sidecar and C input helpers are removed. The Rust parity gates
are green.

## Versioning

| Version | Meaning |
|---|---|
| `0.1` | Skeleton and documentation |
| `0.2` | Policy, core, CLI, and static home modes |
| `0.3` | Rust controller under the MCP and live grants |
| `0.4` | MCP parity |
| `0.5` | Rust input |
| `0.6` | Rust AX bridge |
| `0.7` | Hardening, packaging, and release prep |
| `1.0` | Release gate, security review, compatibility matrix |

## Risks

| Risk | Mitigation |
|---|---|
| The port changes behavior | Run the parity and regression suites at each phase |
| The MCP surface is large | Keep the existing MCP front end until the controller and grants are stable |
| Live bind mounts need privilege | Keep the mount code in the host controller, pin namespace fds, and never give the sandbox mount rights |
| The live overlay path is complex | Prove read and write modes first, then tmpfs |
| Write grants can plant code | Write guards for hooks, editor tasks, and direnv |
| Seccomp fails open | Hand-build cBPF, fail closed on non-native ABIs, and test `int 0x80` |
| A dependency adds unsafe code | Review, isolate, and run `cargo geiger`, `cargo deny`, and `cargo audit` |
| A request is mistaken for a grant | Requests open a modal dialog, only a click applies the grant, and pending requests are capped |
| The policy and the mount disagree | Differential tests against a real sandbox |
| The tool schema changes during the port | Freeze the schema at Phase 3 and version later changes |

## Definition of done for 1.0

- All parity gates pass.
- Every first-party crate has `#![forbid(unsafe_code)]`, except the reviewed
  three-function `unbox-sys` crate.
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

## Decisions

- License: MIT OR Apache-2.0.
- The seccomp policy stays a deny-list with non-native ABIs killed.
- The larger root hide list stays opt-in behind `hide_system_paths`.
- The AX bridge is a Rust `atspi`/`zbus` process behind the typed Rust client.
- AT-SPI event subscriptions are opt-in with `UNBOX_AX_EVENTS=1`; waits poll by
  default because some toolkit event marshaling is unsafe.
- The default root hide list stays `/mnt`, `/media`, and `/run/media`.
- Keyboard input is a Rust virtual-keyboard client, not `wtype`.
- GPU passthrough is on by default when a usable DRM node is present.
  `--no-gpu` or `gpu: false` forces the CPU renderer.
- The version is 1.7.1, with the 1.0.0 release gate plus the grant and diagnostics improvements.
