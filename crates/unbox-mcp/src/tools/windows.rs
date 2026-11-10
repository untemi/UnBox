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
        description: "Wait until a sandbox window matches app_id or title. Returns the window.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app_id": {"type": "string", "description": "Exact Sway app_id."},
                "title": {"type": "string", "description": "Case-insensitive title substring."},
                "timeout_ms": {"type": "integer", "minimum": 100, "maximum": 60000, "default": 5000}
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
