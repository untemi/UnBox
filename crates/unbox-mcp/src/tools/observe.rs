use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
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
