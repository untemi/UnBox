# MCP contract

`unbox mcp` is a stdio JSON-RPC 2.0 server for one isolated headless desktop
session.

**Contract version:** 2.2.0
**Tool count:** 10
**Schema owner:** `crates/unbox-mcp/src/tools.rs`

## Transport

- One JSON object per line on stdin and stdout (maximum 16 MiB).
- Protocol version: `2025-06-18`.
- Methods: `initialize`, `notifications/initialized`, `ping`, `tools/list`,
  `tools/call`.
- Tool success returns `content` with one JSON text block and, for screenshots
  (unless `no_image: true`), one base64 `image` block.
- Tool errors return `isError: true` with a prefixed text message
  (`invalid_args:`, `no_session:`, `window_not_found:`, `timed_out:`,
  `no_change:`, `sandbox_error:`, `protocol_error:`, `not_found:`).

## Security model

The host user declares the sandbox policy when launching `unbox mcp`
(`--ro`, `--cow`, `--rw`, `--net`, `--gpu`, `--no-gpu`, `--allow-32bit`,
`--max-procs`, `--no-sandbox`). GPU passthrough (`/dev/dri` + hardware
GLES/dmabuf) is enabled automatically when a usable host render node is present
and falls back to Pixman CPU rendering otherwise (or with `--no-gpu`). The MCP
server exposes **zero tools** to widen host mounts, enable networking, or
disable sandboxing.

Sessions spawned via `session {action: "start"}` detach cleanly into their own
process group and persist across short-lived callers until explicitly stopped
with `session {action: "stop"}` or `unbox stop`.

## Tool inventory (10)

| Tool | Arguments and defaults | Behavior |
|---|---|---|
| `session` | `action`: `status` (default), `start`, `stop`, `resize`; `width`, `height` | Manage the embedded compositor session. `start` attaches if already running. |
| `exec` | `command` (required); `background` false; `timeout_ms` 30000; `cwd`; `wait_window_ms` (default 3000 if background, else 0) | Run a shell command or launch a GUI app inside the sandbox (packaged Linux runtimes such as Flatpak work automatically without nested `bwrap`). Returns stdout/stderr/exit_code or background PID + window. |
| `windows` | `action`: `list` (default), `focus`, `close`, `resize`, `move`, `maximize`; `window` (id or title/app_id query; optional, defaults to focused window); `x`, `y`, `width`, `height` | Inspect and control Wayland toplevel windows. |
| `screenshot` | `window`; `region` `[x, y, w, h]`; `format` `jpeg` or `png` (default `jpeg`); `quality` 80; `scale` 1.0; `grid` 0; `mark` (`[x, y]` or `"last"`); `save_name`; `sample` (`[[x, y], ...]`, max 32); `no_image` false; `if_changed` false | Capture directly from the compositor framebuffer. Automatically saves to `<base>/shots/shot-NNNN.<ext>` (rolling cap of 64 auto-saved shots) or `<base>/shots/<save_name>` and returns `path` unless `no_image: true` without `save_name`. `if_changed: true` skips encoding, saving, and attaching an image when unchanged (`unchanged: true`, `skipped: true`). `grid >= 40` draws a faint dashed half-step sub-grid automatically. `sample` reads exact RGB hex colors before overlays. |
| `click` | `action`: `click` (default), `move`, `drag`, `scroll`; `x`, `y`, `to_x`, `to_y`; `window`; `button` 1; `count` 1; `hover_ms` 20; `hold_ms` 35; `duration_ms` 150; `direction` (`up`/`down`/`left`/`right`); `amount` 3; `scroll_dx` 0; `scroll_dy` 0; `modifiers`; `check_change` false; `expect_change` false; `settle_ms` 200 | Send pointer input directly to the compositor. Clicks auto-hover before pressing. `direction: "up"` scrolls up (`scroll_dy = -amount`; zoom behavior is app-dependent). `check_change` returns `changed` + `changed_box`; `expect_change` fails with `no_change:` if no pixels changed within `settle_ms` (exits early on first change). |
| `type` | `action`: `type` (default), `key`, `hotkey`, `down`, `up`, `release`; `text`; `key`; `combo`; `window`; `delay_ms` 4; `method`: `auto` (default), `keys`, `paste`; `check_change` false; `expect_change` false; `settle_ms` 200 | Send keyboard input directly to the focused or specified window. Modifiers flush cleanly before the main key press, and consecutive shifted characters coalesce Shift. `method: "auto"` uses in-process clipboard paste for long or non-ASCII text automatically (`"keys"` forces key events; `"paste"` forces paste). Supports `check_change` and `expect_change`. |
| `wait` | `kind`: `time` (default), `window`, `window_gone`, `stable`, `change`; `window`; `ms` 500; `timeout_ms` 5000; `quiet_ms` 300 | Wait for time, a window to open/close, framebuffer pixels to change (`change`, returns `changed_box`), or framebuffer pixels to stop changing (`stable`). |
| `clipboard` | `action`: `read`, `write`; `text` | Read or write the isolated compositor clipboard (host clipboard is never touched). |
| `files` | `action`: `list`, `put`, `get`; `name`; `text` (max 1 MiB); `overwrite` false | Exchange files strictly through `/sandbox/in` and `/sandbox/out`. Rejects path separators and symlinks. |
| `batch` | `step_delay_ms` 0 (0 to 2000); `compact` true; `steps` (1 to 200 items of `{label?, tool, args}` where `tool` is `click`, `type`, `wait`, `windows`, `screenshot`, `exec`, or `clipboard`) | Run a multi-step sequence in one daemon-side RPC round trip (skipping image encoding for intermediate screenshots). Returns a compact summary by default (`completed_steps`, labeled/informative steps, `last_screenshot`; set `compact: false` for all steps). Stops on first error and attaches the last captured screenshot image. |
