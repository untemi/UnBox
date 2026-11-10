use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
    registry.register(ToolSpec {
        name: "copy_in",
        title: "Stage a text file in the sandbox",
        description: "Write a text file into the shared input directory. The sandbox reads it at /tmp/in/<name>.",
        input_schema: json!({
            "type": "object",
            "required": ["name", "text"],
            "properties": {
                "name": {"type": "string", "description": "Single file name, no slashes."},
                "text": {"type": "string", "description": "File contents."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Stage a text file in the sandbox",
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "copy_out",
        title: "Read a sandbox output file",
        description: "Read a UTF-8 text file from the session out directory. The sandbox writes it at /tmp/out/<name>.",
        input_schema: json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {"type": "string", "description": "Single file name, no slashes."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Read a sandbox output file",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });
}
