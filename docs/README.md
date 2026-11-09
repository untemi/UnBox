# UnBox documentation

UnBox is the Rust rewrite of `agent-sandbox`. The workspace is a skeleton with a locked plan. These documents define the target before the implementation grows.

Read them in this order:

1. [PLAN.md](PLAN.md) for locked decisions, phases, and acceptance gates.
2. [ARCHITECTURE.md](ARCHITECTURE.md) for the four-crate layout and live mount flow.
3. [SAFETY.md](SAFETY.md) for the no-unsafe rule, process wrappers, path checks, and approval flow.
4. [HOME_ACCESS.md](HOME_ACCESS.md) for `read`, `tmpfs`, and `write` grants.
5. [TESTING.md](TESTING.md) for the test pyramid and parity gates.
6. [DEPENDENCIES.md](DEPENDENCIES.md) for crates, external tools, and the cargo policy.

## Status

The workspace builds, formats, and tests. It does not start a sandbox yet. The current seven-crate skeleton is transitional. Phase 1 merges it into the target four-crate layout. FUSE and `unbox-broker` are removed from the plan.

The Python implementation in the `agent-sandbox` repository remains the oracle until the Rust parity gates pass.

## Rules that apply to every document

- No `unsafe` in first-party crates.
- No shell strings for built-in operations.
- No hand-edited dependency versions.
- No tool schemas or error codes that exist only as prose.
- No feature is done without a test that fails when the feature breaks.
