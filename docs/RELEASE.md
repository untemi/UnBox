# Release notes

## 2.3.2

Multi-point pointer paths, truly compact batch output, session directory paths,
and final settle re-check before `no_change:` errors:

- **Multi-point `drag_path` action on `click`**:
  - Added `PointerOp::DragPath` (`action: "drag_path"`, also normalized when
    `points` is passed on `action: "drag"`) with `points: [[x1, y1], ...]`
    (2 to 200 waypoints) to drag continuously across interpolated segments
    without releasing the button, raising `duration_ms` max from `2000ms` to
    `5000ms`.
- **Truly compact `batch` responses (`compact: true`)**:
  - Dropped routine labeled `click`/`type`/`wait`/`screenshot` entries from
    `steps` when `compact: true` so large labeled batches do not overflow
    inline output, keeping `trace` (with labels), `last_screenshot`,
    data-bearing `exec`/`clipboard`/`windows`/sampled steps, non-shot
    `changed` diffs, and failed steps under `continue_on_error`.
  - Added a one-line `repeat` block example to `batch`'s schema description.
- **Session directory paths in `session` `start` / `status`**:
  - Returned `shots_dir`, `out_dir`, and `in_dir` from `DaemonRequest::Status`
    and the `session start` fallback response.
- **Final settle re-check on `expect_change`**:
  - Added `flush_and_settle_frame` plus one final `compute_diff` before
    failing `expect_change` with `no_change:` so late-arriving frame commits
    are no longer misreported as unchanged.

## 2.3.1

Error-path observation captures and clearer threshold diagnostics:

- **Attach `after` captures on `wait` timeouts and `expect_change` failures**:
  - Extended `DaemonResponse::Err` with optional `image_base64` and `mime`
    fields so `wait` timeouts (`timed_out:`) and `click`/`type` `expect_change`
    failures (`no_change:`) save the settled frame to `shots/shot-NNNN.jpg`,
    append `(shot: <path>)` to the error text, and attach the image block on the
    MCP `isError: true` response (subject to `--max-inline-bytes` and
    `--no-inline-images`).
  - `after: "changed_crop"` on `wait` now falls back to `region` when set (or
    full screen otherwise) instead of returning only text; `click`/`type`
    `changed_crop` remains image-free when nothing changed.
  - Propagated error-attached images through `batch` on both early abort and
    `continue_on_error: true`.
- **Peak change diagnostics on `wait {kind: "change", min_change_pct: ...}`**:
  - Timeout errors now include `peak: Y.YY%` alongside `last observed: X.XX%`
    whenever the peak observed delta exceeds the final delta by at least
    `0.01%`.
- **Schema and documentation clarifications**:
  - Noted that `min_change_pct` is measured relative to `region` (so tight
    region scoping captures subtle UI transitions), and clarified that
    `after: "full"` always saves 1:1 to `shot_path` while inline previews still
    obey host `--max-inline-bytes`.

## 2.3.0

Xwayland isolation, pointer-lock ergonomics, redacted `text_file` typing,
watch viewer reliability fixes, and sharper post-action captures:

- **Region-cropped post-action captures, thresholded change waits, sharper
  inline previews, and cleaner thumbnail grids**:
  - Added `after: "region_crop"` on `click`, `type`, and `wait` to return a
    1:1 cropped JPEG of the supplied `region` in the same turn even when
    `changed` is false (failing fast with `invalid_args:` when `region` is
    omitted).
  - Added `min_change_pct` (0 to 100) on `wait {kind: "change"}` using
    `diff_rgba_stats` with `4/255` noise tolerance and 100ms diff throttling so
    animated spinners and video jitter do not resolve early, reporting the last
    observed percentage on timeout. Raised `wait` limits to `ms` 180000 and
    `timeout_ms` 300000 (within the 310s RPC socket read timeout).
  - Upgraded `encode_inline_preview_jpeg` from a coarse 9-step fixed table to a
    finer scale ladder with binary-searched JPEG quality at the highest fitting
    resolution so tight `--max-inline-bytes` caps preserve sharper UI text.
  - Softened `draw_grid` line alpha (`155` to `105`, sub-grid `70` to `48`) and
    raised the half-step dashed sub-grid threshold from `36px` to `64px` so
    compact `0.5x` thumbnails with `grid: 100` stay readable without dense
    sub-grid clutter.
  - Clarified and tested coordinate-less in-place `click {action: "click"}`
    under pointer lock (omitting `x`/`y`/`dx`/`dy` clicks in place without
    needing `dx: 0, dy: 0`).

