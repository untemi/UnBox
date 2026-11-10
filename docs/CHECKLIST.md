# Implementation checklist

This is the working checklist for the plan. A checked item has code and a
verification command. An unchecked item is still open. Deviations from the
original plan are listed at the bottom.

## Phase 0: freeze and doctor

- [x] Python oracle repository is preserved at `~/Development/repos/agent-sandbox`.
- [x] Threat model is recorded in `SAFETY.md`.
- [x] `unbox doctor` exists.
- [x] `doctor` checks tool versions, not only presence.
- [x] `doctor` checks user-namespace access.
- [x] `doctor` checks 32-bit seccomp behavior.
- [x] `doctor` checks cgroup delegation.
- [x] Supported kernel, Sway, bubblewrap, D-Bus, AT-SPI, and libxkbcommon versions are recorded.
- [x] `cargo fmt --check`, Clippy, and workspace tests pass.
- [x] No first-party `unsafe` outside `unbox-sys`.

## Phase 1: policy and CLI

- [x] Six-crate layout with the main `unbox` binary.
- [x] `unbox-core` policy, grants, state, paths, and errors.
- [x] Most-specific-wins policy tests.
- [x] Component-wise grant containment tests.
- [x] Bubblewrap planner, Sway IPC, session lifecycle, state file.
- [x] `start`, `stop`, `status`, `exec`, `windows`, `shot`.
- [x] Static `read`, `tmpfs`, and `write` modes.
- [x] Writable scratch `$HOME`.
- [x] Write guards.
- [x] State fields for boot, pids, process group, grants, paths, flags.
- [x] Committed CLI integration test for every command.
- [x] State file permission test.
- [x] Start/stop orphan-process test in the repository.
- [ ] Python smoke suite run against the Rust CLI.
- [x] Seccomp default and `--allow-32bit` modes.
- [x] Approval dialog and user-only decision.

## Phase 2: live grants

- [x] Live `read`, `write`, and `tmpfs` grants.
- [x] Nested grants and most-specific ordering.
- [x] Revoke.
- [x] Session lock and state update.
- [x] Append-only audit log.
- [x] Revoke with an already-open file.
- [x] Inotify behavior on a live grant.
- [x] Git behavior on a live grant.
- [x] Rename and delete behavior.
- [x] Host mount table pollution test.
- [ ] Controller crash during a live grant test.
- [ ] No-stage-inside-the-sandbox assertion.
- [x] Pending request cap and one-dialog-at-a-time tests in the repository.

## Phase 3: MCP parity

- [x] JSON-RPC over stdio.
- [x] `unbox mcp` subcommand.
- [x] Lifecycle, resolution, exec, log, windows, wait, window, app, observe,
  screenshot, files, clipboard, input, grants, request_access, guide.
- [x] 28 tools are registered.
- [ ] Exact 24-tool Python parity by name and meaning.
- [ ] `observe` AX tree and refs.
- [ ] `set_value`.
- [ ] Text and element waits.
- [ ] Stable-screen wait.
- [ ] Batch `run`.
- [ ] Screenshot regions, quality, force, and custom path.
- [ ] Click refs, modifiers, and verification.
- [ ] Drag modifiers and duration.
- [ ] Key down/up hold.
- [ ] `releasekeys` with persistent state.
- [ ] `type` paste mode and guaranteed Unicode.
- [ ] `copy_out` from an app private mount namespace.
- [ ] `copy_in` overwrite flag.
- [ ] Window resize, float, and tile.
- [ ] App launch process-ownership verification.
- [ ] App close that terminates the process.
- [ ] `sandbox_attach` to a running session.
- [ ] Clipboard primary selection and MIME types.
- [ ] Schemas generated with `schemars`, or a recorded difference.
- [ ] Python `compute_use` suite against the Rust MCP.
- [ ] Python `fuzz` suite against the Rust MCP.
- [ ] Negative test for every tool argument.

## Phase 4: Rust input

- [x] Rust virtual pointer client.
- [x] Pointer move, click, scroll, drag, stroke.
- [ ] Pointer modifiers for click and drag.
- [ ] Persistent pointer position between calls.
- [x] Keyboard tap, hotkey, and text via `wtype`.
- [ ] Keyboard down/up hold.
- [ ] Clipboard paste typing path.
- [ ] Guaranteed Unicode text.
- [ ] 30,000 and 60,000 character typing tests.
- [ ] Four large pastes in one terminal.
- [ ] Blender and GTK modifier tests.
- [ ] Remove the C input sidecars from the oracle path.
- [ ] Record whether `wtype` is accepted or replaced by a Rust virtual keyboard.

## Phase 5: AX bridge

- [ ] Rust AT-SPI bridge, or a recorded decision to keep the Python sidecar.
- [ ] Tree snapshots, refs, actions, set value, waits, and diffs.
- [ ] Untrusted AX string handling.
- [ ] Junk client and abrupt disconnect tests.
- [ ] Python sidecar removal, or a recorded sidecar decision.
- [ ] AX tests from `compute_use`.

## Phase 6: hardening and release prep

- [x] Default root hides `/mnt`, `/media`, and `/run/media`.
- [ ] Larger hide list is opt-in and tested.
- [ ] Secret warnings and write-guard override.
- [ ] Clipboard ownership from a long-lived process.
- [ ] Escape suite.
- [ ] Clean-machine install.
- [ ] Compatibility matrix for Sway, bubblewrap, Flatpak, and GPU.
- [ ] CI on stable Rust and two distributions.
- [ ] `cargo-deny`, `cargo-audit`, and `cargo-geiger` gates.
- [ ] License decision and files.

## Phase 7: release

- [ ] Versioned release artifacts.
- [ ] Packaging notes for supported distributions.
- [ ] Security review.
- [ ] Release notes with supported and unsupported behavior.
- [ ] Python implementation archived or removed with a migration note.

## Immediate gaps that block agent testing

- [ ] AX tree and refs.
- [ ] Click modifiers and verification.
- [ ] Screenshot regions and quality.
- [ ] Repository MCP integration tests.
- [ ] Live MCP tool catalog reload for new sessions.

## Recorded deviations

- The plan says one binary and four crates. Shipped: `unbox` and
  `unbox-approval`, plus `unbox-sys`; six crates total.
- The plan says approval is notification-only with `unbox grant add`. Shipped:
  a GTK4 modal approval dialog, and every apply path opens it.
- The plan says `schemars` for tool schemas. Current schemas are hand-written.
- The plan says the C input helpers stay until Phase 4. Shipped: Rust virtual
  pointer and `wtype` keyboard, no C input sidecar.
- The plan says x32 is part of the filter tests. Shipped: x32 is always killed;
  `--allow-32bit` is i386 only.
