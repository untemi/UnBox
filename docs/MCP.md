# MCP contract

`unbox mcp` is a stdio JSON-RPC 2.0 server for isolated headless desktop
sessions (supporting both single-session callers and multiple concurrent
isolated sessions over a single shared MCP process).

**Contract version:** 2.3.0
**Tool count:** 10
**Schema owner:** `crates/unbox-mcp/src/tools.rs`

## Transport

- One JSON object per line on stdin and stdout (maximum 16 MiB).
- Protocol version: `2025-06-18`.
- Methods: `initialize`, `notifications/initialized`, `ping`, `tools/list`,
  `tools/call`.
- Tool success returns `content` with one JSON text block and, for screenshots
  (unless `no_image: true`) or `click`/`type`/`wait` with `after` enabled, one
  base64 `image` block. For MCP hosts with small inline media limits, `unbox mcp`
  accepts `--max-inline-bytes <BYTES>` (re-encodes oversized inline images into
  a compact JPEG preview fitting under `<BYTES>` while still saving the full
  requested capture at `path` / `shot_path`, setting `inline_preview: true` and
  `inline_bytes`) or `--no-inline-images` (saves to `path` / `shot_path` and
  returns JSON metadata only, setting `inline_omitted: true`).
- Tool errors return `isError: true` with a prefixed text message
  (`invalid_args:`, `no_session:`, `window_not_found:`, `timed_out:`,
  `no_change:`, `assertion_failed:`, `sandbox_error:`, `protocol_error:`,
  `not_found:`, `io_error:`).

## Security model

The host user declares the initial sandbox policy when launching `unbox mcp`
(`--ro`, `--cow`, `--rw`, `--allow-type-file`, `--net`, `--gpu`, `--no-gpu`,
`--xwayland`, `--allow-32bit`, `--max-procs`, `--no-sandbox`). GPU passthrough (`/dev/dri` + hardware
GLES/dmabuf) is enabled automatically when a usable host render node is present
and falls back to Pixman CPU rendering otherwise (or with `--no-gpu`). The MCP
server exposes **zero tools** to self-approve host mounts, enable networking, or
disable sandboxing. At runtime, an agent may call
`session {action: "request_access", ...}` to display a host-side always-on-top
native approval overlay (`unbox internal-prompt`) on the user's real desktop;
sensitive credential paths are always hard-blocked, `Allow` is armed only after
a 500ms anti-clickjacking cooldown, the user can downgrade `rw` requests to
overlayfs `cow` with one click, and only explicit human approval updates the
live session policy for subsequent `exec` launches.

Sessions spawned via `session {action: "start"}` detach cleanly into their own
process group and persist across short-lived callers until explicitly stopped
with `session {action: "stop"}` or `unbox stop` (with exited daemon children
reaped cleanly so long-lived MCP processes never accumulate `<defunct>` zombies).
Each live `unbox mcp` process holds an exclusive kernel `flock` lease on its
root base directory (`mcp-owner.lock`); if another live MCP server already owns
that base, or if multiple concurrent sessions are started on the **same** shared
`unbox mcp` process (e.g. a host harness multiplexing multiple agent threads
over one stdio server), each concurrent session automatically leases its own
isolated sub-base (`<base>/agents/mcp-<pid>[-N]`) and dispatches tool calls on
concurrent worker threads without head-of-line blocking. Every tool accepts an
optional `session` (`session_id` or `name`) parameter; omitting `session` works
when zero or one session is active and fails fast with an ambiguity error when
two or more sessions are live on the same MCP server so agents can never
accidentally collide or stop each other's sessions.

## Tool inventory (10)

All 10 tools accept an optional `session` string (`session_id` or `name`,
required whenever multiple sessions run concurrently on a shared MCP server).

