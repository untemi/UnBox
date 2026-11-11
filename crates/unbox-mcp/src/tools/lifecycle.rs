use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

pub fn register(registry: &mut ToolRegistry) {
    registry.register(ToolSpec {
        name: "sandbox_status",
        title: "Sandbox status",
        description: "Report whether a session is running, its resolution, flags, and active grants.",
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: ToolAnnotations {
            title: "Sandbox status",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "sandbox_start",
        title: "Start sandbox",
        description: "Start a headless Sway sandbox. This does not grant host access; use request_access for that.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "res": {"type": "string", "description": "Resolution as WIDTHxHEIGHT.", "default": "1920x1080"},
                "gpu": {"type": "boolean", "description": "Expose a usable /dev/dri and use the GL renderer. Defaults to true; set false to force CPU.", "default": true},
                "net": {"type": "boolean", "description": "Keep the host network namespace.", "default": false},
                "allow_32bit": {"type": "boolean", "description": "Allow the i386 seccomp ABI. x32 stays killed.", "default": false},
                "strict_home": {"type": "boolean", "description": "Remount the scratch home read-only after grants.", "default": false},
                "hide_system_paths": {"type": "boolean", "description": "Hide /srv, /root, and /var/log.", "default": false}
            }
        }),
        annotations: ToolAnnotations {
            title: "Start sandbox",
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "sandbox_restart",
        title: "Restart the sandbox",
        description: "Stop and start the sandbox, preserving every grant already approved in this session. Use to change allow_32bit, gpu, net, resolution, strict_home, or hide_system_paths without repeating the approval dialogs.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "res": {"type": "string", "description": "New resolution. Keeps the old one when omitted."},
                "gpu": {"type": "boolean", "description": "New GPU flag. Keeps the old value when omitted."},
                "net": {"type": "boolean", "description": "New network flag. Keeps the old value when omitted."},
                "allow_32bit": {"type": "boolean", "description": "New i386 seccomp flag. Keeps the old value when omitted."},
                "strict_home": {"type": "boolean", "description": "New read-only scratch home flag. Keeps the old value when omitted."},
                "hide_system_paths": {"type": "boolean", "description": "New larger hide-list flag. Keeps the old value when omitted."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Restart the sandbox",
            read_only_hint: false,
            destructive_hint: true,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "sandbox_stop",
        title: "Stop sandbox",
        description: "Stop the running sandbox, kill its process group, and remove its work directory.",
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: ToolAnnotations {
            title: "Stop sandbox",
            read_only_hint: false,
            destructive_hint: true,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "sandbox_attach",
        title: "Attach to the sandbox",
        description: "Return the running session and its paths. Fails with no_session when nothing is running.",
        input_schema: json!({"type": "object", "properties": {}}),
        annotations: ToolAnnotations {
            title: "Attach to the sandbox",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "sandbox_exec",
        title: "Run a command in the sandbox",
        description: "Run a shell command inside the sandbox through Sway exec. By default it is asynchronous. Set capture=true to wait for completion and return stdout, stderr, and the exit code.",
        input_schema: json!({
            "type": "object",
            "required": ["command"],
            "properties": {
                "command": {"type": "string", "description": "Shell command to run inside the sandbox."},
                "capture": {"type": "boolean", "default": false, "description": "Wait for the command and capture its output."},
                "timeout_ms": {"type": "integer", "minimum": 100, "maximum": 300000, "default": 30000, "description": "Capture timeout. The command is stopped with timeout(1) when it expires."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Run a command in the sandbox",
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "resolution",
        title: "Set resolution",
        description: "Change the running sandbox output resolution. Updates the session state.",
        input_schema: json!({
            "type": "object",
            "required": ["value"],
            "properties": {
                "value": {"type": "string", "description": "Resolution as WIDTHxHEIGHT."}
            }
        }),
        annotations: ToolAnnotations {
            title: "Set resolution",
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });

    registry.register(ToolSpec {
        name: "sandbox_log",
        title: "Read the sandbox log",
        description: "Return the tail of the sandbox log.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "lines": {"type": "integer", "minimum": 1, "maximum": 2000, "default": 200}
            }
        }),
        annotations: ToolAnnotations {
            title: "Read the sandbox log",
            read_only_hint: true,
            destructive_hint: false,
            open_world_hint: false,
        },
    });
}
