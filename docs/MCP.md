# MCP contract

`unbox mcp` is a stdio JSON-RPC 2.0 server for isolated headless Wayland
desktop sessions (supporting both single-session callers and multiple
concurrent isolated sessions over one shared MCP process).

**Contract version:** 2.3.2
**Tool count:** 10
**Schema owner:** `crates/unbox-mcp/src/tools.rs`

## Transport & Media

- One JSON object per line on stdin/stdout (max 16 MiB), protocol `2025-06-18`.
- Methods: `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`, `resources/list`, `resources/templates/list`, `prompts/list`, `logging/setLevel` (other `notifications/*` without `id` are ignored silently; `tools/call` caps concurrency at 32 in-flight calls).
- Success returns one JSON text block plus an optional base64 `image` block (on screenshots and `after` captures).
- Optional host CLI flags control inline image size while still saving captures to `path` / `shot_path` at their requested scale (`0.5x` for `after: "thumbnail"`; `1:1` for `after: "full"`, `after: "region_crop"`, and `screenshot`):
  - `--max-inline-bytes <BYTES>`: positive byte cap that re-encodes oversized inline previews to compact lossy WebP (with progressive JPEG fallback), setting `inline_preview: true`, `inline_bytes`, and `inline_format`.
  - `--no-inline-images`: omits inline `image` blocks and sets `inline_omitted: true`.
- Errors return `isError: true` with a prefixed code (`invalid_args:`, `no_session:`, `window_not_found:`, `timed_out:`, `no_change:`, `assertion_failed:`, `human_in_control:`, `sandbox_error:`, `protocol_error:`, `not_found:`, `io_error:`). On `timed_out:`, `no_change:`, and `human_in_control:` errors with `after` set (or automatically on `human_in_control:`), the settled capture is saved (`(shot: <path>)`) and attached.

## Security & Multi-Session Isolation

- Initial sandbox policy is declared only by the host user (`--ro`, `--cow`, `--rw`, `--allow-type-file`, `--net`, `--gpu`, `--no-gpu`, `--xwayland`, `--allow-32bit`, `--max-procs`, `--no-sandbox`). GPU passthrough (`/dev/dri` + GLES/dmabuf) is automatic when usable, falling back to Pixman CPU rendering.
- No MCP tool can self-approve host mounts, enable networking, or disable sandboxing. `session {action: "request_access"}` opens a host-side always-on-top approval overlay (`unbox internal-prompt`) with a sensitive-path blocklist, 500ms arming cooldown, 60s auto-deny, and one-click `Safe COW` downgrade for `rw`.
- Sessions detach cleanly and persist across callers until stopped by the user (`unbox stop <session_id>`, `unbox watch` STOP button) or explicit `session {action: "stop"}` (with exited daemon children reaped cleanly).
- Strict session isolation: each `session {action: "start"}` generates an unguessable 96-bit `session_id` on an isolated base and never adopts or overwrites another live daemon. Display `name`s are for `unbox watch` only (never lookup/attach keys). `status` and errors never enumerate sibling sessions.
- Every tool accepts optional `session` (exact `session_id`); omitting it works only for a single session owned by this MCP process, fails fast when 2+ sessions are live, and allows explicit cross-process re-attach only when the exact `session_id` is supplied.

## Common Validation Rules

- All 10 tools reject unknown top-level argument keys with `invalid_args:` (passing `from_x`/`from_y` to `click` returns an explicit hint to use `x`/`y` with `to_x`/`to_y`).
- Coordinate arguments (`x`, `y`, `dx`, `dy`, `to_x`, `to_y`, `points`, `sample`, `region`, `mark`) accept finite JSON floats and round them to integers.
- When `window` is unset, `grid`, `cursor`, `sample`, and `mark: [x, y]` all use screen-absolute coordinates (even when `region` is set).

## Tool Overview (10)

