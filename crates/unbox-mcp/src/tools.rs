//! The 10-tool MCP schema catalog for UnBox.

use serde_json::{Value, json};

pub const TOOL_NAMES: &[&str] = &[
    "session",
    "exec",
    "windows",
    "screenshot",
    "click",
    "type",
    "wait",
    "clipboard",
    "files",
    "batch",
];

const SESSION_PROP_DESC: &str = "Exact session_id from session start (required when multiple sessions are active or attaching across processes).";

pub fn list_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "session",
            "description": "Manage isolated headless sandbox sessions (status, start, stop, resize, request_access, request_human). Concurrent sessions automatically get isolated bases; request_access opens a host approval overlay; request_human pauses until the human clicks Resume/Cancel in unbox watch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": {
                        "type": "string",
                        "enum": ["status", "start", "stop", "resize", "request_access", "request_human"],
                        "default": "status"
                    },
                    "width": { "type": "integer", "minimum": 320, "maximum": 3840 },
                    "height": { "type": "integer", "minimum": 240, "maximum": 2160 },
                    "res": { "type": "string", "description": "WIDTHxHEIGHT shorthand (e.g. '1280x720'); overridden by width/height." },
                    "name": { "type": "string", "description": "Display label for unbox watch (max 32 chars; not an auth selector)." },
                    "fresh": { "type": "boolean", "default": false, "description": "Start a clean desktop (with session_id, restarts that session)." },
                    "xwayland": { "type": "boolean", "description": "Start an isolated headless Xwayland + X11 WM for X11-only apps." },
                    "reason": { "type": "string", "description": "Required for request_access / request_human: message shown to the human." },
                    "net": { "type": "boolean", "default": false, "description": "For request_access: request outbound network." },
                    "mounts": {
                        "type": "array",
                        "maxItems": 8,
                        "description": "For request_access: host paths to mount (prefer 'cow' over 'rw').",
                        "items": {
                            "type": "object",
                            "required": ["source"],
                            "properties": {
                                "source": { "type": "string", "description": "Absolute host path or ~/... path." },
                                "mode": { "type": "string", "enum": ["ro", "cow", "rw"], "default": "cow" },
                                "target": { "type": "string", "description": "Optional sandbox mount path (defaults to source)." }
                            }
                        }
                    },
                    "timeout_ms": { "type": "integer", "minimum": 5000, "maximum": 600000, "default": 120000, "description": "For request_human: max wait before returning status='timed_out'." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "full", "thumbnail"], "default": "none", "description": "For request_human: attach post-resume JPEG capture." },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "For request_human: grid spacing on after capture." }
                }
            }
        }),
        json!({
            "name": "exec",
            "description": "Run a shell command or launch a GUI app inside the sandbox. Set background=true for GUI apps (waits up to 10s for first painted frame, auto-maximizes by default, and supports fused after capture).",
            "inputSchema": {
                "type": "object",
                "required": ["command"],
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "command": { "type": "string" },
                    "background": { "type": "boolean", "default": false },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000 },
                    "cwd": { "type": "string" },
                    "wait_window_ms": { "type": "integer", "minimum": 0, "maximum": 15000, "description": "Wait up to N ms for a new painted window (default 10000 when background=true, else 0)." },
                    "maximize": { "type": "boolean", "description": "Auto-maximize newly opened window (default true when background=true)." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "full", "thumbnail"], "default": "none", "description": "Attach settled post-launch JPEG capture." },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Screen-aligned grid spacing (px) on after capture." }
                }
            }
        }),
        json!({
            "name": "windows",
            "description": "List toplevel windows and live popups, or focus, close, resize, move, or maximize a window (defaults to focused window).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": {
                        "type": "string",
                        "enum": ["list", "focus", "close", "resize", "move", "maximize"],
                        "default": "list"
                    },
                    "window": {
                        "type": ["integer", "string"],
                        "description": "Window id or title/app_id substring."
                    },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer", "minimum": 1 },
                    "height": { "type": "integer", "minimum": 1 }
                }
            }
        }),
        json!({
            "name": "screenshot",
            "description": "Capture the desktop, a window, or a region from the compositor framebuffer and save to meta.path. All coordinates (grid, cursor, sample, mark) are screen-absolute when window is unset.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "window": { "type": ["integer", "string"], "description": "Window id or title/app_id substring." },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "[x, y, width, height]"
                    },
                    "regions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 8,
                        "items": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 4,
                            "maxItems": 4
                        },
                        "description": "Up to 8 [x, y, width, height] screen crops stitched into one labeled contact sheet (exclusive with region/window)."
                    },
                    "format": { "type": "string", "enum": ["jpeg", "png"], "default": "jpeg" },
                    "quality": { "type": "integer", "minimum": 1, "maximum": 100, "default": 80 },
                    "scale": { "type": "number", "minimum": 0.1, "maximum": 4.0, "default": 1.0 },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Screen-aligned coordinate grid spacing in px (works at any scale)." },
                    "mark": {
                        "oneOf": [
                            { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                            { "type": "string", "enum": ["last"] }
                        ],
                        "description": "Draw crosshair at [x, y] (screen-absolute unless window is set) or 'last'."
                    },
                    "save_name": { "type": "string", "description": "Custom filename under shots_dir (.png auto-selects PNG)." },
                    "sample": {
                        "type": "array",
                        "maxItems": 256,
                        "items": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "Read exact pre-overlay RGB hex at [[x, y], ...] (screen-absolute unless window is set)."
                    },
                    "find_color": {
                        "type": "object",
                        "required": ["hex"],
                        "properties": {
                            "hex": { "type": "string", "description": "Target color '#RRGGBB'." },
                            "tolerance": { "type": "integer", "minimum": 0, "maximum": 255, "default": 8 }
                        },
                        "description": "Scan pre-overlay pixels (scoped to region/window) for matching color; returns count, pct, bbox, centroid."
                    },
                    "no_image": { "type": "boolean", "default": false, "description": "Return metadata/samples only without attaching base64." },
                    "if_changed": { "type": "boolean", "default": false, "description": "Skip encode/save when unchanged since last screenshot." },
                    "cursor": { "type": "boolean", "default": true, "description": "Draw live cursor + alignment hairlines (auto-suppressed when pointer_constraint='locked')." }
                }
            }
        }),
        json!({
            "name": "click",
            "description": "Send pointer input (click, move, drag, drag_path, scroll, down, up). Use x/y (plus to_x/to_y for drag), points for drag_path, or dx/dy for relative/pointer-locked input (click {dx, dy} moves and clicks in one call; use action='move' to aim first; omit coords on click to click in place).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["click", "move", "drag", "drag_path", "scroll", "down", "up"], "default": "click" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "dx": { "type": "integer", "minimum": -10000, "maximum": 10000, "description": "Relative X delta (mutually exclusive with x/y/to_x/to_y)." },
                    "dy": { "type": "integer", "minimum": -10000, "maximum": 10000, "description": "Relative Y delta (mutually exclusive with x/y/to_x/to_y)." },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Sub-steps for relative dx/dy motion (auto-stepped for >24px moves unless steps=1)." },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
                    "points": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 200,
                        "items": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "[[x, y], ...] waypoints for drag_path/drag (1 point dabs; 2-200 drags continuously; exclusive with x/y/to_x/to_y/dx/dy)."
                    },
                    "window": { "type": ["integer", "string"] },
                    "button": { "type": "integer", "minimum": 1, "maximum": 5, "default": 1 },
                    "count": { "type": "integer", "minimum": 1, "maximum": 5, "default": 1 },
                    "pace": { "type": "string", "enum": ["compat", "fast", "slow"], "default": "compat", "description": "Timing profile: 'compat', 'fast' (local bursts), or 'slow' (remote streams)." },
                    "hover_ms": { "type": "integer", "minimum": 0, "maximum": 500, "description": "Pre-click hover dwell (default 40 compat / 0 fast / 80 slow)." },
                    "hold_ms": { "type": "integer", "minimum": 5, "maximum": 500, "description": "Button hold ms (default 50 compat / 8 fast / 110 slow)." },
                    "duration_ms": { "type": "integer", "minimum": 10, "maximum": 5000, "description": "Drag, drag_path, or stepped relative-move duration in ms." },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "description": "Scroll direction." },
                    "amount": { "type": "integer", "minimum": 1, "maximum": 50, "default": 3, "description": "Scroll steps for direction." },
                    "scroll_dx": { "type": "integer", "default": 0 },
                    "scroll_dy": { "type": "integer", "default": 0 },
                    "modifiers": { "type": "array", "items": { "type": "string" } },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "[x, y, width, height] to scope change checks and after='region_crop'."
                    },
                    "check_change": { "type": "boolean", "default": false },
                    "expect_change": { "type": "boolean", "default": false, "description": "Fail with no_change: if screen does not change within settle_ms." },
                    "min_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "Minimum % changed pixels (4/255 tol, relative to region) to satisfy change checks." },
                    "settle_ms": { "type": "integer", "minimum": 20, "maximum": 3000, "default": 350 },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 15000, "default": 0, "description": "Extra post-input wait before settling/capturing after." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "region_crop", "full", "thumbnail"], "default": "none", "description": "Attach post-action JPEG: 'thumbnail' (0.5x), 'changed_crop', 'region_crop' (1:1 region), or 'full' (1:1 on disk; also attached on no_change:)." },
                    "crop_pad": { "type": "integer", "minimum": 0, "maximum": 200, "default": 24 },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Screen-aligned grid spacing (px) on after capture." }
                }
            }
        }),
        json!({
            "name": "type",
            "description": "Send keyboard input (type text, tap/hold/release key, hotkey combo, or release all). Supports single-call form filling via x/y + focus_click + clear + submit, plus text_file for typing secrets without exposing them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["type", "key", "hotkey", "down", "up", "release"], "default": "type" },
                    "text": { "type": "string" },
                    "text_file": { "type": "string", "description": "Host/sandbox file (<=4096B UTF-8) typed via keystrokes without entering context (requires /sandbox/in, --allow-type-file, or human approval)." },
                    "key": { "type": "string", "description": "Key name (XKB/numpad KP_0..KP_9, F1..F24, Return, Escape, etc.)." },
                    "combo": { "type": "string", "description": "Hotkey combo (e.g. 'ctrl+c', 'ctrl+shift+n')." },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "window": { "type": ["integer", "string"] },
                    "pace": { "type": "string", "enum": ["compat", "fast", "slow"], "default": "compat", "description": "Timing profile: 'compat', 'fast', or 'slow'." },
                    "delay_ms": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Per-key delay for type (1-250ms) or hold for key (1-5000ms)." },
                    "hold_ms": { "type": "integer", "minimum": 1, "maximum": 10000, "description": "Key hold duration for action='key' (overrides delay_ms)." },
                    "method": { "type": "string", "enum": ["auto", "keys", "paste"], "default": "auto", "description": "'auto' uses keys for <=128 ASCII chars, else clipboard paste." },
                    "focus_click": {
                        "oneOf": [
                            { "type": "boolean" },
                            { "type": "integer", "minimum": 1, "maximum": 3 }
                        ],
                        "default": false,
                        "description": "Requires x/y: left-click (true or 1-3 clicks) to focus before keyboard input."
                    },
                    "clear": { "type": "boolean", "default": false, "description": "For action='type': send ctrl+a + BackSpace before typing." },
                    "submit": { "type": "boolean", "default": false, "description": "For action='type': send Return after typing." },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "[x, y, width, height] to scope change checks and after='region_crop'."
                    },
                    "check_change": { "type": "boolean", "default": false },
                    "expect_change": { "type": "boolean", "default": false },
                    "min_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "Minimum % changed pixels (4/255 tol, relative to region) to satisfy change checks." },
                    "settle_ms": { "type": "integer", "minimum": 20, "maximum": 3000, "default": 350 },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 15000, "default": 0 },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "region_crop", "full", "thumbnail"], "default": "none", "description": "Attach post-action JPEG (also attached on no_change: for full/thumbnail/region_crop)." },
                    "crop_pad": { "type": "integer", "minimum": 0, "maximum": 200, "default": 24 },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0 }
                }
            }
        }),
        json!({
            "name": "wait",
            "description": "Wait for time, window open/close, pixel stability ('stable'), or pixel change ('change'), with optional fused after capture (also attached on timeout).",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "kind": { "type": "string", "enum": ["time", "window", "window_gone", "stable", "change"], "default": "time" },
                    "window": { "type": ["integer", "string"] },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "[x, y, width, height] to scope stable/change and after='region_crop'."
                    },
                    "ms": { "type": "integer", "minimum": 0, "maximum": 180000, "default": 500 },
                    "timeout_ms": { "type": "integer", "minimum": 50, "maximum": 300000, "default": 5000 },
                    "quiet_ms": { "type": "integer", "minimum": 50, "maximum": 10000, "default": 300 },
                    "min_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "For kind='change': minimum % pixels differing (>4/255, relative to region)." },
                    "max_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "For kind='stable': tolerate up to this % changed pixels (>4/255, relative to region) across quiet_ms (useful for blinking cursors, animations, or video streams)." },
                    "since_last_shot": { "type": "boolean", "description": "For kind='change': diff against the last screenshot/after capture instead of now (auto-enabled when no input occurred since the last capture; pass false to force diffing against now)." },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 15000, "default": 0, "description": "Extra settle wait (ms) after the wait condition succeeds before capturing after (useful for fade/loading transitions)." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "region_crop", "full", "thumbnail"], "default": "none", "description": "Attach settled post-wait JPEG (also saved/attached on timed_out:)." },
                    "crop_pad": { "type": "integer", "minimum": 0, "maximum": 200, "default": 24 },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0 }
                }
            }
        }),
        json!({
            "name": "clipboard",
            "description": "Complete MIME-aware isolated compositor clipboard (read, write, mimes, clear; max 10 MiB; never touches host clipboard). Supports text, HTML, images, and binary via base64 or /sandbox/{in,out,shots} files.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["read", "write", "mimes", "clear"] },
                    "text": { "type": "string", "description": "UTF-8 text for write." },
                    "html": { "type": "string", "description": "HTML markup for write (advertises text/html alongside optional text)." },
                    "mime": { "type": "string", "description": "Explicit MIME type (e.g. 'image/png', 'text/html') for read or write." },
                    "base64": { "type": "string", "description": "Base64 payload for write (exclusive with file)." },
                    "file": { "type": "string", "description": "Filename in dir ('in', 'out', or 'shots') to load into clipboard (auto-infers MIME; exclusive with base64)." },
                    "dir": { "type": "string", "enum": ["in", "out", "shots"], "default": "in", "description": "Directory for write file." },
                    "save_name": { "type": "string", "description": "For read: save raw clipboard bytes to /sandbox/out/<save_name>." },
                    "encoding": { "type": "string", "enum": ["auto", "utf8", "base64"], "default": "auto", "description": "For read: return encoding ('auto' returns text for text/*, inline image for image/*, or base64 for binary)." }
                }
            }
        }),
        json!({
            "name": "files",
            "description": "Exchange UTF-8 or base64 files (max 10 MiB) via /sandbox/in (put) and /sandbox/out (get/list; persists across stop).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["list", "put", "get"] },
                    "name": { "type": "string", "description": "Single filename (no path separators)." },
                    "text": { "type": "string", "description": "UTF-8 content for put (exclusive with base64)." },
                    "base64": { "type": "string", "description": "Base64 content for put (exclusive with text)." },
                    "encoding": { "type": "string", "enum": ["auto", "utf8", "base64"], "default": "auto" },
                    "overwrite": { "type": "boolean", "default": false }
                }
            }
        }),
        json!({
            "name": "batch",
            "description": "Run up to 500 expanded steps in one round trip (vars + ${var}, repeat blocks with no top-level tool/args, per-step pace/wait_ms on click/type, trailing screenshot or after fuses capture). Supports tool='assert' (pixel_equals, window_exists, file_exists).",
            "inputSchema": {
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "vars": { "type": "object", "description": "Key-value map substituted into ${name} placeholders (exact \"${var}\" keeps JSON type)." },
                    "step_delay_ms": { "type": "integer", "minimum": 0, "maximum": 2000, "default": 0 },
                    "compact": { "type": "boolean", "default": true, "description": "Omit routine step payloads while keeping trace (with labels), last_screenshot, data-bearing steps, and errors." },
                    "continue_on_error": { "type": "boolean", "default": false },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "full", "thumbnail"], "default": "none", "description": "Attach settled JPEG capture on batch completion AND on mid-batch failure." },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Screen-aligned grid spacing (px) on batch after capture." },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 500,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string" },
                                "tool": { "type": "string", "enum": ["click", "type", "wait", "windows", "screenshot", "exec", "clipboard", "assert"] },
                                "args": { "type": "object", "description": "Step args. For assert: pixel_equals ({kind, x, y, hex, tolerance?, negate?}), window_exists ({kind, window?, negate?}), or file_exists ({kind, name, dir?: 'out'|'in'|'shots', min_bytes?, negate?})." },
                                "repeat": {
                                    "oneOf": [
                                        { "type": "integer", "minimum": 0, "maximum": 500 },
                                        { "type": "array" },
                                        { "type": "string", "description": "Variable placeholder (e.g. '${count}' or '${items}')." }
                                    ],
                                    "description": "Repeat nested steps N times (${index}) or per item (object keys or ${item} + ${index}); omit tool/args on repeat blocks."
                                },
                                "steps": { "type": "array", "description": "Nested steps when repeat is set." }
                            }
                        }
                    }
                }
            }
        }),
    ]
}
