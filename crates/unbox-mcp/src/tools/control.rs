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

    registry.register(ToolSpec {
        name: "request_access",
        title: "Request home access",
        description: "Ask the user for access to a path under their home directory. \
                      This opens a modal Approve/Deny dialog on the user's desktop. \
                      Only the user can approve. The agent must never approve through a \
                      command, input injection, or namespace tool. The request only \
                      becomes a grant when the user clicks Approve. A denial may include \
                      an optional reason.",
        input_schema: json!({
            "type": "object",
            "required": ["path", "mode"],
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute path inside the user's home directory."
                },
                "mode": {
                    "type": "string",
                    "enum": ["read", "write", "tmpfs"],
                    "description": "read grants read-only access, write persists changes, tmpfs is ephemeral."
                },
                "reason": {
                    "type": "string",
                    "description": "Short reason shown to the user. Treated as untrusted text."
                }
            }
        }),
        annotations: ToolAnnotations {
            title: "Request home access",
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "clipboard",
        title: "Sandbox clipboard",
        description: "Read or write the sandbox clipboard. The host clipboard is untouched.",
        input_schema: json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {"type": "string", "enum": ["read", "write"]},
                "text": {"type": "string", "maxLength": 65536, "description": "Text to write. Required for action=write."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Sandbox clipboard",
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "guide",
        title: "Guide",
        description: "Short usage guidance for targeting, input, screenshots, recovery, or a compact tool reference.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "topic": {"type": "string", "enum": ["targeting", "input", "screenshots", "recovery", "reference"], "default": "targeting"}
            }
        }),
        annotations: ToolAnnotations {
            title: "Guide",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    // TODO: set_value, run.
}
