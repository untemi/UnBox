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
                "text": {"type": "string", "description": "File contents, up to 1 MiB."},
                "overwrite": {"type": "boolean", "default": false, "description": "Replace an existing regular file."}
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
        title: "Copy a sandbox file out",
        description: "Copy a file up to 1 GiB from a running sandbox application's mount namespace into the session out dir. Use for apps that cannot see /tmp/out.",
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": {"type": "string", "description": "Absolute path in the app's view, for example /tmp/duck.blend."},
                "dest": {"type": "string", "description": "Plain file name in the session out dir. Defaults to the source basename."},
                "app_id": {"type": "string", "description": "Select an app by app_id, matched against its command line or .flatpak-info."},
                "pid": {"type": "integer", "description": "Select an app by host pid or namespace pid."},
                "overwrite": {"type": "boolean", "default": false, "description": "Replace an existing regular file."}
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
