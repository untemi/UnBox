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

const SESSION_PROP_DESC: &str = "Target session_id or name returned by session start. Required when multiple sessions run concurrently on a shared MCP server; optional when only one session is active.";

pub fn list_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "session",
            "description": "Manage isolated headless sandbox sessions (status, start, stop, resize, request_access). Policy can never be self-widened by the agent: action='request_access' displays a host-side always-on-top security approval overlay to the human (showing canonical host paths, mode badges, and stated reason), and only human approval grants network or ro/cow/rw mounts (taking effect on the next exec; sensitive credential paths are always blocked). Supports multiple concurrent isolated sessions even on a single shared MCP server: calling start with a distinct name or fresh=true while another session is live automatically leases a new isolated base instead of disturbing other sessions; pass the returned session_id or name as 'session' on subsequent calls.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": {
                        "type": "string",
                        "enum": ["status", "start", "stop", "resize", "request_access"],
                        "default": "status"
                    },
                    "width": { "type": "integer", "minimum": 320, "maximum": 3840 },
                    "height": { "type": "integer", "minimum": 240, "maximum": 2160 },
                    "res": { "type": "string", "description": "Optional WIDTHxHEIGHT shorthand (e.g. '1280x720'); overridden by explicit width/height." },
                    "name": { "type": "string", "description": "Optional human-readable session label (max 32 chars) shown in `unbox watch` tabs and `unbox sessions`." },
                    "fresh": { "type": "boolean", "default": false, "description": "When action='start', stop any abandoned session in this base first and start a clean desktop." },
                    "xwayland": { "type": "boolean", "description": "When action='start', start an isolated headless Xwayland server + X11 window manager inside UnBox's compositor for X11-only GUI/CEF/Electron/Flatpak apps (requires host Xwayland binary; never exposes host X11)." },
                    "reason": { "type": "string", "description": "Required for action='request_access': concise explanation shown to the human in the always-on-top approval overlay." },
                    "net": { "type": "boolean", "default": false, "description": "For action='request_access': request outbound network access." },
                    "mounts": {
                        "type": "array",
                        "maxItems": 8,
                        "description": "For action='request_access': host files/directories to request (prefer 'cow' over 'rw' when writes do not need to persist to host).",
                        "items": {
                            "type": "object",
                            "required": ["source"],
                            "properties": {
                                "source": { "type": "string", "description": "Absolute host path or ~/... subdirectory." },
                                "mode": { "type": "string", "enum": ["ro", "cow", "rw"], "default": "cow" },
                                "target": { "type": "string", "description": "Optional mount destination inside the sandbox (defaults to canonical source)." }
                            }
                        }
                    }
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
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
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
            "description": "List open GUI windows and live popup menus/tooltips in the embedded compositor, or focus, close, resize, move, or maximize a window. When window is omitted on focus/close/resize/move/maximize, acts on the focused (or topmost) window.",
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
            "description": "Capture the full virtual desktop, a specific window, or a region directly from the compositor framebuffer. Automatically saves to the session shots dir and returns its host path in meta.path (pass save_name for a custom filename, or save_name + no_image=true to save without attaching base64). Supports labeled coordinate grids (with automatic faint half-step sub-grid when grid>=40), crosshair marks ([x, y] or 'last'), and exact RGB hex pixel sampling.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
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
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Pixel spacing in true screen coordinates for labeled coordinate grid (works at any scale, including compact 0.5x captures). Draws a faint half-step dashed sub-grid automatically when scaled spacing is >= 64px." },
                    "mark": {
                        "oneOf": [
                            { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                            { "type": "string", "enum": ["last"] }
                        ],
                        "description": "Draw a crosshair at [x, y] (screen-absolute when window is unset, even with region; window-relative when window is set) or 'last' (last clicked position)."
                    },
                    "save_name": { "type": "string", "description": "Optional single filename (no slashes) to save under the session shots directory; returned in meta.path. Ending in .png auto-selects PNG when format is omitted." },
                    "sample": {
                        "type": "array",
                        "maxItems": 256,
                        "items": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "Sample exact RGB hex colors at [[x, y], ...] before overlays are drawn (screen-absolute when window is unset, even with region; window-relative when window is set; up to 256 points)."
                    },
                    "no_image": { "type": "boolean", "default": false, "description": "Return only metadata/samples/hash without attaching a base64 image." },
                    "if_changed": { "type": "boolean", "default": false, "description": "Skip encoding and disk write if the frame is unchanged since the last screenshot." },
                    "cursor": { "type": "boolean", "default": true, "description": "Draw the live pointer cursor and translucent cyan full-screen alignment hairlines with edge coordinate badges (drawn after sampling/diffing; automatically suppressed when pointer_constraint='locked'; set false for a raw capture)." }
                }
            }
        }),
        json!({
            "name": "click",
            "description": "Send pointer input (click, move, drag, drag_path, scroll, down, up) directly to the embedded compositor (including Wayland relative pointer motion and pointer constraints). On action='move' or action='click', pass either absolute x/y or relative dx/dy deltas (with optional steps and duration_ms for smooth multi-step relative motion, including move+click in one call on pointer-locked surfaces); omitting x/y/dx/dy on action='click' clicks in place (including while pointer_constraint='locked', no dx: 0/dy: 0 needed). For action='drag', pass x/y for the start point and to_x/to_y for the end point (never from_x/from_y). Use action='drag_path' (or action='drag' with points) with points: [[x1, y1], ...] to drag continuously across 1 to 200 waypoints without releasing the button (1 point clicks/dabs at that point). Pace profiles: 'compat' (default: 40ms hover, 50ms hold), 'fast' (0ms hover, 8ms hold), or 'slow' (80ms hover, 110ms hold for remote-rendered or frame-polled UIs). Optional wait_ms pauses after the input before settling/capturing after='changed_crop'|'region_crop'|'full'|'thumbnail' (all supporting true-screen-coordinate grid).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["click", "move", "drag", "drag_path", "scroll", "down", "up"], "default": "click" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "dx": { "type": "integer", "minimum": -10000, "maximum": 10000, "description": "Relative horizontal pointer delta in logical pixels for action='move', 'click', 'drag', 'down', or 'up' (mutually exclusive with x/y and to_x/to_y)." },
                    "dy": { "type": "integer", "minimum": -10000, "maximum": 10000, "description": "Relative vertical pointer delta in logical pixels for action='move', 'click', 'drag', 'down', or 'up' (mutually exclusive with x/y and to_x/to_y)." },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Optional number of incremental steps to split relative dx/dy motion across on action='move', 'click', 'drag', 'down', or 'up'." },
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
                        "description": "Ordered [[x1, y1], ...] waypoints for action='drag_path' (also accepted on action='drag'; 1 point clicks/dabs at that point, 2 to 200 drags continuously; mutually exclusive with x/y/to_x/to_y/dx/dy/steps)."
                    },
                    "window": { "type": ["integer", "string"] },
                    "button": { "type": "integer", "minimum": 1, "maximum": 5, "default": 1 },
                    "count": { "type": "integer", "minimum": 1, "maximum": 5, "default": 1 },
                    "pace": { "type": "string", "enum": ["compat", "fast", "slow"], "default": "compat", "description": "Input timing profile: 'compat' for standard UIs, 'fast' for rapid bursts, 'slow' for remote-rendered or frame-polled UIs." },
                    "hover_ms": { "type": "integer", "minimum": 0, "maximum": 500, "description": "Hover dwell before click/drag (defaults to 40 in compat, 0 in fast, 80 in slow)." },
                    "hold_ms": { "type": "integer", "minimum": 5, "maximum": 500, "description": "Button hold duration (defaults to 50 in compat, 8 in fast, 110 in slow)." },
                    "duration_ms": { "type": "integer", "minimum": 10, "maximum": 5000, "description": "Duration in ms for drag (default 150), drag_path (scaled by point count), or multi-step relative move." },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "description": "Scroll direction (preferred over raw scroll_dx/scroll_dy)." },
                    "amount": { "type": "integer", "minimum": 1, "maximum": 50, "default": 3, "description": "Scroll steps when direction is set." },
                    "scroll_dx": { "type": "integer", "default": 0, "description": "Raw horizontal scroll (+right, -left)." },
                    "scroll_dy": { "type": "integer", "default": 0, "description": "Raw vertical scroll (+down, -up)." },
                    "modifiers": { "type": "array", "items": { "type": "string" } },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Optional [x, y, width, height] screen region to scope change detection and after='region_crop'."
                    },
                    "check_change": { "type": "boolean", "default": false, "description": "Return whether pixels changed and changed_box [x, y, w, h]." },
                    "expect_change": { "type": "boolean", "default": false, "description": "Fail with no_change: if the action produces no visible screen change within settle_ms." },
                    "min_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "Minimum percentage of pixels differing beyond noise tolerance (4/255) before resolving change checks (measured relative to region when set; prevents expect_change from resolving prematurely on tiny hover highlights or 1px cursor blinks)." },
                    "settle_ms": { "type": "integer", "minimum": 20, "maximum": 3000, "default": 350, "description": "Max wait for screen diff when check_change, expect_change, or after='changed_crop' is set." },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 15000, "default": 0, "description": "Optional extra delay in ms pumped after input before settling and capturing the after image." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "region_crop", "full", "thumbnail"], "default": "none", "description": "Attach a post-action observation image in the same response: 'changed_crop' crops around changed_box padded by crop_pad; 'region_crop' returns a 1:1 crop of region (even when unchanged); 'full' saves 1:1 to shot_path (inline previews still obey host --max-inline-bytes; read shot_path or use 'region_crop' for tiny text); 'thumbnail' returns a compact 0.5x JPEG (supports screen-aligned grid). 'full', 'thumbnail', and 'region_crop' also attach on expect_change 'no_change:' errors." },
                    "crop_pad": { "type": "integer", "minimum": 0, "maximum": 200, "default": 24, "description": "Padding in pixels around changed_box when after='changed_crop'." },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Optional screen-aligned coordinate grid spacing (px) drawn on after captures (works on changed_crop, region_crop, full, and thumbnail)." }
                }
            }
        }),
        json!({
            "name": "type",
            "description": "Send keyboard input directly to the focused (or specified) window: type text, tap/hold/release a key (supports XKB/numpad names like KP_0-KP_9, KP_Decimal, KP_Enter, F1-F24, and standard aliases), send a hotkey combo (e.g. ctrl+c), or release all held keys. Optionally pass x and y to move the pointer into a target sub-panel first (plus focus_click: true or 1-3 to click to focus before typing), clear: true (sends ctrl+a + BackSpace before typing), and submit: true (sends Return after typing). Supports pace ('compat'|'fast'|'slow'), wait_ms, scoped region diff, check_change/expect_change/min_change_pct, and fused post-action capture via after.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["type", "key", "hotkey", "down", "up", "release"], "default": "type" },
                    "text": { "type": "string" },
                    "text_file": { "type": "string", "description": "Path to a local file (<=4096 bytes) whose UTF-8 contents should be typed directly via keystrokes without entering LLM context (mutually exclusive with text; sensitive paths blocked; requires --allow-type-file, /sandbox/in, or explicit host human approval)." },
                    "key": { "type": "string" },
                    "combo": { "type": "string" },
                    "x": { "type": "integer", "description": "Optional target X (paired with y) to move the pointer before dispatching keyboard input." },
                    "y": { "type": "integer", "description": "Optional target Y (paired with x) to move the pointer before dispatching keyboard input." },
                    "window": { "type": ["integer", "string"] },
                    "pace": { "type": "string", "enum": ["compat", "fast", "slow"], "default": "compat", "description": "Input timing profile: 'compat', 'fast', or 'slow' (100ms holds for remote-rendered or frame-polled UIs)." },
                    "delay_ms": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Per-keystroke delay for action='type' (1-250ms, default 4 compat / 1 fast / 100 slow) or key hold duration for action='key' (1-5000ms, default 20 compat / 1 fast / 100 slow)." },
                    "hold_ms": { "type": "integer", "minimum": 1, "maximum": 10000, "description": "Optional hold duration in ms for action='key' (overrides delay_ms, up to 10000ms)." },
                    "method": { "type": "string", "enum": ["auto", "keys", "paste"], "default": "auto", "description": "Typing method: 'auto' chooses keys (<=128 ASCII chars) or clipboard paste (>128 chars or non-ASCII)." },
                    "focus_click": {
                        "oneOf": [
                            { "type": "boolean" },
                            { "type": "integer", "minimum": 1, "maximum": 3 }
                        ],
                        "default": false,
                        "description": "Requires x and y: click left button at (x, y) before sending keyboard input (true = single click, or integer 1-3 for multi-click focus/selection)."
                    },
                    "clear": { "type": "boolean", "default": false, "description": "For action='type': send ctrl+a followed by BackSpace before typing." },
                    "submit": { "type": "boolean", "default": false, "description": "For action='type': send Return after typing." },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "Optional [x, y, width, height] screen region to scope change detection and after='region_crop'."
                    },
                    "check_change": { "type": "boolean", "default": false },
                    "expect_change": { "type": "boolean", "default": false },
                    "min_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "Minimum percentage of pixels differing beyond noise tolerance (4/255) before resolving change checks (measured relative to region when set; prevents expect_change from resolving prematurely on tiny hover highlights or 1px cursor blinks)." },
                    "settle_ms": { "type": "integer", "minimum": 20, "maximum": 3000, "default": 350 },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 15000, "default": 0, "description": "Optional extra delay in ms pumped after input before settling and capturing the after image." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "region_crop", "full", "thumbnail"], "default": "none", "description": "Attach a post-action observation image ('full' saves 1:1 to shot_path while inline previews still obey host --max-inline-bytes). 'full', 'thumbnail', and 'region_crop' also attach on expect_change 'no_change:' errors." },
                    "crop_pad": { "type": "integer", "minimum": 0, "maximum": 200, "default": 24 },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Optional screen-aligned coordinate grid spacing (px) drawn on after captures (works on changed_crop, region_crop, full, and thumbnail)." }
                }
            }
        }),
        json!({
            "name": "wait",
            "description": "Wait for a duration ('time'), a window to open/close ('window'/'window_gone'), pixels to change ('change', returns changed_box and changed_pct; supports min_change_pct to ignore animated spinners or video noise), or pixels to stop changing ('stable'). Supports optional window and region scoping on 'stable' and 'change', plus optional fused post-wait observation via after ('full'|'thumbnail'|'changed_crop'|'region_crop') and grid to avoid a separate screenshot call.",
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
                        "description": "Optional [x, y, width, height] region to scope 'stable' or 'change' waits and after='region_crop'."
                    },
                    "ms": { "type": "integer", "minimum": 0, "maximum": 180000, "default": 500 },
                    "timeout_ms": { "type": "integer", "minimum": 50, "maximum": 300000, "default": 5000 },
                    "quiet_ms": { "type": "integer", "minimum": 50, "maximum": 10000, "default": 300 },
                    "min_change_pct": { "type": "number", "minimum": 0, "maximum": 100, "default": 0, "description": "For kind='change': minimum percentage of pixels differing beyond noise tolerance (4/255) before resolving, measured relative to region (scope region tightly around a status area for subtle transitions; e.g. 15 ignores small spinners or video jitter)." },
                    "after": { "type": "string", "enum": ["none", "changed_crop", "region_crop", "full", "thumbnail"], "default": "none", "description": "Attach a settled post-wait image in the same response ('thumbnail' returns a compact 0.5x JPEG; 'region_crop' returns a 1:1 crop of region; 'changed_crop' crops around changed_box on kind='change', falling back to region or full; 'full' saves 1:1 to shot_path while inline previews obey host --max-inline-bytes). Also saves and attaches on 'timed_out:' errors." },
                    "crop_pad": { "type": "integer", "minimum": 0, "maximum": 200, "default": 24, "description": "Padding in pixels around changed_box when after='changed_crop'." },
                    "grid": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 0, "description": "Optional screen-aligned coordinate grid spacing (px) drawn on after captures." }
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
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["read", "write"] },
                    "text": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "files",
            "description": "Exchange text or binary files through the sandbox staging directories (/sandbox/in for put, /sandbox/out for get/list, plus shots listing). Outputs in /sandbox/out persist across session stop. Never accesses arbitrary host paths.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "action": { "type": "string", "enum": ["list", "put", "get"] },
                    "name": { "type": "string", "description": "Single filename without path separators." },
                    "text": { "type": "string", "description": "UTF-8 file content for put (max 10 MiB; mutually exclusive with base64)." },
                    "base64": { "type": "string", "description": "Base64-encoded binary content for put (max 10 MiB decoded; mutually exclusive with text)." },
                    "encoding": { "type": "string", "enum": ["auto", "utf8", "base64"], "default": "auto", "description": "Output encoding for get ('auto' returns text for UTF-8 files and base64 for binary files)." },
                    "overwrite": { "type": "boolean", "default": false }
                }
            }
        }),
        json!({
            "name": "batch",
            "description": "Run up to 500 expanded click/type/wait/windows/screenshot/exec/clipboard/assert steps in a single round trip. Supports top-level vars, ${var} substitution, and nested repeat blocks (count or array of objects, with no top-level tool/args). Individual click/type steps support per-step pace and wait_ms, and appending a trailing screenshot step (or after on the final step) fuses final capture while bypassing intermediate screenshot encoding. For tool='assert', args accepts kind: 'pixel_equals' ({kind, x, y, hex, tolerance?, negate?}), 'window_exists' ({kind, window?, negate?}), or 'file_exists' ({kind, name, dir?: 'out'|'in'|'shots', min_bytes?, negate?}). Stops on first error (including no_change and assertion_failed) and attaches the last captured image (screenshot or after crop).",
            "inputSchema": {
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "session": { "type": "string", "description": SESSION_PROP_DESC },
                    "vars": { "type": "object", "description": "Optional key-value variables substituted into ${name} placeholders across steps." },
                    "step_delay_ms": { "type": "integer", "minimum": 0, "maximum": 2000, "default": 0, "description": "Optional pause pumped between steps." },
                    "compact": { "type": "boolean", "default": true, "description": "Keep response small: omits routine per-step click/type/wait/screenshot payloads even when labeled, while keeping trace (with labels), last_screenshot, data-bearing exec/clipboard/windows/sampled steps, and failed steps under continue_on_error (set false for full per-step output)." },
                    "continue_on_error": { "type": "boolean", "default": false, "description": "When true, record failed steps in results/trace and continue running remaining steps instead of aborting on the first error." },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 500,
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string", "description": "Optional human-readable label echoed in results and errors." },
                                "tool": { "type": "string", "enum": ["click", "type", "wait", "windows", "screenshot", "exec", "clipboard", "assert"] },
                                "args": { "type": "object", "description": "Arguments for the step tool. click/type steps support per-step pace and wait_ms. For tool='assert': kind='pixel_equals' ({kind, x, y, hex, tolerance?, negate?}), kind='window_exists' ({kind, window?, negate?}), or kind='file_exists' ({kind, name, dir?: 'out'|'in'|'shots', min_bytes?, negate?})." },
                                "repeat": {
                                    "oneOf": [
                                        { "type": "integer", "minimum": 0, "maximum": 500 },
                                        { "type": "array" }
                                    ],
                                    "description": "Repeat nested steps N times (binding ${index}) or once per array item (binding object keys or ${item} + ${index}), e.g. {\"label\": \"loop\", \"repeat\": 3, \"steps\": [{\"tool\": \"click\", \"args\": {\"x\": 100, \"y\": 200}}]} (no top-level tool/args on a repeat block)."
                                },
                                "steps": {
                                    "type": "array",
                                    "description": "Nested steps array when repeat is set."
                                }
                            }
                        }
                    }
                }
            }
        }),
    ]
}
