# Implementation checklist

This is the working checklist for the plan. A checked item has code and a
verification command. An unchecked item is not verified on this host.

## Phase 0: freeze and doctor

- [x] Threat model is recorded in `SAFETY.md`.
- [x] `unbox doctor` exists.
- [x] `doctor` checks tool versions, not only presence.
- [x] `doctor` checks user-namespace access.
- [x] `doctor` checks 32-bit seccomp behavior.
- [x] `doctor` checks cgroup delegation.
- [x] Supported kernel, Sway, bubblewrap, D-Bus, AT-SPI, and libxkbcommon versions are recorded in `COMPATIBILITY.md`.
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
- [x] Write guards and `--no-write-guards` override.
- [x] State fields for boot, pids, process group, grants, paths, flags.
- [x] Committed CLI integration test for every command.
- [x] State file permission test.
- [x] Start/stop orphan-process test in the repository.
- [x] Smoke parity suite run against the CLI and MCP.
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
- [x] No-stage-inside-the-sandbox assertion.
- [x] Pending request cap and one-dialog-at-a-time tests in the repository.
- [x] Controller crash recovery during a live grant: an MCP controller is
  killed with SIGKILL while the mount is active, and a later revoke still
  removes it through the recorded state.

## Phase 3: MCP parity

- [x] JSON-RPC over stdio.
- [x] `unbox mcp` subcommand.
- [x] Lifecycle, resolution, exec, log, windows, wait, window, app, observe,
  screenshot, files, clipboard, input, grants, request_access, guide.
- [x] 32 tools are registered.
- [x] Exact 24-tool parity by name and meaning, plus 8 Rust additions:
  `sandbox_attach`, `sandbox_restart`, `windows`, `wait_window`,
  `sandbox_exec`, `sandbox_log`, `set_value`, and `run`.
- [x] `observe` AX tree and refs.
- [x] `set_value`.
- [x] Text and element waits.
- [x] Stable-screen wait.
- [x] Batch `run`.
- [x] Screenshot regions, quality, force, and custom path.
- [x] Click refs, modifiers, and verification.
- [x] Drag modifiers and duration.
- [x] Key down/up hold.
- [x] `releasekeys` with persistent state.
- [x] `type` paste mode and guaranteed Unicode.
- [x] `copy_out` from an app private mount namespace.
- [x] `copy_in` overwrite flag.
- [x] Window resize, float, and tile.
- [x] App launch process-ownership verification.
- [x] App close that terminates the process.
- [x] `sandbox_attach` to a running session.
- [x] Clipboard primary selection and MIME types.
- [x] `sandbox_restart` preserves approved grants while changing flags.
- [x] `sandbox_exec` capture mode with stdout, stderr, exit code, and timeout.
- [x] Configurable tmpfs grant size, default 4096 MiB.
- [x] Configurable approval timeout, default 300 seconds.
- [x] App launch accepts up to 120 seconds, checks a late window, and hints at
  `allow_32bit` on failure.
- [x] `sandbox_status` exposes a 32-bit seccomp hint.
- [x] Schemas are hand-written; `schemars` was not adopted. Recorded difference.
- [x] GUI control parity suite against the MCP.
- [x] Fuzz suite against the MCP.
- [x] Negative test for every tool argument in `mcp_parity.rs` and the fuzz suite.

## Phase 4: Rust input

- [x] Rust virtual pointer client.
- [x] Pointer move, click, scroll, drag, stroke.
- [x] Pointer modifiers for click and drag.
- [x] Persistent pointer position between calls.
- [x] Rust virtual keyboard with an embedded US keymap.
- [x] Keyboard tap, hotkey, and text.
- [x] Keyboard down/up hold.
- [x] Clipboard paste typing path.
- [x] Guaranteed Unicode text through clipboard paste.
- [x] 30,000 and 60,000 character typing tests.
- [x] Four large pastes in one terminal.
- [x] Canvas app check: a Flatpak canvas app launches, X11 fallback receives
  `F3` through xdotool, window-relative clicks work, and window screenshots use
  `import -window`. A full canvas workflow is not a test.
- [x] Remove the C input sidecars.
- [x] `wtype` replaced by the Rust virtual keyboard. Recorded decision.

