# Release 1.7.3

1.7.3 improves access mode guidance and the one-grant error message.

## Changes since 1.7.2

- `request_access` now says `read` fails on any write, `tmpfs` is for anything
  that may write, and `write` is only for data that must persist.
- `grant already exists` now says that a path has one grant only and that
  changing the mode requires stopping and starting a new session.
- `HOME_ACCESS.md`, `MCP.md`, `SAFETY.md`, and the `unbox` skill document the
  access mode table: read for installed files and runtime distributions, tmpfs
  for app-managed data, marker-writing runtimes, and a test prefix, write only
  for data that must persist.
- The skill and docs record that the sandbox `/tmp` is a separate 512 MiB
  tmpfs and must not be used to stage a large runtime.

# Release 1.7.2

1.7.2 fixes the per-path severity stripe in the approval dialog.

## Changes since 1.7.1

- GTK4 ignored the per-side `border-left-color` and `border-left-width` rules
  on the approval cards, so every card looked plain. The green, yellow, and red
  stripe is now painted as a hard-stop background gradient. The visual result
  is the same: green read, yellow tmpfs, red write, clipped by the card corner.
- Added a regression check to the dialog notes and release checklist.

# Release 1.7.1

1.7.1 fixes the batch approval path and the tool metadata that made the batch
form hard to discover.

## Changes since 1.7.0

- Batch grants apply one path per child process. The old helper joined the
  sandbox mount namespace on the first path. That namespace has a private
  `/tmp`, so later paths and the result file disappeared, and the whole batch
  failed with `unbox internal-grant: No such file or directory`.
- A failure after approval is no longer reported as "could not open the
  approval dialog". The real cause is returned and stored in `status_reason`.
- `request_access` no longer uses a root `anyOf` in its input schema. The
  generated tool signature now shows `path` and `paths` instead of `unknown`,
  and the description names the batch key. Argument errors name both keys too.
- If the approval dialog cannot start, requests are recorded as `error`
  instead of staying pending forever.
- Approving, denying, or revoking clears a stale `status_reason` from an
  earlier failed attempt.
- Pending requests expire when the sandbox stops or a new session starts.
- A dialog that exits 0 without writing a selection file approves the whole
  batch; an invalid selection file fails closed.
- Added live tests for applying every batched path and for applying only the
  selected subset.

# Release 1.7.0

UnBox 1.7.0 is the 1.0.0 release gate plus the runtime, input, grant, and
improvements reported by the first GUI control run.

## Build

```sh
cargo build --release --workspace --locked
```

The binary release contains `unbox` and `unbox-approval`. Install both in the
same directory.

## Changes since 1.6.0

- `request_access` accepts a `paths` batch of up to 16 paths. One approval
  dialog covers the whole batch. Each path keeps its own mode, reason, guards,
  and tmpfs size. Each row has an Approve checkbox, and unchecked paths are
  recorded as denied. Severity-colored left borders use green for read, yellow
  for tmpfs, and red for write. Partial application is reported per path.
- The approval dialog is a Wayland layer-shell surface on the overlay layer.
  Normal and fullscreen windows cannot cover it.
- `grants` now separates active session grants from request history. It returns
  the session state, active grants, pending requests, the last 20 records, and
  a status summary. Request records carry `session_id` and `status_reason`.
- `sandbox_restart` keeps active grants; `sandbox_stop` or a new start clears
  them. The output and note now say this explicitly.
- Grant errors store their cause and show it in `recent`.
- Pending requests are capped at 16.
- `observe` and `wait` accept a numeric window id, a numeric string, or a title
  selector, matching `screenshot`.

## Changes since 1.5.1

- GPU passthrough is on by default when a usable `/dev/dri` node is present.
- The sandbox falls back to `pixman` and llvmpipe when no usable DRM node is
  available.
- `unbox start --no-gpu` and `sandbox_start {gpu: false}` force CPU mode.
- GPU mode was verified on Intel Iris Xe: Vulkan and EGL use the Intel Mesa
  driver, and EEVEE rendered a nonblank 320x240 frame.
- Existing sessions keep their GPU state on restart unless `gpu` is set.

## Changes since 1.5.0

- Removed app-specific branches. No code path keys on an application name.
- `type` now uses a 12 ms key delay for every app. Callers can set `delay_ms`.
- Clipboard paste uses `ctrl+v` by default. Callers can set `paste_combo`, for
  example `ctrl+shift+v` in a terminal.
- The `guide` topic `blender` is replaced by the generic `canvas` topic.
- AX numeric values are opt-in with `observe {values: true}`. This replaces the
  application-name check that skipped Value probes for one toolkit.
- Removed application-specific recipes, compatibility entries, and test names.
- Canvas guidance and benchmark notes are now generic.

