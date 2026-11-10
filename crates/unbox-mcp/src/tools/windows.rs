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
        description: "Launch, list, or close sandbox applications. Launch can wait for a new window.",
        input_schema: json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {"type": "string", "enum": ["launch", "list", "close"]},
                "command": {"type": "string", "description": "Shell command to launch. Required for launch."},
                "app_id": {"type": "string", "description": "Filter for launch verification or close."},
                "title": {"type": "string", "description": "Filter for launch verification or close."},
                "wait_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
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
                "kind": {"type": "string", "enum": ["window", "window_gone", "time"]},
                "app_id": {"type": "string"},
                "title": {"type": "string"},
                "timeout_ms": {"type": "integer", "minimum": 100, "maximum": 60000, "default": 5000},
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
        description: "Close, focus, move, or fullscreen a sandbox window by Sway window id.",
        input_schema: json!({
            "type": "object",
            "required": ["action", "id"],
            "properties": {
                "action": {"type": "string", "enum": ["close", "focus", "move", "fullscreen", "unfullscreen", "toggle_fullscreen"]},
                "id": {"type": "integer", "description": "Sway window id from windows."},
                "x": {"type": "integer", "description": "X position for move."},
                "y": {"type": "integer", "description": "Y position for move."}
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
                "app_id": {"type": "string", "description": "Exact Sway app_id."},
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
