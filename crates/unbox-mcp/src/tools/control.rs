use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
    registry.register(ToolSpec {
        name: "grants",
        title: "List grants",
        description: "List active home grants and pending access requests.",
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: ToolAnnotations {
            title: "List grants",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    // TODO: set_value, clipboard, guide, run.
}