## Phase 5: AX bridge

- [x] Replaced the Python AT-SPI sidecar with the Rust `atspi`/`zbus` bridge.
- [x] Tree snapshots, refs, actions, set value, waits, and diffs.
- [x] Untrusted AX string handling: flatten, truncate, and treat as data.
- [x] Junk client and abrupt disconnect tests.
- [x] The Python sidecar is removed; no Python runs at runtime.
- [x] AX parity tests pass.
- [x] `observe` and `wait` accept numeric or string window ids.
- [x] `grants` separates active session grants from request history and reports
  `status_reason` for errors.
- [x] Batch access requests open one dialog for up to 16 paths.
- [x] Batch rows have per-path Approve checkboxes and severity-colored left
  stripes. The stripe is a background gradient because GTK4 does not paint
  per-side border colors reliably.
- [x] The approval dialog uses layer-shell overlay and stays above fullscreen
  windows.
- [x] A batch applies one child process per selected path, so the sandbox
  mount namespace cannot hide later paths or the result file.
- [x] A helper failure after approval reports the real cause instead of
  "could not open the approval dialog".
- [x] `request_access` shows `path` and `paths` in the generated signature,
  with no root `anyOf`.
- [x] Dialog-unavailable requests are recorded as `error`, not `pending`.
- [x] Pending requests expire on stop and on a new session.
- [x] A successful approval clears a stale `status_reason`.
- [x] Live tests cover applying every batched path and applying only the
  selected subset.
- [x] Mode guidance covers runtime and prefix roles, read-versus-tmpfs, one
  grant per path, and the 512 MiB sandbox `/tmp`.
- [x] `grant already exists` names the stop-and-start remedy.

## Phase 6: hardening and release prep

- [x] Default root hides `/mnt`, `/media`, and `/run/media`.
- [x] Larger hide list is opt-in and tested.
- [x] Secret warnings and write-guard override.
- [x] Clipboard ownership from a long-lived process.
- [x] Escape suite.
- [x] Clean-install simulation from a temp prefix.
- [x] Compatibility matrix for Sway, bubblewrap, Flatpak, and GPU.
- [x] GPU passthrough is on by default when `/dev/dri` is usable.
- [x] CPU fallback uses `pixman` and llvmpipe when no usable DRM node exists.
- [x] GPU smoke: Vulkan and EGL use Intel Iris Xe, and a 320x240 EEVEE render
  completed.
- [x] CI on stable Rust and two distributions.
- [x] `cargo-audit` and `cargo-deny` pass; CI also scans for `unsafe` outside `unbox-sys`.
- [x] License decision and files.

## Phase 7: release

- [x] Versioned release artifacts.
- [x] Packaging notes for supported distributions.
- [x] Security review.
- [x] Release notes with supported and unsupported behavior.
- [x] Old prototype removed from the runtime and docs.

## Not verified on this host

- The GTK checkbox click itself. The selection-file path, including applying
  only the selected subset, is covered by live tests. The human click that
  writes that file is user-only and is not synthesized.
- A complete canvas app workflow.
- Native-Wayland virtual-keyboard shortcuts in canvas apps; use
  `display: "x11"`.
- Firefox, Electron, and other Flatpak apps.
- Overlay on btrfs, xfs, encrypted, and network filesystems.
- Multi-monitor and multi-seat.
- A second physical machine and a second distribution. CI covers Arch and
  Ubuntu.
- x32 binaries. x32 is always killed by seccomp.

## Agent feedback pass

- [x] Window-targeted `move`, `click`, `scroll`, `drag`, `stroke`, keyboard,
  and screenshot tools.
- [x] X11 `x11_id`, class, and instance in `windows`; app matching falls back
  to class, instance, and title when `app_id` is empty.
- [x] X11 keyboard input through `xdotool`.
- [x] X11 window screenshots through `import -window`, with `grim` fallback.
- [x] `app launch display: "x11"` for apps that reject the virtual keyboard.
- [x] `app launch` blocks for at most 10 seconds, then returns `pending` when a
  process is alive, instead of a false failure or duplicate launch.