| Tool | Purpose |
|---|---|
| `session` | Start, inspect, resize, stop isolated sessions, request host access approval, or pause for human takeover in `unbox watch`. |
| `exec` | Run shell commands or launch GUI apps inside the sandbox. |
| `windows` | List toplevel windows and live popups; focus, close, resize, move, or maximize. |
| `screenshot` | Capture framebuffer (full/window/region or stitched `regions`) with optional grid, mark, cursor, `sample`, or `find_color`. |
| `click` | Send pointer input (`click`, `move`, `drag`, `drag_path`, `scroll`, `down`, `up`) with change checks and `after` capture. |
| `type` | Send keyboard input (`type`, `key`, `hotkey`, `down`, `up`, `release`), single-call form fills, and redacted `text_file` typing. |
| `wait` | Wait for time, window open/close, pixel stability (`max_change_pct`), or pixel change (`min_change_pct`, `since_last_shot`) with optional `wait_ms` settle and `after`. |
| `clipboard` | Complete MIME-aware isolated compositor clipboard (text, HTML, images, binary via base64/files, `mimes`, `clear`). |
| `files` | Transfer UTF-8 or base64 files (max 10 MiB) through `/sandbox/in` and `/sandbox/out`. |
| `batch` | Run up to 500 expanded steps in one round trip with `vars`, `repeat`, `assert`, and fused final capture. |

## Tool Reference

### `session`

- **Args:** `session` (exact `session_id`); `action`: `status` (default), `start`, `stop`, `resize`, `request_access`, `request_human`; `width` (320 to 3840), `height` (240 to 2160), or `res` (`WIDTHxHEIGHT`); `name` (display label for `unbox watch`, max 32 chars); `fresh` (false); `xwayland` (optional bool).
- **`request_access` args:** `reason` (required), `net` (false), `mounts` (`[{source, mode?: "ro"|"cow"|"rw", target?}]`, max 8).
- **`request_human` args:** `reason` (required), `timeout_ms` (120000, 5000 to 600000), `after` (`none`, `changed_crop`, `full`, `thumbnail`), `grid` (0).
- **Behavior:** `start` creates a fresh isolated session (unless an exact `session_id` is passed to attach/restart), returning `session_id`, `stop_command` (`unbox stop <session_id>`), `name`, `base`, `shots_dir`, `out_dir`, `in_dir`, `isolated`, `active_sessions`, and `xwayland`. `request_access` returns `approved`, `status`, and `decision`; grants apply on the next `exec`. `request_human` sends a critical desktop notification (`notify-send` when available), flags urgent attention on `unbox watch`, and displays a `HUMAN NEEDED` banner (where the user can toggle `[CONTROL]` with `F9` or `Ctrl+Alt+G` to interact directly and click `RESUME AGENT` or `CANCEL`), returning `ok`, `status` (`"resumed"`, `"cancelled"`, `"timed_out"`), and optional `after` capture. Manual `[CONTROL]` in `unbox watch` automatically pauses mutating agent calls (including in-flight batches) until released (`F9`, `Ctrl+Alt+G`, window unfocus, or the `RELEASE` button when unlocked), then returns `human_in_control:` with a fresh gridded screenshot so stale agent actions never collide with human input. `stop` is idempotent for missing sessions.

### `exec`

- **Args:** `command` (required); `background` (false); `timeout_ms` (30000, 100 to 300000); `cwd`; `wait_window_ms` (default 10000 if `background`, else 0; max 15000); `maximize` (default `true` if `background`); `after` (`none`, `changed_crop`, `full`, `thumbnail`); `grid` (0, 0 to 1000).
- **Behavior:** Runs binaries or packaged Linux app IDs (Flatpak runs natively without nested `bwrap`). Background launches wait up to `wait_window_ms` for the first non-blank painted frame, auto-maximize the new window when `maximize: true`, attach optional `after` + `grid` captures, and fail fast with stderr (plus a generic nested-sandbox hint when applicable) if the process exits non-zero before opening a window.

### `windows`

- **Args:** `action`: `list` (default), `focus`, `close`, `resize`, `move`, `maximize`; `window` (id or title/app_id substring; defaults to focused window); `x`, `y`, `width`, `height`.
- **Behavior:** `list` returns toplevel `windows` and live `popups` bounds; mutating actions return refreshed geometry after pumping.

