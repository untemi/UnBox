use serde_json::json;

use super::{ToolAnnotations, ToolRegistry, ToolSpec};

fn input_tool(
    registry: &mut ToolRegistry,
    name: &'static str,
    title: &'static str,
    description: &'static str,
    input_schema: serde_json::Value,
) {
    registry.register(ToolSpec {
        name,
        title,
        description,
        input_schema,
        annotations: ToolAnnotations {
            title,
            read_only_hint: false,
            destructive_hint: false,
            open_world_hint: false,
        },
    });
}

pub fn register(registry: &mut ToolRegistry) {
    input_tool(
        registry,
        "move",
        "Move pointer",
        "Move the sandbox pointer to session pixel coordinates.",
        json!({
            "type": "object",
            "required": ["x", "y"],
            "properties": {
                "x": {"type": "integer"},
                "y": {"type": "integer"},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "click",
        "Click",
        "Move to x,y and click. Coordinates are session pixels from screenshot or window geometry.",
        json!({
            "type": "object",
            "required": ["x", "y"],
            "properties": {
                "x": {"type": "integer"},
                "y": {"type": "integer"},
                "button": {"type": "integer", "minimum": 1, "maximum": 9, "default": 1},
                "count": {"type": "integer", "minimum": 1, "maximum": 3, "default": 1},
                "hold_ms": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 12},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "scroll",
        "Scroll",
        "Move to x,y and scroll by wheel steps.",
        json!({
            "type": "object",
            "required": ["x", "y", "direction"],
            "properties": {
                "x": {"type": "integer"},
                "y": {"type": "integer"},
                "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                "count": {"type": "integer", "minimum": 1, "maximum": 100, "default": 1},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "drag",
        "Drag",
        "Press at from, drag to to, and release.",
        json!({
            "type": "object",
            "required": ["from", "to"],
            "properties": {
                "from": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                "to": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                "button": {"type": "integer", "minimum": 1, "maximum": 9, "default": 1},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "stroke",
        "Draw stroke",
        "Hold the left button and draw through a list of [x, y] points.",
        json!({
            "type": "object",
            "required": ["points"],
            "properties": {
                "points": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 20000,
                    "items": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2}
                },
                "rate_ms": {"type": "integer", "minimum": 0, "maximum": 1000, "default": 4},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "type",
        "Type text",
        "Type text into the focused sandbox window.",
        json!({
            "type": "object",
            "required": ["text"],
            "properties": {
                "text": {"type": "string", "maxLength": 65536},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "key",
        "Press key",
        "Press and release one keysym, for example Return, Escape, Tab, or a letter.",
        json!({
            "type": "object",
            "required": ["key"],
            "properties": {
                "key": {"type": "string"},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "hotkey",
        "Press hotkey",
        "Press a combination such as ctrl+shift+t.",
        json!({
            "type": "object",
            "required": ["combo"],
            "properties": {
                "combo": {"type": "string"},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "releasekeys",
        "Release held keys",
        "Release held keys and modifiers. Safe to call after a failed input sequence.",
        json!({"type": "object", "properties": {}}),
    );
}
