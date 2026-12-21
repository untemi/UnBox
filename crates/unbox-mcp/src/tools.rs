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

pub fn list_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "session",
            "description": "Manage the isolated headless sandbox session (status, start, stop, resize). Security policy (mounts, network, GPU) is fixed by the host user and cannot be modified here. Sessions detach cleanly and persist until explicitly stopped.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "start", "stop", "resize"],
                        "default": "status"
                    },
                    "width": { "type": "integer", "minimum": 320, "maximum": 3840 },
                    "height": { "type": "integer", "minimum": 240, "maximum": 2160 }
                }
            }
        }),
        json!({
            "name": "exec",
            "description": "Run a shell command or launch a GUI app inside the sandbox (supports standard executables and packaged desktop app IDs). Set background=true for GUI apps (optionally waits for a window to appear).",
            "inputSchema": {
                "type": "object",
                "required": ["command"],
                "properties": {
                    "command": { "type": "string" },
                    "background": { "type": "boolean", "default": false },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000 },
                    "cwd": { "type": "string" },
                    "wait_window_ms": { "type": "integer", "minimum": 0, "maximum": 15000 }
                }
            }
        }),
        json!({
            "name": "windows",
            "description": "List open GUI windows in the embedded compositor, or focus, close, resize, move, or maximize a window. When window is omitted on focus/close/resize/move/maximize, acts on the focused (or topmost) window.",
            "inputSchema": {
                "type": "object",
                "properties": {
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
            "description": "Capture the full virtual desktop, a specific window, or a region directly from the compositor framebuffer. Automatically saves to the session shots dir and returns its host path in meta.path (pass save_name for a custom filename, or save_name + no_image=true to save without attaching base64). Supports labeled coordinate grids (with automatic faint half-step sub-grid when grid>=40), crosshair marks ([x, y] or 'last'), and exact RGB hex pixel sampling.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": ["integer", "string"], "description": "Optional window id or title/app_id substring." },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "[x, y, width, height]"
                    },
                    "format": { "type": "string", "enum": ["jpeg", "png"], "default": "jpeg" },
                    "quality": { "type": "integer", "minimum": 1, "maximum": 100, "default": 80 },
                    "scale": { "type": "number", "minimum": 0.1, "maximum": 4.0, "default": 1.0 },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Pixel spacing for labeled coordinate grid (requires scale=1). Draws faint half-step dashed sub-grid automatically when >= 40." },
                    "mark": {
                        "oneOf": [
                            { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                            { "type": "string", "enum": ["last"] }
                        ],
                        "description": "Draw a crosshair at [x, y] or 'last' (last clicked position). Requires scale=1."
                    },
                    "save_name": { "type": "string", "description": "Optional single filename (no slashes) to save under the session shots directory; returned in meta.path." },
                    "sample": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "Sample exact RGB hex colors at [[x, y], ...] before overlays are drawn."
                    },
                    "no_image": { "type": "boolean", "default": false, "description": "Return only metadata/samples/hash without attaching a base64 image." },
                    "if_changed": { "type": "boolean", "default": false, "description": "Skip encoding and disk write if the frame is unchanged since the last screenshot." }
                }
            }
        }),
        json!({
            "name": "click",
            "description": "Send pointer input (click, move, drag, scroll) directly to the embedded compositor. Clicks auto-hover (default hover_ms=20) and hold (default hold_ms=35) for hover-sensitive UIs. Scroll supports direction ('up'|'down'|'left'|'right') + amount (positive integer) or raw scroll_dx/scroll_dy (negative scroll_dy scrolls up). Set check_change=true to report pixel diff bbox or expect_change=true to fail fast on a no-op click.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["click", "move", "drag", "scroll"], "default": "click" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
                    "window": { "type": ["integer", "string"] },
                    "button": { "type": "integer", "minimum": 1, "maximum": 5, "default": 1 },
                    "count": { "type": "integer", "minimum": 1, "maximum": 5, "default": 1 },
                    "hover_ms": { "type": "integer", "minimum": 0, "maximum": 500, "default": 20 },
                    "hold_ms": { "type": "integer", "minimum": 5, "maximum": 500, "default": 35 },
                    "duration_ms": { "type": "integer", "minimum": 10, "maximum": 2000, "default": 150 },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "description": "Scroll direction (preferred over raw scroll_dx/scroll_dy)." },
                    "amount": { "type": "integer", "minimum": 1, "maximum": 50, "default": 3, "description": "Scroll steps when direction is set." },
                    "scroll_dx": { "type": "integer", "default": 0, "description": "Raw horizontal scroll (+right, -left)." },
                    "scroll_dy": { "type": "integer", "default": 0, "description": "Raw vertical scroll (+down, -up)." },
                    "modifiers": { "type": "array", "items": { "type": "string" } },
                    "check_change": { "type": "boolean", "default": false, "description": "Return whether pixels changed and changed_box [x, y, w, h]." },
                    "expect_change": { "type": "boolean", "default": false, "description": "Fail with no_change: if the action produces no visible screen change within settle_ms." },
                    "settle_ms": { "type": "integer", "minimum": 20, "maximum": 3000, "default": 200, "description": "Max wait for screen diff when check_change or expect_change is true (returns early on first change)." }
                }
            }
        }),
        json!({
            "name": "type",
            "description": "Send keyboard input directly to the focused (or specified) window: type text, tap/hold/release a key, send a hotkey combo (e.g. ctrl+c), or release all held keys. Supports check_change and expect_change.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["type", "key", "hotkey", "down", "up", "release"], "default": "type" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "combo": { "type": "string" },
                    "window": { "type": ["integer", "string"] },
                    "delay_ms": { "type": "integer", "minimum": 1, "maximum": 250, "default": 4 },
                    "method": { "type": "string", "enum": ["auto", "keys", "paste"], "default": "auto", "description": "Typing method: 'auto' chooses keys or paste, 'keys' sends keystrokes, 'paste' uses clipboard paste." },
                    "check_change": { "type": "boolean", "default": false },
                    "expect_change": { "type": "boolean", "default": false },
                    "settle_ms": { "type": "integer", "minimum": 20, "maximum": 3000, "default": 200 }
                }
            }
        }),
        json!({
            "name": "wait",
            "description": "Wait for a duration ('time'), a window to open/close ('window'/'window_gone'), pixels to change ('change', returns changed_box), or pixels to stop changing ('stable').",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["time", "window", "window_gone", "stable", "change"], "default": "time" },
                    "window": { "type": ["integer", "string"] },
                    "ms": { "type": "integer", "minimum": 0, "maximum": 60000, "default": 500 },
                    "timeout_ms": { "type": "integer", "minimum": 50, "maximum": 120000, "default": 5000 },
                    "quiet_ms": { "type": "integer", "minimum": 50, "maximum": 10000, "default": 300 }
                }
            }
        }),
        json!({
            "name": "clipboard",
            "description": "Read or write the isolated sandbox compositor clipboard (never touches host clipboard).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["read", "write"] },
                    "text": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "files",
            "description": "Exchange files through the sandbox staging directories (/sandbox/in for put, /sandbox/out for get/list). Never accesses arbitrary host paths.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "put", "get"] },
                    "name": { "type": "string", "description": "Single filename without path separators." },
                    "text": { "type": "string", "description": "UTF-8 file content for put (max 1 MiB)." },
                    "overwrite": { "type": "boolean", "default": false }
                }
            }
        }),
        json!({
            "name": "batch",
            "description": "Run up to 200 click/type/wait/windows/screenshot/exec/clipboard steps in a single round trip. Optional step_delay_ms paces modal UI sequences and optional per-step label marks key milestones. Returns a compact summary by default (set compact: false for every step's raw result). Stops on first error (including no_change when expect_change=true) and attaches the last screenshot image if any step captured one.",
            "inputSchema": {
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "step_delay_ms": { "type": "integer", "minimum": 0, "maximum": 2000, "default": 0, "description": "Optional pause pumped between steps." },
                    "compact": { "type": "boolean", "default": true, "description": "Keep response small by returning only labeled/informative steps and last screenshot metadata (set false for full per-step output)." },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 200,
                        "items": {
                            "type": "object",
                            "required": ["tool"],
                            "properties": {
                                "label": { "type": "string", "description": "Optional human-readable label echoed in results and errors." },
                                "tool": { "type": "string", "enum": ["click", "type", "wait", "windows", "screenshot", "exec", "clipboard"] },
                                "args": { "type": "object" }
                            }
                        }
                    }
                }
            }
        }),
    ]
}