### `screenshot`

- **Args:** `window`; `region` `[x, y, w, h]`; `regions` (1 to 8 `[x, y, w, h]` screen crops, exclusive with `region`/`window`); `format` (`jpeg` default, or `png` when `save_name` ends with `.png`); `quality` (80, 1 to 100); `scale` (1.0, 0.1 to 4.0); `grid` (0, 0 to 1000); `mark` (`[x, y]` or `"last"`); `save_name`; `sample` (`[[x, y], ...]`, max 256); `find_color` (`{hex, tolerance?: 8}`); `no_image` (false); `if_changed` (false); `cursor` (true).
- **Behavior:**
  - Flushes pending Wayland frame callbacks and settles recent commits (`frame_age_ms`).
  - Auto-saves to `<base>/shots/shot-NNNN.<ext>` (rolling cap 64) or `<base>/shots/<save_name>` unless `no_image: true` without `save_name` (which skips encoding).
  - Draws live pointer + cyan alignment hairlines (14px tip clearance) and edge badges after sampling/diffing; automatically suppresses the frozen cursor overlay and stale `pointer` metadata when `pointer_constraint` is `"locked"` (and attaches `pointer_lock_hint` once per transition into `"locked"`).
  - `regions` stitches 1 to 8 screen crops into one labeled contact-sheet image (capped at 3840x2160 total pixels) and returns per-tile `regions` metadata (`index`, `rect`, `tile_origin`, `width`, `height`, `sha256`).
  - `find_color` scans pre-overlay pixels in O(1) memory for `#RRGGBB` within `tolerance` and returns `color_match` (`found`, `count`, `pct`, screen-absolute `bbox`, and `centroid`).
  - `grid` renders screen-aligned labels at any `scale`, uses 2x labels only when `min(w, h) >= 500` and scaled step `>= 64px` (staying 1x on narrow crops/tight grids and skipping colliding labels), and omits dashed half-step sub-grids below 64px spacing.
  - `sample` reads exact pre-overlay RGB hex (screen-absolute when `window` is unset, even with `region`). `if_changed: true` skips encoding/saving unchanged frames (`unchanged: true`, `skipped: true`).

### `click`

- **Args:** `action`: `click` (default), `move`, `drag`, `drag_path`, `down`, `up`, `scroll`; `x`, `y`, `to_x`, `to_y`; `dx`, `dy` (-10000 to 10000), `steps` (1 to 200); `points` (`[[x, y], ...]`, 1 to 200); `window`; `button` (1, 1 to 5); `count` (1, 1 to 5); `pace`: `compat` (default), `fast`, `slow`; `hover_ms` (40/0/80); `hold_ms` (50/8/110); `duration_ms` (10 to 5000, default 150 for drag); `direction` (`up`/`down`/`left`/`right`), `amount` (3, 1 to 50), `scroll_dx`/`scroll_dy`; `modifiers`; `region`; `check_change` (false), `expect_change` (false), `min_change_pct` (0, 0 to 100), `settle_ms` (350, 20 to 3000), `wait_ms` (0, 0 to 15000); `after`: `none` (default), `changed_crop`, `region_crop`, `full`, `thumbnail`; `crop_pad` (24, 0 to 200); `grid` (0).
- **Behavior:**
  - Supports Wayland relative pointer motion and pointer constraints. Under `pointer_constraint: "locked"`, absolute `x`/`y`/`to_x`/`to_y`/`drag_path` fail fast with `invalid_args:`, `click {dx, dy}` moves relatively and clicks in one call (use `action: "move"` to aim first), and omitting coords on `click` clicks in place. Large relative moves (>24px) auto-step at a uniform ~16px/step cadence (up to 100 steps) when `steps` and `duration_ms` are omitted (pass `steps: 1` for a single raw delta).
  - `drag_path` (or `drag` with `points`) holds the button across 2 to 200 interpolated waypoints (1 point clicks/dabs). `drag` and multi-point `drag_path` add a final-endpoint dwell (`16ms` compat, `24ms` slow, `0ms` fast) before mouse-up so smoothed strokes do not truncate.
  - `modifiers` are deduplicated and flushed on release.
  - Change checks capture baseline after hover settles, ignore `<= 4/255` noise, enforce `min_change_pct` (relative to `region`), report `changed`, `changed_box`, `changed_pct`, `popups`, and `popup_delta`, and settle briefly before `after` capture (`full`, `thumbnail`, and `region_crop` also attach on `no_change:` errors).