- [x] `app close` terminates matching processes after a short close window.
- [x] `window close force:true` terminates a process stuck on a dialog.
- [x] Legacy implementation references removed from the skill, MCP docs,
  README, and runtime docs.

## Second agent feedback pass

- [x] Window selector is an id or a title/app string in single tools and
  `run` actions.
- [x] `click` returns `input`, `screen`, and `coordinateFrame`.
- [x] Window screenshots use a fresh full-screen crop, not a cached or stale
  window surface.
- [x] `screenshot include_popups: true` for separate X11 popup windows.
- [x] `run` supports `screenshot` and attaches the last image.
- [x] Keyboard routing focuses the Sway and X11 window before sending keys, so
  a second window such as a render window does not steal the target.
- [x] `copy_out` handles nested Flatpak pids with a warning and all-root search.
- [x] `app launch display: "x11"` and X11 `xdotool` fallback.
- [x] Legacy schema references removed from the active skill and MCP docs.

## Third agent feedback pass

- [x] `type delay_ms` with a 12 ms default for keys mode.
- [x] `type auto` uses keys. Paste is explicit for text fields only.
- [x] `copy_out` pid priority and all-root fallback for Flatpak namespaces.
- [x] Screenshot coordinate grid and click crosshair mark.
- [x] Canvas guidance in the skill and MCP guide.
- [x] Popup and file-dialog guidance.
- [x] Save-dialog guidance: target the popup window or press Return.

## Rust AT-SPI bridge

- [x] Replaced the Python sidecar with a Rust `atspi`/`zbus` process.
- [x] Full tree snapshots with roles, names, text, states, actions, interfaces,
  bounds, and table metadata.
- [x] Refs, diffs, focus, click, toggle, expand, collapse, select, set value,
  set text, waits, and per-request time budgets.
- [x] The bridge starts with the session so the AT-SPI registry exists before
  applications launch.
- [x] Verified with zenity: tree, query bounds, ref click, ref text insertion,
  selection, and slider `set_value`.
- [x] Verified with Chromium: tree appears with accessibility flags; observation
  and pointer clicks are stable; forced ATK text input can abort Chromium.
- [x] Canvas benchmark: Wayland and X11 both return `ax_unavailable`;
  screenshot fallback still works.
- [x] Junk clients, bad JSON, oversized requests, and abrupt disconnects pass
  through the Rust bridge.

## Fourth agent feedback pass

- [x] `type auto` defaults to keys; paste is explicit for text fields only.
- [x] The key delay defaults to 12 ms and stays caller-controlled.
- [x] Clipboard paste waits for ownership before the shortcut.
- [x] `key` and `hotkey` add a short settle. Virtual keyboard hotkeys pause
  between modifiers and the key.
- [x] Screenshot metadata exposes `coordinateFrame`, `origin`, and `size`.
- [x] Skill warns about numeric modal paste, dropped modifiers, tab clicks,
  scroll side effects, coordinate frame mixing, and blank GPU renders.
- [x] Canvas guidance recommends keys for numeric modal input and paste only
  for text fields.

## Recorded deviations

- The plan says one binary and four crates. Shipped: `unbox` and
  `unbox-approval`, plus `unbox-sys`; six crates total.
- The plan says approval is notification-only with `unbox grant add`. Shipped:
  a GTK4 modal approval dialog, and every apply path opens it.
- The plan says `schemars` for tool schemas. Shipped: hand-written schemas.
- The plan names `cargo-geiger`. It crashes on this virtual workspace and on a stale target entry, so CI uses an explicit source scan for `unsafe` outside `unbox-sys` instead.
- The plan says the C input helpers stay until Phase 4. Shipped: Rust virtual
  pointer and Rust virtual keyboard, no C input sidecar.
- The plan says x32 is part of the filter tests. Shipped: x32 is always killed;
  `--allow-32bit` is i386 only.
- The plan says 24 tools. Shipped: all 24 parity tools plus 8 additions.
- The plan says `pass_env` is not an MCP input. Shipped: it is CLI-only.
- Helper-specific checks from the old harness were replaced with assertions
  that no helper is used.
- Legacy parity tests expected state keys `ctl`, `out`, `in`, `res`, and
  `work`. The state file keeps the typed `paths` object, and MCP responses
  expose compatibility aliases.
