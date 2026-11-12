use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
    registry.register(ToolSpec {
        name: "windows",
        title: "List sandbox windows",
        description: "List the windows in the sandbox Sway session.",
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: ToolAnnotations {
            title: "List sandbox windows",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "app",
        title: "Manage applications",
        description: "Launch, list, or close sandbox applications. Launch with wait_ms verifies that a new window belongs to a process started in this sandbox; single-instance reuse returns existing=true and verified=false. Close terminates matching sandbox processes after closing their windows.",
        input_schema: json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {"type": "string", "enum": ["launch", "list", "close"]},
                "command": {"type": "string", "description": "Shell command to launch. Required for launch."},
                "display": {"type": "string", "enum": ["auto", "wayland", "x11"], "default": "auto", "description": "Force a display backend. x11 removes WAYLAND_DISPLAY, which makes apps that reject virtual keyboards use Xwayland."},
                "app_id": {"type": "string", "description": "Filter for launch verification or close."},
                "title": {"type": "string", "description": "Filter for launch verification or close."},
                "wait_ms": {"type": "integer", "minimum": 0, "maximum": 120000, "default": 0}
            }
        }),
        annotations: ToolAnnotations {
            title: "Manage applications",
            read_only_hint: false,
            destructive_hint: true,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "wait",
        title: "Wait",
        description: "Wait for a window, a window to disappear, or a fixed time.",
        input_schema: json!({
            "type": "object",
            "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "enum": ["text", "element", "window", "window_gone", "stable", "time"]},
                "text": {"type": "string", "description": "Text to find in the accessibility tree. Required for text."},
                "role": {"type": "string", "description": "Accessibility role to match. Required for element."},
                "name": {"type": "string", "description": "Accessible name substring for element."},
                "app_id": {"type": "string", "description": "Sway app_id substring for window and window_gone."},
                "title": {"type": "string", "description": "Sway title substring for window and window_gone."},
                "app": {"type": "string", "description": "Accessibility app filter for text and element."},
                "window": {"type": ["integer", "string"], "description": "Sway window id or title filter for text and element."},
                "timeout_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 5000},
                "quiet_ms": {"type": "integer", "minimum": 50, "maximum": 5000, "default": 300},
                "ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
        annotations: ToolAnnotations {
            title: "Wait",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "window",
        title: "Control a sandbox window",
        description: "List, focus, close, resize, float, tile, move, or fullscreen a sandbox window. Use an id or an app_id/title filter.",
        input_schema: json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {"type": "string", "enum": ["list", "focus", "close", "resize", "float", "tile", "move", "fullscreen"]},
                "id": {"type": "integer", "description": "Sway window id from windows."},
                "app_id": {"type": "string", "description": "Case-insensitive app_id substring when id is omitted."},
                "title": {"type": "string", "description": "Case-insensitive title substring when id is omitted."},
                "width": {"type": "integer", "description": "Target client width for resize."},
                "height": {"type": "integer", "description": "Target client height for resize."},
                "x": {"type": "integer", "description": "X position for move."},
                "y": {"type": "integer", "description": "Y position for move."},
                "force": {"type": "boolean", "default": false, "description": "After one second, terminate the owning sandbox process if the window is still present."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Control a sandbox window",
            read_only_hint: false,
            destructive_hint: true,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "wait_window",
        title: "Wait for a window",
        description: "Wait until a sandbox window matches app_id or title, or until it disappears with gone=true.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app_id": {"type": "string", "description": "Sway app_id substring."},
                "title": {"type": "string", "description": "Case-insensitive title substring."},
                "timeout_ms": {"type": "integer", "minimum": 100, "maximum": 60000, "default": 5000},
                "gone": {"type": "boolean", "description": "Wait until no window matches. Default false."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Wait for a window",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });
}