```json
{"action": "drag", "x": 100, "y": 200, "to_x": 400, "to_y": 200, "after": "thumbnail"}
{"action": "drag_path", "points": [[100, 100], [180, 140], [260, 110]], "pace": "compat"}
```

### `type`

- **Args:** `action`: `type` (default), `key`, `hotkey`, `down`, `up`, `release`; `text`; `text_file`; `key`; `combo`; `x`, `y`; `window`; `pace`: `compat` (default), `fast`, `slow`; `delay_ms` (type: 4/1/100 up to 250; key: 20/1/100 up to 5000); `hold_ms` (`key` only, 1 to 10000); `method`: `auto` (default), `keys`, `paste`; `focus_click` (false, or `true` / `1..3` clicks, requires `x`/`y`); `clear` (false, `type` only); `submit` (false, `type` only); `region`, `check_change`, `expect_change`, `min_change_pct`, `settle_ms`, `wait_ms`, `after`, `crop_pad`, `grid`.
- **Behavior:**
  - Supports XKB/numpad keys (`KP_0`-`KP_9`, `KP_Decimal`, `KP_Enter`, `KP_Add`/`Subtract`/`Multiply`/`Divide`), `F1`-`F24`, right modifiers, and punctuation aliases. Deduplicates modifiers and coalesces Shift across runs.
  - Form-fill shorthand: `x`/`y` + `focus_click` focuses the field, `clear: true` sends `ctrl+a` + `BackSpace`, and `submit: true` sends `Return` after typing.
  - `method: "auto"` types `<= 128` ASCII chars via keys and pastes longer/non-ASCII text via isolated clipboard.
  - `text_file` (<= 4096B UTF-8, exclusive with `text`) types via keystrokes without exposing contents in responses or logs (preapproved for `/sandbox/in` and `--allow-type-file`; other host files prompt the human; sensitive paths are hard-blocked).

```json
{"x": 1040, "y": 248, "focus_click": true, "clear": true, "text": "FF0000", "submit": true}
```

### `wait`

- **Args:** `kind`: `time` (default), `window`, `window_gone`, `stable`, `change`; `window`; `region` `[x, y, w, h]`; `ms` (500, 0 to 180000); `timeout_ms` (5000, 50 to 300000); `quiet_ms` (300, 50 to 10000); `min_change_pct` (0, 0 to 100, `change` only); `max_change_pct` (0, 0 to 100, `stable` only); `since_last_shot` (auto, `change` only); `wait_ms` (0, 0 to 15000); `after` (`none`, `changed_crop`, `region_crop`, `full`, `thumbnail`); `crop_pad` (24); `grid` (0).
- **Behavior:**
  - `stable` waits for commits to stop (or stay within `max_change_pct` changed pixels at `4/255` noise tolerance against the stability anchor frame, throttled to 100ms diffs) for `quiet_ms`, waiting briefly for an initial post-input commit when called right after input, and reports `commits_seen` and `frame_age_ms` (plus `last_change_pct` when `max_change_pct > 0`).
  - `change` supports `min_change_pct` (`4/255` noise tolerance, 100ms diff throttle on video streams) and reports last/peak observed `%` on timeout.
  - `since_last_shot` (optional bool, `change` only): when omitted, automatically diffs against the last `screenshot`/`after` capture if no input occurred since (otherwise diffs against `now`). Pass `true`/`false` to override explicitly; reports `baseline: "last_shot"|"now"` and `already_changed: true` when an earlier transition already finished.
  - `wait_ms` adds an extra post-condition settle dwell (0 to 15000ms) after the wait succeeds and before capturing `after` (useful for fade/loading transitions).
  - Optional `after` and `grid` attach a settled capture on both success and `timed_out:`.