| Tool | Arguments and defaults | Behavior |
|---|---|---|
| `session` | `session`; `action`: `status` (default), `start`, `stop`, `resize`, `request_access`; `width`, `height`, or `res` (`WIDTHxHEIGHT`); `name`; `fresh` false; `xwayland` (optional bool, inherits host `--xwayland`); for `request_access`: `reason` (required), `net` false, `mounts` (`[{source, mode?, target?}]`, max 8) | Manage embedded compositor sessions. `start` attaches if a matching session is already running unless `fresh: true` is passed; calling `start` with a distinct `name` or `fresh: true` while another live session is active on the same MCP server automatically leases a brand-new isolated base without disturbing existing sessions (returning `session_id`, `name`, `base`, `isolated`, `active_sessions`, and `xwayland` display when enabled). Setting `xwayland: true` starts an isolated headless Xwayland server + `X11Wm` connected strictly to UnBox's embedded Wayland compositor (single-file socket bind-mount into sandbox `/tmp/.X11-unix/X<N>`, never host X11; requires `Xwayland` on the host). `status` without `session` lists all active sessions when multiple are running. `stop` requires `session` when multiple sessions are active and is idempotent when a named session is already stopped. `request_access` validates paths against a sensitive-path blocklist and opens an always-on-top native approval popup on the host user's real desktop (500ms arming cooldown, 60s auto-deny, optional one-click `Safe COW` downgrade for `rw`); returns `approved: bool` alongside a structured `status` (`"approved"`, `"denied"`, `"timed_out"`, or `"cancelled"`) and `decision`. Approved grants take effect on the next `exec`. |
| `exec` | `command` (required); `background` false; `timeout_ms` 30000; `cwd`; `wait_window_ms` (default 3000 if background, else 0) | Run a shell command or launch a GUI app inside the sandbox (packaged Linux runtimes such as Flatpak work automatically without nested `bwrap`; missing explicit `flatpak run` targets fail cleanly). Background launches fail fast with stderr if the process exits non-zero before opening a window. |
| `windows` | `action`: `list` (default), `focus`, `close`, `resize`, `move`, `maximize`; `window` (id or title/app_id query; optional, defaults to focused window); `x`, `y`, `width`, `height` | Inspect and control Wayland toplevel windows. `list` also returns live `popups` bounds (menus/tooltips), and mutating actions return refreshed geometry after pumping. |
| `screenshot` | `window`; `region` `[x, y, w, h]`; `format` `jpeg` or `png` (default `jpeg`, or `png` when `save_name` ends with `.png`); `quality` 80 (1 to 100); `scale` 1.0 (0.1 to 4.0); `grid` 0 (0 to 1000); `mark` (`[x, y]` or `"last"`); `save_name`; `sample` (`[[x, y], ...]`, max 32); `no_image` false; `if_changed` false; `cursor` true | Capture directly from the compositor framebuffer after flushing pending Wayland frame callbacks and settling recent post-input commits (reports `frame_age_ms`). Draws the live pointer cursor and translucent cyan full-screen alignment hairlines (with a 14px clearance gap around the tip and edge coordinate badges) by default after sampling and diffing, and automatically suppresses the frozen compositor cursor overlay and omits stale `pointer` coordinates when `pointer_constraint` is `"locked"` (set `cursor: false` for a raw capture). Reports `pointer: [x, y]` (when unlocked) and `pointer_constraint` (when active) in metadata. `grid` and `mark` work at any `scale` (including compact `0.5x` captures) and align labels to true clickable screen coordinates even on cropped or scaled regions, drawing softer translucent lines and omitting the dashed half-step sub-grid on compact thumbnails (scaled spacing under 64px) to reduce clutter. Automatically saves to `<base>/shots/shot-NNNN.<ext>` (rolling cap of 64 auto-saved shots) or `<base>/shots/<save_name>` and returns `path` unless `no_image: true` without `save_name` (which also bypasses PNG/JPEG encoding). `if_changed: true` skips encoding, saving, and attaching an image when unchanged for the same format/quality/region/overlays/cursor (`unchanged: true`, `skipped: true`). `sample` reads exact RGB hex colors before overlays. |
| `click` | `action`: `click` (default), `move`, `drag`, `down`, `up`, `scroll`; `x`, `y`, `dx`, `dy`, `steps`, `to_x`, `to_y`; `window`; `button` 1 (1 to 5); `count` 1 (1 to 5); `pace`: `compat` (default), `fast`, or `slow`; `hover_ms` (40 compat, 0 fast, 80 slow); `hold_ms` (50 compat, 8 fast, 110 slow); `duration_ms` (150 for drag; optional for multi-step relative move); `direction` (`up`/`down`/`left`/`right`); `amount` 3; `scroll_dx` 0; `scroll_dy` 0; `modifiers`; `region` `[x, y, w, h]`; `check_change` false; `expect_change` false; `settle_ms` 350; `wait_ms` 0 (0 to 15000); `after`: `none` (default), `changed_crop`, `region_crop`, `full`, `thumbnail`; `crop_pad` 24; `grid` 0 | Send pointer input directly to the compositor (supporting `zwp_relative_pointer_manager_v1` and `zwp_pointer_constraints_v1` locked/confined surfaces). On `action: "move"`, `"click"`, `"drag"`, `"down"`, or `"up"`, pass either absolute `x`/`y` (or `to_x`/`to_y` on `drag`) or relative `dx`/`dy` deltas (-10000 to 10000, mutually exclusive with absolute coordinates) with optional `steps` (1 to 200) and `duration_ms` (10 to 2000). While `pointer_constraint` is `"locked"`, stale `pointer`/`x`/`y` coordinates are omitted from responses, absolute `x`/`y`/`to_x`/`to_y` inputs fail fast with `invalid_args:`, and omitting `x`/`y`/`dx`/`dy` on `action: "click"` clicks in place (no `dx: 0, dy: 0` required). Clicks auto-hover with a frame-synced cross-panel approach before pressing, and the diff baseline is captured after hover settles. `pace: "fast"` reduces input pacing for rapid local bursts; `pace: "slow"` increases hover/hold timings (80ms hover, 110ms hold) for remote-rendered or frame-polled UIs. Optional `wait_ms` pumps an extra post-input delay before settling and capturing `after`. `region` scopes change detection and `after: "region_crop"` to a sub-rectangle. Diff checks immediately flush pending frame callbacks, ignore sub-threshold GPU noise (`4/255`), and report `changed`, `changed_box`, `changed_pct`, `popup_count`/`popups` when popups are open, and `popup_delta` on transitions. All `after` modes (`changed_crop`, `region_crop`, `full`, `thumbnail`) wait a brief quiet window after the first frame commit, support true-screen-coordinate `grid` (including on `thumbnail`), suppress the frozen cursor overlay and stale `pointer` metadata when `pointer_constraint` is `"locked"`, report metadata, `pointer` (when unlocked), `pointer_constraint` (when active), and `frame_age_ms`, and attach the JPEG (`shot_path`) in the same response. `after: "region_crop"` requires `region` and returns a 1:1 cropped JPEG of that exact panel even when `changed` is false. |
| `type` | `action`: `type` (default), `key`, `hotkey`, `down`, `up`, `release`; `text`; `text_file`; `key`; `combo`; `x`, `y`; `window`; `pace`: `compat` (default), `fast`, or `slow`; `delay_ms` (4 for type / 20 for key tap in compat, 1 fast, 100 slow; up to 250 for `type`, up to 5000 for `key`); `hold_ms` (optional on `key`, 1 to 10000); `method`: `auto` (default), `keys`, `paste`; `region` `[x, y, w, h]`; `check_change` false; `expect_change` false; `settle_ms` 350; `wait_ms` 0 (0 to 15000); `after`: `none` (default), `changed_crop`, `region_crop`, `full`, `thumbnail`; `crop_pad` 24; `grid` 0 | Send keyboard input directly to the focused or specified window (supports XKB/numpad keys `KP_0`-`KP_9`, `KP_Decimal`, `KP_Enter`, `KP_Add`, `KP_Subtract`, `KP_Multiply`, `KP_Divide`, `F1`-`F24`, right modifiers, and punctuation aliases). Optional `x`/`y` moves the pointer into a sub-panel before sending keys for pointer-routed apps. Modifiers flush cleanly before the main key press, and consecutive shifted characters coalesce Shift. On `action: "key"`, `hold_ms` (1 to 10000ms) or `delay_ms` (up to 5000ms) holds a single key in one call. On `action: "type"`, `text_file` (mutually exclusive with `text`, max 4096 bytes UTF-8) types a host file's contents strictly via keystrokes without ever exposing the text in MCP responses or watch logs; sensitive credential/system paths are hard-blocked, `/sandbox/in` and human-declared `--allow-type-file <DIR>` paths are preapproved, and other regular host files require explicit host-desktop approval via `unbox internal-prompt`. `method: "auto"` uses keystrokes up to 128 ASCII chars and in-process clipboard paste for longer or non-ASCII text (`"keys"` forces key events; `"paste"` forces paste). Supports `pace`, `wait_ms`, `region`, `check_change`, `expect_change`, `after` (including `region_crop`), and `grid`. |
| `wait` | `kind`: `time` (default), `window`, `window_gone`, `stable`, `change`; `window`; `region` `[x, y, w, h]`; `ms` 500 (0 to 180000); `timeout_ms` 5000 (50 to 300000); `quiet_ms` 300; `min_change_pct` 0 (0 to 100, `change` only); `after`: `none` (default), `changed_crop`, `region_crop`, `full`, `thumbnail`; `crop_pad` 24; `grid` 0 | Wait for time (up to 180s), a window to open/close, framebuffer pixels to change (`change`, timeout up to 300s, returns `changed_box` and `changed_pct`), or framebuffer pixels to stop changing (`stable`, which flushes pending frame callbacks, waits briefly for an initial post-input commit when called right after input, and reports `commits_seen` and `frame_age_ms`). `stable` and `change` honor optional `window` and `region` scoping. On `kind: "change"`, `min_change_pct` enables noise-tolerant (`4/255`) percentage thresholding (diff-throttled to 100ms on continuous streams) so small animated spinners or video jitter do not resolve early, and timeout errors report the last observed percentage. Optional `after` (`full`, `thumbnail`, `changed_crop`, or `region_crop` requiring `region`) and `grid` attach a settled post-wait capture directly in the same response. |
| `clipboard` | `action`: `read`, `write`; `text` | Read or write the isolated compositor clipboard (host clipboard is never touched). |
| `files` | `action`: `list`, `put`, `get`; `name`; `text` or `base64` (max 10 MiB); `encoding`: `auto` (default), `utf8`, `base64`; `overwrite` false | Exchange UTF-8 or binary files strictly through `/sandbox/in` and `/sandbox/out` (which persists under `<base>/out` across `session stop`), and list `in`, `out`, and `shots`. `get` with `encoding: "auto"` returns `text` for valid UTF-8 and `base64` for binary files. Rejects path separators and symlinks. |
| `batch` | `vars` (object); `step_delay_ms` 0 (0 to 2000); `compact` true; `continue_on_error` false; `steps` (1 to 500 expanded items of `{label?, tool, args}` or `{label?, repeat, steps}` where `tool` is `click`, `type`, `wait`, `windows`, `screenshot`, `exec`, `clipboard`, or `assert`) | Run a parameterized multi-step sequence in one daemon-side RPC round trip (skipping image encoding for intermediate unsaved screenshots). Supports `${var}` substitution (preserving native JSON types for exact `"${var}"`), nested `repeat` blocks (integer count or array of objects/values binding `${index}`), lightweight `assert` steps (`pixel_equals`, `window_exists`, `file_exists`), compact per-step `trace` summaries even when `compact: true`, and optional `continue_on_error: true`. Validates top-level keys on every regular and `repeat` step object (`label`, `tool`, `args`, `repeat`, `steps`) and fails fast with `invalid_args:` when tool parameters are placed outside `"args": {...}`. Stringified JSON object `args` are auto-parsed; non-object `args` fail fast with `step[i].args must be a JSON object`. Validation failures report `validation_error_step` and `completed_steps: 0`. Attaches the last captured image. |