- **Bounded `unbox watch` frame mailbox, occlusion auto-pause, and buffer
  lifecycle fixes**:
  - Replaced the unbounded `mpsc::channel` between `unbox-watch-io` and the
    `eframe` UI thread with a bounded, non-blocking, drop-oldest `WatchMailbox`
    (single-slot latest-frame overwrite with at most 2 recycled RGBA buffers,
    capped event queue preserving lifecycle transitions, and coalesced
    `request_repaint` notifications), eliminating the OOM leak that occurred
    when Wayland/Sway throttled rendering while hidden, locked, or DPMS-off.
  - Added automatic UI-stall / occlusion backpressure so `unbox-watch-io`
    pauses daemon streaming when `eframe::App::ui()` stops rendering for 750ms
    or the viewport is occluded/minimized, and resumes immediately on wakeup.
  - Released `WatchHub`'s SHM ring file, diff buffer, and JPEG cache when the
    last subscriber disconnects, avoided per-line `Vec` allocations and
    O(N^2) draining in `WatchClient::drain_messages`, capped `KineticOverlay`
    ripples/scrolls, and added `wl_surface.frame` pacing with a pool cap to
    `LayerPromptApp` in `unbox internal-prompt`.
- **Optional built-in Xwayland + `X11Wm` support (`--xwayland` / MCP
  `xwayland: true`)**:
  - Enabled Smithay's `xwayland` module (`XWayland`, `X11Wm`,
    `XWaylandShellState`, and unified `KeyboardFocusTarget` handling X11
    `set_input_focus` + `WM_TAKE_FOCUS`, window sizing/maximize/move/close,
    override-redirect popups, and X11/Wayland clipboard bridging).
  - Added opt-in `--xwayland` on `unbox start` / `unbox mcp`, per-session
    `xwayland: true` on MCP `session {action: "start"}`, `xwayland` display
    reporting in `status`, and optional `Xwayland` binary probing in
    `unbox doctor`.
  - Runs Xwayland rootless with abstract sockets disabled and single-file
    bind-mounts only `/tmp/.X11-unix/X<N>` into the sandbox's private `/tmp`,
    setting `DISPLAY=:<N>`, `GDK_BACKEND=wayland,x11`, and
    `QT_QPA_PLATFORM=wayland;xcb` while keeping host X11 completely isolated.
- **Pointer-lock input safety, relative drags, longer key holds, Flatpak
  `persistent=` support, and redacted `text_file` typing**:
  - Extended `click` with relative `dx`/`dy` on `action: "drag"`, plus explicit
    `action: "down"` and `action: "up"` pointer button controls.
  - Omitted stale frozen `pointer`/`x`/`y` coordinates across `status`,
    `screenshot`, `click`, and `after` metadata while `pointer_constraint` is
    `"locked"`, and rejected absolute `x`/`y`/`to_x`/`to_y` inputs under pointer
    lock so locked sessions fail fast instead of jumping.
  - Added `hold_ms` (1 to 10000ms) and raised `delay_ms` (up to 5000ms) on
    `type {action: "key"}` for single-call sustained key holds.
  - Added Flatpak `[Context] persistent=...` relative-path mapping inside
    `flatpak::apply_env` when `$HOME/.var/app/<app-id>` is mounted (rejecting
    absolute paths and `..`).
  - Advertised `zwp_virtual_keyboard_manager_v1` in the embedded compositor and
    added redacted `type {action: "type", text_file: "..."}` typing (keystrokes
    only, max 4096 bytes, sensitive-path blocklist, preapproved for `/sandbox/in`
    and human-declared `--allow-type-file <DIR>`, and gated behind the
    host-desktop approval overlay for other host files).