### `clipboard`

- **Args:** `action`: `read`, `write`, `mimes`, or `clear` (required); `text`; `html`; `mime`; `base64`; `file` + `dir` (`in` default, `out`, `shots`); `save_name` (saves raw read bytes to `/sandbox/out/<save_name>`); `encoding` (`auto` default, `utf8`, `base64`).
- **Behavior:** Complete MIME-aware isolated Wayland + X11 clipboard (10 MiB hard cap; overwriting, clearing, or client-copy immediately frees previous compositor buffers; host clipboard is never touched). `read` returns `text` for text MIME types, an inline image block for `image/{png,jpeg,webp}` (when `save_name` is unset), or `base64` for arbitrary binary.

### `files`

- **Args:** `action`: `list`, `put`, `get` (required); `name` (no path separators, no symlinks); `text` or `base64` (max 10 MiB, exclusive, for `put`); `encoding`: `auto` (default), `utf8`, `base64` (for `get`); `overwrite` (false).
- **Behavior:** Transfers files strictly through `/sandbox/in` (`put`) and `/sandbox/out` (`get`, persists across `session stop`); `list` enumerates `in`, `out`, and `shots`.

### `batch`

- **Args:** `vars` (object); `step_delay_ms` (0, 0 to 2000); `compact` (true); `continue_on_error` (false); `after` (`none`, `changed_crop`, `full`, `thumbnail`); `grid` (0, 0 to 1000); `steps` (1 to 500 expanded items).
- **Step forms:**
  - Action step: `{label?, tool, args}` where `tool` is `click`, `type`, `wait`, `windows`, `screenshot`, `exec`, `clipboard`, or `assert`.
  - Repeat block: `{label?, repeat: N | [...], steps: [...]}` (no top-level `tool`/`args`; binds `${index}` and object keys or `${item}`).
- **`assert` args:**
  - `pixel_equals`: `{kind: "pixel_equals", x, y, hex: "#RRGGBB", tolerance?: 0..255, negate?}`
  - `window_exists`: `{kind: "window_exists", window?, negate?}`
  - `file_exists`: `{kind: "file_exists", name, dir?: "out"|"in"|"shots", min_bytes?, negate?}`
- **Behavior:**
  - Individual `click`/`type` steps support per-step `pace` and `wait_ms`. Top-level `after` + `grid` attach a settled JPEG capture on completion AND automatically attach a failure capture (`shot_path` + image) on mid-batch failure when the failing step did not already attach one. Appending a trailing `screenshot` step also fuses final capture while skipping image encoding for intermediate unsaved screenshots.
  - Exact `"${var}"` preserves native JSON types; stringified JSON object `args` are auto-parsed; expanded batch payloads are capped at 16 MiB.
  - `clipboard` steps with `action: "write"` and `file` resolve against the active session's `in`/`out`/`shots` directory.
  - With `compact: true`, `steps` omits routine `click`/`type`/`wait`/`screenshot` payloads while keeping `trace` (with labels), `last_screenshot`, data-bearing `exec`/`clipboard`/`windows`/sampled steps, non-shot `changed` diffs, and errors under `continue_on_error`.
  - Pre-execution validation fails fast with `validation_error_step`, `completed_steps: 0`, exact expanded step counts when > 500, and a repeat-block hint on nested `tool: "batch"`. If a batch aborts early on step error or human takeover after pressing `down` keys/buttons, UnBox automatically releases those held inputs.

```json
{
  "vars": {"hex_x": 1040, "hex_y": 248},
  "steps": [
    {"label": "set-red", "tool": "type", "args": {"x": "${hex_x}", "y": "${hex_y}", "focus_click": true, "clear": true, "text": "D62828", "submit": true}},
    {"label": "verify-swatch", "tool": "assert", "args": {"kind": "pixel_equals", "x": 1015, "y": 210, "hex": "#D62828", "tolerance": 8}},
    {"label": "snap", "tool": "screenshot", "args": {"scale": 0.5, "grid": 100}}
  ]
}
```
