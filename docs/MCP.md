# MCP server

`unbox mcp` is a stdio MCP server. It controls the headless Sway sandbox and
answers the lifecycle, window, screenshot, input, file, clipboard, and host
access tools below.

## Configuration

- Command: `/path/to/unbox mcp`
- Base: `AGENT_SANDBOX_BASE`, default `/tmp/opencode/agent-sandbox`
- The approval dialog is the sibling `unbox-approval` binary.
- Screenshots return an MCP image content block plus the host path.
- Tool errors use `isError: true` with a text block.

Build both binaries with:

```sh
cargo build --workspace
```

## Security model

`request_access` is the only host access path. It opens the modal approval
dialog and only the user can click Approve. The agent has no approve argument.

`move`, `click`, `scroll`, `drag`, `stroke`, `type`, `key`, `hotkey`, and
`clipboard` act on the sandbox Wayland display. They do not touch the host
pointer, keyboard, or clipboard. They must never be used on the approval
dialog.

The MCP does not expose `unbox grant add`, `unbox internal-grant`, or any host
mount operation. The approval dialog remains a user-experience boundary, not a
same-UID security boundary. See `SAFETY.md`.

## Tools

### Lifecycle

| Tool | Arguments | Result |
|---|---|---|
| `sandbox_status` | none | Running flag, stale flag, session id, pid, sandbox pid, resolution, `gpu`, `net`, `allow32Bit`, grants |
| `sandbox_start` | `res`, `gpu`, `net`, `allow_32bit`, `pass_env`, `strict_home`, `hide_system_paths` | Full session state |
| `sandbox_stop` | none | `{ "stopped": bool }` |
| `resolution` | `value` as `WIDTHxHEIGHT` | Updated resolution |
| `sandbox_log` | `lines` 1 to 2000 | `{ "path", "text" }` |
| `sandbox_exec` | `command` | `{ "ok": true, "command" }` |

`sandbox_start` does not grant host access. A second start fails while a
session is running. `sandbox_exec` runs through Sway exec and is asynchronous;
use `app`, `wait_window`, `windows`, or `observe` to verify.

### Apps and windows

| Tool | Arguments | Result |
|---|---|---|
| `app` | `action` launch/list/close, `command`, `app_id`, `title`, `wait_ms` | A window, a window list, or a close count |
| `windows` | none | `{ "windows": [...] }` |
| `wait_window` | `app_id`, `title`, `timeout_ms`, `gone` | `{ "window": ... }` or `{ "gone": true }` |
| `wait` | `kind` window/window_gone/time, `app_id`, `title`, `timeout_ms`, `ms` | The window, gone flag, or slept time |
| `window` | `action`, `id`, `x`, `y` | `{ "ok": true }` |

`window` actions: `close`, `focus`, `move`, `fullscreen`, `unfullscreen`,
`toggle_fullscreen`. A `move` floats the window before placing it.

`app launch` runs the command and, when `wait_ms` is non-zero, waits for a new
window. It returns `existing: true` when a matching window was already present.
`app close` needs `app_id` or `title`.

### Observation

| Tool | Arguments | Result |
|---|---|---|
| `observe` | `app_id`, `title`, `format`, `scale` | Window list plus an image block; `ax: false` |
| `screenshot` | `format` jpeg/png, `scale` 0.1 to 4.0 | Image block plus `{ "path", "format", "scale" }` |

The Rust port has no accessibility tree. `observe` is the screenshot plus
window list fallback. There are no AX refs. Use window rects and screenshot
pixels for targeting.

### Pointer

All coordinates are session pixels.

| Tool | Arguments |
|---|---|
| `move` | `x`, `y`, `settle_ms` |
| `click` | `x`, `y`, `button`, `count`, `hold_ms`, `settle_ms` |
| `scroll` | `x`, `y`, `direction`, `count`, `settle_ms` |
| `drag` | `from`, `to`, `button`, `settle_ms` |
| `stroke` | `points`, `rate_ms`, `settle_ms` |

`click` moves to x,y first. Buttons 1, 2, and 3 are left, middle, and right.
`scroll` accepts `up`, `down`, `left`, and `right`. `from`, `to`, and `points`
are `[x, y]` arrays.

### Keyboard

Focus the target window with `window` action `focus` first.

| Tool | Arguments |
|---|---|
| `type` | `text`, `settle_ms` |
| `key` | `key`, `settle_ms` |
| `hotkey` | `combo`, `settle_ms` |
| `releasekeys` | none |

`key` takes a keysym such as `Return`, `Tab`, `Escape`, or a letter. `hotkey`
takes combinations such as `ctrl+shift+t`. Keyboard input uses `wtype` against
the sandbox compositor.

### Files and clipboard

| Tool | Arguments | Result |
|---|---|---|
| `copy_in` | `name`, `text` | `/tmp/in/<name>` path |
| `copy_out` | `name` | UTF-8 text from `/tmp/out/<name>` |
| `clipboard` | `action` read/write, `text` | Clipboard text or ok |

`copy_in` is limited to 1 MiB of text. `copy_out` is limited to 1 MiB and only
returns UTF-8. It reads the session out directory, not an app private mount
namespace. The clipboard is the sandbox clipboard; the host clipboard is
untouched.

### Access

| Tool | Arguments | Result |
|---|---|---|
| `grants` | none | Active grants and requests, including `deny_reason` |
| `request_access` | `path`, `mode`, `reason` | `decision`, `applied`, `denyReason`, request, optional grant |

`request_access` opens the modal dialog. The user may deny with an optional
reason or choose not to share one. Request statuses are `pending`, `approved`,
`denied`, `expired`, and `error`.

### Guide

`guide` takes `topic`: `targeting`, `input`, `screenshots`, `recovery`, or
`reference`. It returns short usage text for the current tool surface.

## Targeting

1. Call `windows` or `app action=list` for app ids, titles, ids, and rects.
2. Prefer the window `id` for focus, move, and close.
3. Call `screenshot` or `observe` for the current pixels.
4. Click in session pixels. If the image was scaled, divide image coordinates
   by `scale` before clicking.
5. Focus the window before typing.

## Testing

A complete controller test can run in one MCP process:

```text
sandbox_start {res: "1280x720"}
app {action: "launch", command: "foot", app_id: "foot", wait_ms: 8000}
observe {format: "jpeg"}
window {action: "focus", id: 5}
type {text: "echo hello"}
key {key: "Return"}
copy_out {name: "result.txt"}
app {action: "close", app_id: "foot"}
sandbox_stop {}
```

## Limitations

- No accessibility tree, AX refs, `set_value`, or AX text waits.
- No screenshot regions, JPEG quality control, or frame hashes.
- No batch `run` tool.
- `copy_out` does not read an app private mount namespace.
- x32 is still killed by seccomp. `--allow-32bit` is i386 only.
- Firefox, Chromium, Electron, Flatpak, and btrfs/xfs overlay behavior are not
  verified.
