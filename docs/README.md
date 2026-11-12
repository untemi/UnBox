# UnBox documentation

UnBox is the Rust rewrite of `agent-sandbox`. The controller slice is working
and the plan is locked. These documents describe both the shipped behavior and
the remaining target.

Read them in this order:

1. [PLAN.md](PLAN.md) for locked decisions, phases, and acceptance gates.
2. [ARCHITECTURE.md](ARCHITECTURE.md) for the six-crate layout and live mount flow.
3. [SAFETY.md](SAFETY.md) for the no-unsafe rule, process wrappers, path checks, and approval flow.
4. [HOME_ACCESS.md](HOME_ACCESS.md) for `read`, `tmpfs`, and `write` grants.
5. [TESTING.md](TESTING.md) for the test pyramid and parity gates.
6. [MCP.md](MCP.md) for the full tool surface and schemas.
7. [DEPENDENCIES.md](DEPENDENCIES.md) for crates, external tools, and the cargo policy.

## Status

The workspace builds, formats, and tests in the six-crate layout. It starts a
real headless Sway session, runs apps, lists windows, captures screenshots, and
applies live `read`, `write`, and `tmpfs` grants. Host requests can be
single-path or batched, with per-path selection in a layered approval dialog.
GPU passthrough defaults on when a usable DRM node is present. Pointer and
keyboard input work over the sandbox Wayland display, and AX uses the Rust
AT-SPI bridge. FUSE and `unbox-broker` are removed.

UnBox is the only implementation.

## Rules that apply to every document

- No `unsafe` in first-party crates, except the three reviewed `unbox-sys`
  syscall wrappers.
- No shell strings for built-in operations.
- No hand-edited dependency versions.
- No tool schemas or error codes that exist only as prose.
- No feature is done without a test that fails when the feature breaks.