- **Configurable MCP inline image budget (`--max-inline-bytes` /
  `--no-inline-images`)**: `unbox mcp` now supports `--max-inline-bytes <BYTES>`
  (automatically re-encoding oversized inline MCP image blocks into a compact
  JPEG preview under the host's inline media cap while keeping the full
  requested capture saved on disk at `path` / `shot_path`, annotated with
  `inline_preview: true` and `inline_bytes`) and `--no-inline-images` (saving
  to `path` / `shot_path` and returning JSON metadata only), plus updated MCP
  `instructions` directing agents to read `path` / `shot_path` directly if a
  host offloads MCP image blocks.

## 2.2.0

Reliability, ergonomics, and self-documenting MCP instructions based on pure-GUI
agent runs:

- **Flatpak XDG data mapping, background exec diagnostics, and persistent
  auto-shot numbering**:
  - `flatpak::apply_env` now sets `FLATPAK_ID`, `XDG_DATA_DIRS=/app/share:/usr/share`,
    and standard per-app `XDG_{CONFIG,DATA,CACHE,STATE}_HOME` directories under
    `$HOME/.var/app/<app-id>` so mounted `--ro`/`--cow`/`--rw` Flatpak data
    directories work automatically for packaged apps.
  - `exec {background: true, wait_window_ms: ...}` now returns trailing
    `stderr` (plus nested-sandbox `hint` when applicable) and
    `window_timed_out: true` whenever no window opens before exiting or timing
    out, eliminating blind foreground debug retries.
  - Daemon startup now initializes `shot_seq` from the highest existing
    `shot-NNNN.{jpg,png}` in `<base>/shots` so `session {action: "start", fresh: true}`
    never overwrites earlier captures.
- **GPU-accelerated `egui` (`eframe` + `wgpu`) live preview viewer and TUI
  removal**: rewrote `unbox watch` / `unbox live` on `eframe` (`egui` + `wgpu`)
  with a dedicated background I/O thread (`unbox-watch-io`) so socket connects,
  session switches, and host session discovery never freeze the UI window;
  upgraded kinetic overlays to anti-aliased `egui::Painter` vectors, added a
  resizable scrollable live action ticker and modal session picker while
  preserving the dark-slate/cyan/violet aesthetic, moved the minimal
  `PixelCanvas` helper directly into `prompt.rs` (keeping Wayland
  `wlr-layer-shell` intact), and removed the terminal TUI (`--tui`,
  `--renderer`, Kitty/Sixel/half-block renderers, and raw termios loop).
- **Headless Wayland socket binding without `XDG_RUNTIME_DIR` and accurate
  userns probing**: switched the compositor listener to
  `ListeningSocket::bind_absolute` so UnBox starts cleanly in headless, SSH,
  and container environments where `XDG_RUNTIME_DIR` is unset; updated
  `internal-probe-userns` (`unbox doctor`) and `write_id_maps` to verify
  `/proc/self/setgroups` and surface an AppArmor hint when unprivileged user
  namespaces are restricted.
- **Wayland `Layer::Overlay` approval prompt above fullscreen apps**:
  `unbox internal-prompt` now binds `zwlr_layer_shell_v1` (`Layer::Overlay`,
  centered, `KeyboardInteractivity::Exclusive`, with a themed cursor) on
  Wayland compositors so runtime access approval cards render on top of
  fullscreen applications instead of behind them, falling back to `winit`
  always-on-top on X11 or compositors without layer-shell.
