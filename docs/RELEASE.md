# Release notes

## 2.2.0

Reliability, ergonomics, and self-documenting MCP instructions based on pure-GUI
agent runs:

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
