use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
    registry.register(ToolSpec {
        name: "observe",
        title: "Observe the sandbox",
        description: "Return the sandbox windows plus a screenshot. The Rust port has no AX tree; use the image and window ids.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "app_id": {"type": "string", "description": "Filter windows by app_id."},
                "title": {"type": "string", "description": "Filter windows by title substring."},
                "format": {"type": "string", "enum": ["jpeg", "png"], "default": "jpeg"},
                "scale": {"type": "number", "minimum": 0.1, "maximum": 4.0, "default": 1.0}
            }
        }),
        annotations: ToolAnnotations {
            title: "Observe the sandbox",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "screenshot",
        title: "Capture the sandbox display",
        description: "Capture the sandbox display. Returns an image block and the host path of the file.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "format": {"type": "string", "enum": ["jpeg", "png"], "default": "jpeg"},
                "scale": {"type": "number", "minimum": 0.1, "maximum": 4.0, "default": 1.0}
            }
        }),
        annotations: ToolAnnotations {
            title: "Capture the sandbox display",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });
}