- **Turn-efficiency and pointer-lock ergonomics**:
  - Automatically suppress the frozen compositor cursor/crosshair overlay in
    `screenshot` and `after` captures while a Wayland client holds an active
    pointer lock, and surface `pointer_constraint` (`"locked"` / `"confined"`)
    in `status`, `screenshot`, `click`, and `after` metadata.
  - Extended relative `dx`/`dy` (with optional `steps` and `duration_ms`) to
    `click {action: "click"}` so pointer-locked move+click runs in a single
    call.
  - Added `after` (`"full"`, `"thumbnail"`, `"changed_crop"`), `crop_pad`, and
    `grid` directly on `wait`, plus optional `wait_ms` before `after` capture
    on `click` and `type`, eliminating separate wait-then-screenshot round
    trips.
  - Enabled true-screen-coordinate `grid` and `mark` overlays at any `scale`
    (including `0.5x` `after: "thumbnail"` captures) so agents get readable
    coordinate grids at ~4x smaller JPEG sizes.
  - Added `pace: "slow"` (80ms hover, 100-110ms key/button holds) for
    remote-rendered or frame-polled UIs, raised default `compat` single-key
    tap hold to 20ms (>1 60Hz frame), and added a generic nested-sandbox
    diagnostic hint when a background binary fails due to an inner SUID/userns
    sandbox refusal.
- **Concurrent `--cow` overlayfs mounts without `EBUSY`**: when an active
  background process in a session already holds a `--cow` overlayfs mount on
  the session's shared `upper`/`work` directories, subsequent concurrent `exec`
  launches transparently provision an isolated per-launch `upper`/`work` pair
  (stacking the shared upper layer read-only over the host source when
  permitted, or mounting directly over the host source) and clean it up on
  exit, eliminating `Device or resource busy` errors while preserving zero host
  writes and full Landlock/seccomp isolation.
- **Wayland relative pointer motion and pointer constraints**: advertised
  `zwp_relative_pointer_manager_v1` and `zwp_pointer_constraints_v1` in the
  embedded compositor, emitting `relative_motion` events alongside pointer
  motion and honoring active locked and confined pointer constraints (including
  cursor position hints and focus-change deactivation). Added optional `dx`,
  `dy`, `steps`, and `duration_ms` parameters on `click {action: "move"}` for
  single-step or smooth multi-step relative pointer deltas.
- **Strict top-level key validation on `batch` steps**: each regular and
  `repeat` step object is validated against the allowed top-level keys
  (`label`, `tool`, `args`, `repeat`, `steps`), failing fast with an actionable
  `invalid_args:` error naming the step index and unexpected keys instead of
  silently dropping misplaced tool parameters.
- **Structured `status` on `session {action: "request_access"}`**: responses
  now include a structured `status` field (`"approved"`, `"denied"`,
  `"timed_out"`, or `"cancelled"`) alongside `approved: bool` and `decision`,
  distinguishing explicit denials from prompt timeouts and window closes/cancellations.
- **Multi-session shared-MCP isolation, concurrent dispatch, and clean daemon
  reaping**: a single `unbox mcp` process can now host multiple concurrent,
  fully isolated UnBox sessions simultaneously (fixing collisions on host
  harnesses that multiplex multiple agent threads over one shared stdio MCP
  server). Calling `session {action: "start"}` with a distinct `name` or
  `fresh: true` while another session is live automatically leases a new
  isolated sub-base (`acquire_isolated_mcp_lease`) instead of restarting or
  hijacking existing sessions; all 10 MCP tools accept an optional `session`
  (`session_id` or `name`) parameter and fail fast with a clear ambiguity error
  if `session` is omitted while multiple sessions are active; `unbox mcp`
  dispatches `tools/call` across worker threads with per-session locking and a
  multi-socket RPC keep-alive pool so concurrent agents run in parallel without
  head-of-line blocking; and exited `internal-daemon` children are reaped
  automatically so long-lived MCP processes never accumulate `<defunct>`
  zombies.
