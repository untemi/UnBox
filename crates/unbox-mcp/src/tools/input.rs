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
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. x and y are then relative to its client area."},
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
        "Click by accessibility ref or at x,y. Ref clicks use the AX action for a plain left click; other combinations use the pointer. Auto verification compares the focused window before and after.",
        json!({
            "type": "object",
            "properties": {
                "ref": {"type": "string", "description": "Accessibility ref from observe. Preferred over x,y."},
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. x and y are then relative to its client area."},
                "x": {"type": "integer", "description": "Session pixel coordinate when no ref is given."},
                "y": {"type": "integer", "description": "Session pixel coordinate when no ref is given."},
                "button": {"type": "integer", "minimum": 1, "maximum": 9, "default": 1},
                "count": {"type": "integer", "minimum": 1, "maximum": 3, "default": 1},
                "hold_ms": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 12},
                "interval_ms": {"type": "integer", "minimum": 10, "maximum": 1000, "default": 80},
                "modifiers": {"type": ["string", "array"], "items": {"type": "string"}, "description": "Modifiers to hold, such as ctrl+shift."},
                "verify": {"type": "string", "enum": ["auto", "none", "pixels", "window"], "default": "auto"},
                "action": {"type": "string", "enum": ["click", "press", "focus", "toggle", "expand", "collapse", "select"], "default": "click", "description": "AX action for a ref. Non-click actions do not fall back to pointer coordinates."},
                "index": {"type": "integer", "description": "Child index for action=select."},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "scroll",
        "Scroll",
        "Scroll at the current pointer position, or move to x,y first.",
        json!({
            "type": "object",
            "required": ["direction"],
            "properties": {
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. x and y are then relative to its client area."},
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
        "Press at from, move to to, and release. Modifiers can be held for the whole gesture.",
        json!({
            "type": "object",
            "required": ["from", "to"],
            "properties": {
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. from and to are then relative to its client area."},
                "from": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                "to": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                "button": {"type": "integer", "minimum": 1, "maximum": 9, "default": 1},
                "modifiers": {"type": ["string", "array"], "items": {"type": "string"}},
                "duration_ms": {"type": "integer", "minimum": 0, "maximum": 2000, "default": 150},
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
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. points are then relative to its client area."},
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
        "Type text, or set the value of an accessibility ref. Text over 4,096 characters or non-ASCII text uses clipboard paste by default; method=keys forces direct key events.",
        json!({
            "type": "object",
            "required": ["text"],
            "properties": {
                "text": {"type": "string", "maxLength": 65536},
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. X11 windows use xdotool for reliability."},
                "ref": {"type": "string", "description": "Accessibility ref to set instead of typing into the focused widget."},
                "method": {"type": "string", "enum": ["auto", "keys", "paste"], "default": "auto"},
                "delay_ms": {"type": "integer", "minimum": 0, "maximum": 1000, "default": 12, "description": "Delay between key events in keys mode."},
                "paste_combo": {"type": "string", "description": "Paste shortcut when method is auto or paste. Default ctrl+v. Some terminals use ctrl+shift+v."},
                "settle_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0}
            }
        }),
    );
    input_tool(
        registry,
        "key",
        "Press key",
        "Press one keysym. Use state down/up to hold and release a key across calls.",
        json!({
            "type": "object",
            "required": ["key"],
            "properties": {
                "key": {"type": "string", "description": "Keysym name, for example Return, Escape, Page_Up, or a single character."},
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. X11 windows use xdotool for reliability."},
                "state": {"type": "string", "enum": ["tap", "down", "up"], "default": "tap"},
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
                "window": {"type": ["integer", "string"], "description": "Sway window id or title/app selector. X11 windows use xdotool for reliability."},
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