## Changes since 1.4.1

- The Python AT-SPI sidecar is replaced by a Rust `atspi`/`zbus` bridge that
  runs inside the sandbox.
- Snapshots include the full tree, states, action names, interfaces, bounds,
  and table metadata when the application exposes it.
- AX actions add focus, toggle, expand, collapse, select, text selection,
  scrolling, and named actions. `click` accepts `action` and `index`.
- Numeric AX values are opt-in with `observe {values: true}`. Snapshots skip
  Value probes by default so broken toolkit implementations cannot abort an
  app.
- Waits wake on AT-SPI events and stay bounded by a snapshot time budget.
- Snapshot refs, diffs, windows, bounds, and set value/text keep the same
  JSON-line contract.
- Canvas apps still expose no AT-SPI tree in Wayland or X11; the bridge
  returns `ax_unavailable` and `observe` falls back to a screenshot.

## Changes since 1.4.0

- `type` auto mode no longer pastes into app targets. Paste is explicit for
  text fields, and numeric modal input uses keys.
- Clipboard paste waits 50 ms for clipboard ownership before sending the paste
  shortcut.
- `key` and `hotkey` add a short settle when the caller does not set one.
- Virtual-keyboard hotkeys pause between modifier press and the key.
- Screenshot metadata includes `coordinateFrame`, `origin`, and `size`.
- Skill and MCP docs warn about numeric modal paste, tab clicks, scroll side
  effects, and blank GPU renders.

## Changes since 1.3.0

- `type delay_ms` spaces key events and defaults to 12 ms.
- Text fields use clipboard paste by default in `type` auto mode for long or
  non-ASCII text.
- `screenshot grid:N` draws a labeled coordinate grid.
- `screenshot mark:[x,y]` draws a crosshair for click diagnostics.
- `copy_out` gives an explicit pid priority, searches all app roots when
  `app_id` does not match, and falls back to the sandbox root.
- Canvas guidance covers X11 launch, popup windows, and paste search.

## Changes since 1.2.0

- Window selectors accept an id or a title/app string in single tools and in
  `run`.
- `click` reports `input`, `screen`, and `coordinateFrame`.
- Window screenshots crop a fresh full-screen capture and no longer go stale.
- `screenshot include_popups: true` returns the full screen for popups.
- `run` supports a `screenshot` step and attaches the last image.
- X11 keyboard routing focuses the Sway and X11 windows before sending keys.
- `copy_out` falls back to all app roots when a nested Flatpak pid does not
  resolve, with a warning.
- Persistent virtual keyboard and window-targeted input remain.

## Changes since 1.1.0

- Window-targeted input and screenshots.
- X11 window metadata and app matching by class or title.
- X11 keyboard input through xdotool.
- X11 window screenshots through import(1).
- `app launch display: "x11"` for apps that reject virtual keyboards.
- Persistent virtual keyboard connection.
- `app launch` returns pending instead of a false failure or duplicate launch.
- `app/window close` force termination for save dialogs.

## Changes since 1.0.0

- `sandbox_restart` preserves approved grants while changing flags.
- `sandbox_exec capture: true` returns stdout, stderr, exit code, and timeout.
- Tmpfs grants default to 4096 MiB and accept `tmpfs_size_mb`.
- Approval dialogs default to 300 seconds and accept `timeout_seconds`.
- App launch waits up to 120 seconds and checks for a late window.
- `sandbox_status` exposes a 32-bit seccomp hint.
- Shell commands passed to `sandbox_exec` and `unbox exec` keep shell syntax.

## Supported

- Headless Sway sandbox on Linux x86_64.
- `start`, `stop`, `status`, `exec`, `windows`, `shot`, `grant`, `doctor`,
  `mcp`.
- Static and live `read`, `write`, and `tmpfs` grants.
- User-only approval through `unbox-approval` or zenity.
- AX observation and refs through the Rust AT-SPI bridge.
- Rust virtual pointer and keyboard.
- Clipboard, file staging, copy-out from app namespaces, screenshots, regions,
  batching, and waits.
- Seccomp deny-list with `--allow-32bit` for i386 only.
- Default root hide list `/mnt`, `/media`, `/run/media`; opt-in
  `/srv`, `/root`, `/var/log`.
- MIT OR Apache-2.0.

## Unsupported or unverified

- same-UID approval isolation from an agent with a host shell.
- GPU mode beyond the code path; no GPU was tested.
- Flatpak, Firefox, Electron, and untested apps.
- Multi-monitor, multi-seat, and aarch64.
- x32 binaries. x32 is always killed.
- Controller crash recovery during an active grant.
- A physical second machine or a second distribution outside CI.