- **Zero-copy shared-memory live preview & 10x lower `unbox watch` CPU**:
  added double-buffered host-only shared-memory frame streaming (`ShmWriter` /
  `ShmReader` in `unbox-sys`, `WatchMessage::ShmFrame`) so local `unbox watch`
  viewers bypass CPU JPEG encoding, base64, and JPEG decoding completely;
  replaced per-frame float bilinear resampling and 3.7 MB intermediate
  allocations with direct single-pass `PixelCanvas::blit_viewport_rgba` and
  in-place `BlendTarget` kinetic compositing straight into `softbuffer`;
  dropped stale queued frames before decoding; skipped full-frame pixel diffing
  on the daemon whenever Skydive follow-cam is off; avoided redundant
  `softbuffer` resizes and dead-pixel clears; and refreshed the host session
  registry on runtime policy approvals (`update_policy`).
- **Human-approved runtime access requests (`session {action: "request_access"}`)
  with always-on-top native approval overlay**: agents can now request outbound
  network (`net: true`) or specific host `ro`/`cow`/`rw` mounts at runtime with
  a stated reason, without ever being able to self-approve or weaken sandbox
  guards. The host daemon canonicalizes all requested paths, hard-blocks
  sensitive credential and system paths (`~/.ssh`, `~/.gnupg`, `~/.aws`,
  `~/.kube`, `~/.docker`, keyrings, entire `$HOME`, etc., including symlink
  targets), and opens a sleek always-on-top pure-Rust overlay popup
  (`unbox internal-prompt`) on the user's real Wayland/X11 desktop (unreachable
  from the sandbox) with a 500ms anti-clickjacking arming cooldown, one-click
  `Safe COW` downgrade for `rw` requests, 128-bit nonce binding, 60s auto-deny,
  and live ticker telemetry in `unbox watch`. Approved access takes effect
  immediately on the next `exec` launch without restarting the session.
- **Parallel multi-agent MCP session isolation (`McpLease`) & `fresh: true`**:
  each live `unbox mcp` server now holds a non-blocking kernel `flock` lease
  (`mcp-owner.lock`) on its session base; when a second concurrent MCP server
  starts against the same `--base` / `UNBOX_BASE`, it automatically leases an
  isolated `<base>/agents/mcp-<pid>` directory so parallel agents never hijack
  or stop each other's sessions and each appears as its own live tab in
  `unbox watch` / `unbox sessions`. Added `session {action: "start", fresh: true}`
  to cleanly replace any abandoned session in the agent's leased base,
  accepted `res: "WIDTHxHEIGHT"` shorthand on `session`, auto-inferred PNG
  format when `screenshot {save_name: "*.png"}` omits `format`, upgraded
  cross-panel `compat` hover approach (`40ms` dwell + 2-step motion on long
  jumps), and added frame-fresh capture synchronization (immediate
  `wl_surface.frame` callback flushing, post-input commit settling on
  `screenshot`/`after`/`wait stable`, `frame_age_ms` metadata, `350ms` default
  `settle_ms` and `450ms` `after` settle cap).
- **Full XKB/numpad keymap, pre-type pointer targeting, and batch ergonomics**:
  added full numpad (`KP_0`-`KP_9`, `KP_Decimal`, `KP_Enter`, `KP_Add`,
  `KP_Subtract`, `KP_Multiply`, `KP_Divide`, `KP_Equal`), `F13`-`F24`, right
  modifiers, and XKB punctuation aliases with helpful unknown-key errors; added
  optional `x`/`y` pre-move targeting on `type` for pointer-routed apps; added
  screen-aligned `grid` labels on cropped regions and `after` captures plus
  compact `quality: 70` thumbnails; added per-step compact `trace`,
  `continue_on_error: true`, and forgiving/clear `step.args` object validation
  on `batch`; and surfaced `popup_count`/`popups` whenever Wayland popups are
  open.
