use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
    registry.register(ToolSpec {
        name: "sandbox_status",
        title: "Sandbox status",
        description: "Report whether a session is running.",
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: ToolAnnotations {
            title: "Sandbox status",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: true,
        },
    });

    // TODO: sandbox_start, sandbox_stop, resolution.
}