- **Live preview (`unbox watch` / `unbox live`) and host-wide session
  registry (`unbox sessions`)**: added a user-private (`0700`) session registry
  under `$XDG_RUNTIME_DIR/unbox-sessions` (or `/tmp/unbox-sessions-<uid>`)
  updated on start/stop with automatic stale PID pruning so human operators can
  discover and switch between all active CLI and MCP sessions across custom
  `--base` / `UNBOX_BASE` paths (`Tab`, `1-9`, `l` picker, `--session`,
  `--list`). Added non-blocking `Subscribe` live streaming on `ctl.sock` with
  frame-generation delta skipping and real-time `AgentEvent` telemetry that
  never starves active RPCs. Opens a crisp pure-Rust native Linux desktop GUI
  window (`winit` + `softbuffer` on Wayland/X11) by default (with `--tui`
  Kitty / Sixel / 24-bit TrueColor half-block fallback), featuring clickable
  session tabs and picker, fading cursor comet trails, expanding click ripples,
  active drag vectors, a toggleable spring-damped "Skydive" follow-cam (`f`),
  and a sleek live HUD/action ticker (`o`, `c`, `p`, `q`).
- **Focused-window default on `windows`**: omitting `window` on `maximize`,
  `focus`, `close`, `resize`, or `move` now targets the focused (or topmost)
  window instead of failing with `invalid_args`.
- **Reliable Wayland modifier & hotkey pacing**: `type {action: "hotkey"}`,
  shifted keys, clipboard paste, and modified clicks now flush and pause briefly
  after pressing modifiers so Wayland clients apply `wl_keyboard.modifiers`
  before the main key or button press, and pause cleanly after releasing keys.
- **Better `expect_change` timing**: raised default `settle_ms` from 60ms to
  200ms (still returning immediately on the first 16ms tick that sees a diff),
  preventing false `no_change` errors on software-rendered OpenGL UIs.
- **Compact `batch` output**: `batch` now defaults to `compact: true`, omitting
  repetitive unlabeled `click`/`type`/`wait` boilerplate so 150+ step batches
  stay tiny and never get truncated (pass `compact: false` for full step logs).
- **Hardware GPU rendering (`GlesRenderer` + `zwp_linux_dmabuf_v1`) by default
  with CPU fallback**: when a usable `/dev/dri` render node is present, UnBox
  automatically initializes a headless hardware `GlesRenderer` via
  `EGL_EXT_platform_device` and advertises `zwp_linux_dmabuf_v1` (with v4
  default feedback), so Vulkan and OpenGL GUI apps render on the real GPU
  without software-renderer artifacts (pass `--no-gpu` to force Pixman CPU
  rendering).
- **Painted-frame readiness on `exec --bg` and smoother submenu interaction**:
  `wait_window_ms` now waits for the new window to commit a non-zero,
  non-uniform painted frame before returning; clicking an already-focused window
  no longer re-sends redundant `configure`/`set_focus` events that could disrupt
  open popup menus; and pointer moves/clicks include a subtle approach step and
  hover settle so nested submenus trigger reliably.
- **Auto-saved screenshot paths**: every `screenshot` (unless `no_image: true`
  without `save_name`) now auto-saves to `<base>/shots/shot-NNNN.<ext>` and
  always populates `meta.path`, so agents in harnesses that offload MCP image
  blocks to restricted directories can read or embed `meta.path` on the first
  shot without retrying with `save_name`.
- **Built-in Flatpak runtime support**: installed Flatpak apps now launch
  natively inside UnBox's kernel sandbox via bare command name, Flatpak app ID,
  or `flatpak run <app-id>` without nested `bwrap`. UnBox mounts the Flatpak
  runtime (`/usr`), app (`/app`), and extensions (GL/Vulkan/codecs/etc.)
  directly before `pivot_root` while ignoring Flatpak permission-widening flags
  so UnBox's immutable policy, Landlock, and seccomp stay enforced.
- **Rich self-contained MCP `instructions`**: teaches agents the full UnBox
  workflow (including native Flatpak launching, grid/region targeting,
  `expect_change` vs `wait {kind: "stable"}`, scroll directions, and compact
  batches) directly inside the MCP handshake with no prompt over-explaining.
- **Strict JSON-RPC 2.0 notification compliance**: ignores all notifications
  with no `id` or `notifications/*`, handles `resources/list`,
  `resources/templates/list`, `prompts/list`, and `logging/setLevel`, and
  negotiates `protocolVersion`.
- **Computer-use throughput and latency upgrades**: added dirty-generation
  cached offscreen framebuffers (skipping redundant renders and readbacks), an
  event-driven `poll()` daemon loop, keep-alive Unix RPC sockets with native
  daemon-side `batch` execution (skipping intermediate screenshot encoding),
  `memcmp`-based `WaitKind::Stable` replacing SHA-256, fast PNG encoding and
  single-pass RGBA-to-RGB JPEG encoding, edge-narrowing `diff_rgba_bbox`,
  coalesced-Shift typing with `method` (`auto`/`keys`/`paste`) and 4ms default
  `delay_ms`, `screenshot {if_changed: true}` with a rolling cap of 64
  auto-saved shots, cached `boot_id`, and single-pass extension directory
  scanning with early host-path short-circuits in `flatpak.rs`.
- **Wayland popup grabs, unconstraining, and hover/hotkey polish**: wired
  Smithay's `PopupManager::grab_popup` with `PopupPointerGrab` and
  `PopupKeyboardGrab` so menus, submenus, and popups dismiss cleanly on outside
  clicks and `Escape`, unconstrain inside output bounds, receive 60Hz frame
  callbacks, and hit-test accurately when overhanging parent windows; added
  frame-synced pointer hover approach (`16ms` + `25ms` dwell in `compat` pace),
  initial `wl_pointer.enter` on window focus, frame-synced hotkey modifier
  hold (`20ms`/`30ms`), bumped `compat` default `hold_ms` to `50ms`, added
  post-change quiet-frame settling on `after` captures, noise-tolerant diffing
  (`4/255`) with `changed_pct`, and Wayland `popup_delta`/`popups` transition
  hints on `click` and `type`.
- **Live cursor & crosshair alignment overlay**: screenshots (and `after`
  captures) now draw a high-contrast pointer arrow at the live cursor position
  with translucent cyan full-screen alignment hairlines, a 14px clearance gap
  around the hotspot so target UI stays readable, and compact edge coordinate
  badges (opt out with `cursor: false`), plus `pointer: [x, y]` in metadata.
  Drawn strictly after `sample` and framebuffer diffs so pixel checks stay
  exact.
- **Action + observation fusion (`after`)**: `click` and `type` now accept
  `after: "changed_crop" | "full" | "thumbnail"` (plus `crop_pad`, default 24)
  to return a cropped or full post-action JPEG in the same RPC round trip.
- **Parameterized `batch` (`vars`, `repeat`, `assert`)**: raised the expanded
  step cap to 500, added top-level `vars` with `${var}` substitution
  (preserving native JSON types for exact placeholders), nested `repeat`
  blocks (count or item array with `${index}`), and lightweight `assert` steps
  (`pixel_equals`, `window_exists`, `file_exists`).
- **Scoped `region` diffs, popup bounds, fast input pace, and binary `files`**:
  `wait` (`stable`/`change`) and `click`/`type` diff checks now honor optional
  `window` and `region` scoping; `windows {action: "list"}` reports live
  `popups` bounds; `click`/`type` accept `pace: "fast"` (and `type` `auto`
  pastes above 128 ASCII chars); `files` supports binary base64 payloads up to
  10 MiB with auto-detection on `get`, lists `shots`, and persists
  `/sandbox/out` under `<base>/out` across `session stop`.
- **Reliability fixes**: restricted RPC keep-alive retries to pre-delivery
  stale sockets (never replaying read timeouts), moved `expect_change`
  baseline capture after hover settles on `click`/`drag`, refreshed window
  geometry after pumping on `windows` mutations, added fast-fail stderr
  reporting for dead `exec --bg` launches, propagated GPU-to-Pixman fallback
  into `policy.gpu`, keyed `if_changed` on full capture parameters while
  bypassing encode for `no_image` probes and intermediate batch shots, failed
  cleanly on missing explicit `flatpak run` targets, and added strict numeric
  range validation on MCP inputs.

## 2.1.0

Computer-use ergonomics and reliability upgrades from real-world GUI testing:

- **Auto-hover and safer click defaults**: `click` now warps the pointer and
  pumps `hover_ms` (default 20ms) before pressing with `hold_ms` (default 35ms),
  fixing missed clicks on hover-sensitive UI widgets.
- **Pixel diff feedback and fail-fast clicks**: `click` and `type` now accept
  `check_change: true` (returns `changed` and `changed_box: [x, y, w, h]`) and
  `expect_change: true` (fails with `no_change:` so batches stop immediately on
  missed clicks).
- **`wait {kind: "change"}`**: waits until framebuffer pixels change and returns
  the changed bounding box.
- **Clearer `scroll` API**: `click {action: "scroll"}` now accepts
  `direction: "up" | "down" | "left" | "right"` and positive `amount`.
- **Upgraded `screenshot`**: automatic faint half-step dashed sub-grid when
  `grid >= 40`, `mark: "last"` crosshair on the last click, `save_name` to save
  into the session shots dir in one call, exact RGB hex pixel `sample` points,
  and `no_image: true` for fast probes.
- **Upgraded `batch`**: raised limit from 50 to 200 steps, added optional
  `step_delay_ms` and per-step `label`, and added `exec` and `clipboard` step
  support.
- **Detached daemon persistence**: `internal-daemon` now spawns in its own
  process group (`process_group(0)`) so sessions persist cleanly across
  short-lived callers until explicitly stopped.
- **MCP annotations**: marked read-only tools (`screenshot`, `wait`) with
  `readOnlyHint: true`.

## 2.0.0

Complete ground-up architectural rewrite focused on simplicity, zero external
runtime dependencies, and defense-in-depth kernel sandboxing:

- **Single self-contained binary (`unbox`)**: removed `unbox-approval`,
  `bwrap`, `sway`, `grim`, `convert`, `import`, `xdotool`, `wl-copy`,
  `wl-paste`, `xkbcli`, `zenity`, `gdbus`, `notify-send`, and `dbus-daemon`.
- **Embedded headless Wayland compositor (`unbox-compositor`)**: powered by
  Smithay + Pixman with direct RGBA framebuffer capture, pure-Rust PNG/JPEG
  encoding, coordinate grid and crosshair overlays, direct pointer/keyboard
  injection, exact client PID tracking, and in-process clipboard.
- **Built-in Linux kernel sandbox (`unbox-sandbox`)**: direct Linux namespaces
  (user, mount, PID, IPC, UTS, net), `pivot_root`, invisible host `$HOME`,
  declarative `--ro` / `--cow` (overlayfs) / `--rw` (+ write guards), Landlock
  LSM, cBPF seccomp filter, `RLIMIT_NPROC`, and `PR_SET_PDEATHSIG(SIGKILL)`.
- **Minimal 10-tool MCP contract (`unbox-mcp`)**: replaced the 32-tool sprawl
  with `session`, `exec`, `windows`, `screenshot`, `click`, `type`, `wait`,
  `clipboard`, `files`, and `batch`.
