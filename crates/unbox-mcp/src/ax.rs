//! Accessibility rendering and target resolution.
//!
//! AX strings come from sandbox applications and are untrusted data. They are
//! flattened and truncated before they reach a tool response.

use serde_json::Value;
use unbox_core::SessionState;
use unbox_platform::sway::SwayClient;

pub struct Target {
    pub app: String,
    pub window: String,
    pub pid: u32,
    pub id: u64,
}

pub fn target(
    state: &SessionState,
    app: Option<&str>,
    window: Option<&Value>,
) -> Result<Target, String> {
    let socket = state
        .sway_sock
        .clone()
        .ok_or_else(|| "state has no Sway socket".to_string())?;
    let windows = SwayClient::connect(socket)
        .map_err(|error| error.to_string())?
        .windows()
        .map_err(|error| error.to_string())?;

    let selected = match window {
        None => windows
            .iter()
            .filter(|candidate| app_matches(candidate, app))
            .find(|candidate| candidate.focused)
            .or_else(|| windows.iter().find(|candidate| app_matches(candidate, app)))
            .cloned(),
        Some(Value::Number(number)) => {
            let id = number
                .as_u64()
                .ok_or_else(|| "window id must be a non-negative integer".to_string())?;
            windows
                .iter()
                .find(|candidate| candidate.id.0 == id && app_matches(candidate, app))
                .cloned()
        }
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Err("window must be a Sway id or a title/app selector".into());
            }
            let by_id = text
                .parse::<u64>()
                .ok()
                .and_then(|id| {
                    windows
                        .iter()
                        .find(|candidate| candidate.id.0 == id && app_matches(candidate, app))
                })
                .cloned();
            by_id.or_else(|| {
                let name = text.to_lowercase();
                let mut matches = windows
                    .iter()
                    .filter(|candidate| {
                        app_matches(candidate, app) && window_identity_matches(candidate, &name)
                    })
                    .collect::<Vec<_>>();
                if matches.is_empty() {
                    matches = windows
                        .iter()
                        .filter(|candidate| candidate.title.to_lowercase().contains(&name))
                        .collect();
                }
                matches
                    .iter()
                    .find(|candidate| candidate.focused)
                    .map(|candidate| (*candidate).clone())
                    .or_else(|| matches.first().map(|candidate| (*candidate).clone()))
            })
        }
        Some(_) => return Err("window must be a Sway id or a title/app selector".into()),
    };

    let Some(selected) = selected else {
        let label = match window {
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::String(text)) => text.clone(),
            _ => "no matching window".into(),
        };
        return Err(format!("window_not_found: {label}"));
    };
    Ok(Target {
        app: String::new(),
        window: selected.title,
        pid: selected.pid,
        id: selected.id.0,
    })
}

fn app_matches(window: &unbox_platform::sway::Window, app: Option<&str>) -> bool {
    app.is_none_or(|app| {
        window.app_id.to_lowercase().contains(&app.to_lowercase())
            || window.title.to_lowercase().contains(&app.to_lowercase())
    })
}

fn window_identity_matches(window: &unbox_platform::sway::Window, name: &str) -> bool {
    [
        &window.app_id,
        &window.class,
        &window.instance,
        &window.title,
    ]
    .iter()
    .any(|value| value.to_lowercase().contains(name))
}

pub fn render(response: &Value) -> String {
    let mut lines = vec![format!(
        "window {} app={} snap={} total={} truncated={}",
        repr(response.get("window").and_then(Value::as_str).unwrap_or("")),
        repr(response.get("app").and_then(Value::as_str).unwrap_or("")),
        response
            .get("snapshot")
            .and_then(Value::as_str)
            .unwrap_or(""),
        response.get("total").and_then(Value::as_u64).unwrap_or(0),
        response
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    )];
    let rows = response
        .get("diff")
        .and_then(Value::as_array)
        .or_else(|| response.get("rows").and_then(Value::as_array));
    for row in rows.into_iter().flatten() {
        let indent =
            "  ".repeat(row.get("depth").and_then(Value::as_u64).unwrap_or(0).min(8) as usize);
        let op = row.get("op").and_then(Value::as_str).unwrap_or(" ");
        let reference = row.get("ref").and_then(Value::as_str).unwrap_or("");
        let role = flatten(row.get("role").and_then(Value::as_str).unwrap_or(""));
        let name = flatten(row.get("name").and_then(Value::as_str).unwrap_or(""));
        let mut extras = Vec::new();
        if let Some(value) = row.get("value").and_then(Value::as_str)
            && !value.is_empty()
        {
            extras.push(format!(
                "value={}",
                quote(&value.chars().take(120).collect::<String>())
            ));
        }
        if let Some(actions) = row.get("actions").and_then(Value::as_array) {
            let actions: Vec<&str> = actions.iter().filter_map(Value::as_str).take(4).collect();
            if !actions.is_empty() {
                extras.push(format!("actions={}", actions.join(",")));
            }
        }
        if let Some(bounds) = row.get("bounds").and_then(Value::as_array) {
            let values: Vec<String> = bounds
                .iter()
                .filter_map(Value::as_i64)
                .map(|value| value.to_string())
                .collect();
            if values.len() == 4 {
                extras.push(format!("bounds={}", values.join(",")));
            }
        }
        if let Some(states) = row.get("states").and_then(Value::as_array) {
            let states: Vec<&str> = states
                .iter()
                .filter_map(Value::as_str)
                .filter(|state| {
                    matches!(
                        *state,
                        "checked"
                            | "selected"
                            | "expanded"
                            | "collapsed"
                            | "focused"
                            | "active"
                            | "pressed"
                            | "busy"
                            | "editable"
                            | "invalid-entry"
                            | "required"
                            | "read-only"
                            | "modal"
                            | "is-default"
                    )
                })
                .take(6)
                .collect();
            if !states.is_empty() {
                extras.push(format!("state={}", states.join(",")));
            }
        }
        if let Some(interfaces) = row.get("interfaces").and_then(Value::as_array) {
            let caps: Vec<&str> = interfaces
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| {
                    !matches!(
                        *name,
                        "accessible"
                            | "component"
                            | "action"
                            | "text"
                            | "application"
                            | "hypertext"
                            | "hyperlink"
                            | "cache"
                            | "socket"
                    )
                })
                .take(6)
                .collect();
            if !caps.is_empty() {
                extras.push(format!("caps={}", caps.join(",")));
            }
        }
        if let Some(cell) = row.get("cell").and_then(Value::as_array) {
            let values: Vec<String> = cell
                .iter()
                .filter_map(Value::as_i64)
                .map(|value| value.to_string())
                .collect();
            if values.len() == 4 {
                extras.push(format!("cell={}", values.join(",")));
            }
        }
        if let Some(grid) = row.get("grid").and_then(Value::as_array) {
            let values: Vec<String> = grid
                .iter()
                .filter_map(Value::as_i64)
                .map(|value| value.to_string())
                .collect();
            if values.len() == 2 {
                extras.push(format!("grid={}x{}", values[0], values[1]));
            }
        }
        let suffix = if extras.is_empty() {
            String::new()
        } else {
            format!(" {}", extras.join(" "))
        };
        lines.push(format!(
            "{op}{indent}[{reference}] {role} {}{suffix}",
            repr(&name.chars().take(120).collect::<String>())
        ));
    }
    let mut text = lines.join("\n");
    if text.chars().count() > 12_000 {
        text = text.chars().take(12_000).collect::<String>();
        text.push_str("\n... truncated (12000 chars)");
    }
    text
}

fn flatten(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '\n' | '\r' | '\t' => ' ',
            character if character.is_control() => ' ',
            character => character,
        })
        .take(120)
        .collect()
}

fn quote(text: &str) -> String {
    format!("{text:?}")
}

fn repr(text: &str) -> String {
    let mut out = String::from("'");
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character => out.push(character),
        }
    }
    out.push('\'');
    out
}

pub fn focus_ref_with(
    client: &mut unbox_platform::ax::AxClient,
    state: &SessionState,
    reference: &str,
) -> Result<Value, String> {
    let target = client
        .ref_window(reference)
        .map_err(|error| error.to_string())?;
    if target.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(target
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("stale_ref: unknown ref")
            .to_string());
    }
    let id = target.get("id").and_then(Value::as_u64).unwrap_or(0);
    let pid = target.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let title = target.get("window").and_then(Value::as_str).unwrap_or("");
    let socket = state
        .sway_sock
        .clone()
        .ok_or_else(|| "state has no Sway socket".to_string())?;
    let sway = SwayClient::connect(socket).map_err(|error| error.to_string())?;
    let windows = sway.windows().map_err(|error| error.to_string())?;
    let selected = windows
        .iter()
        .find(|window| id != 0 && window.id.0 == id)
        .or_else(|| {
            windows.iter().find(|window| {
                pid != 0
                    && window.pid == pid
                    && (title.is_empty() || window.title == title || window.title.contains(title))
            })
        })
        .or_else(|| {
            windows
                .iter()
                .find(|window| !title.is_empty() && window.title.contains(title))
        })
        .cloned();
    let Some(selected) = selected else {
        return Err("stale_ref: window is gone".into());
    };
    let focused = sway
        .focused()
        .map_err(|error| error.to_string())?
        .map(|window| window.id.0);
    if focused != Some(selected.id.0) {
        sway.run(&format!("[con_id={}] focus", selected.id.0))
            .map_err(|error| error.to_string())?;
        std::thread::sleep(std::time::Duration::from_millis(150));
        let after = sway
            .focused()
            .map_err(|error| error.to_string())?
            .map(|window| window.id.0);
        if after != Some(selected.id.0) {
            return Err(format!("focus_failed: {}", selected.title));
        }
    }
    Ok(target)
}

pub fn pointer_at_ref(state: &SessionState, reference: &str) -> Result<(i32, i32), String> {
    let mut client = unbox_platform::ax::ensure(state).map_err(|error| error.to_string())?;
    let bounds = client
        .bounds(reference)
        .map_err(|error| error.to_string())?;
    if bounds.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(bounds
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("not_actionable: no bounds")
            .to_string());
    }
    let values = bounds
        .get("bounds")
        .and_then(Value::as_array)
        .ok_or_else(|| "not_actionable: no bounds".to_string())?;
    if values.len() < 4 {
        return Err("not_actionable: invalid bounds".into());
    }
    let x = values[0].as_i64().unwrap_or(0) as i32;
    let y = values[1].as_i64().unwrap_or(0) as i32;
    let width = values[2].as_i64().unwrap_or(0) as i32;
    let height = values[3].as_i64().unwrap_or(0) as i32;
    if width <= 0 || height <= 0 || x <= -1_000_000 || y <= -1_000_000 {
        return Err("not_actionable: ref has invalid or offscreen bounds".into());
    }
    focus_ref_with(&mut client, state, reference)?;
    drop(client);
    let socket = state
        .sway_sock
        .clone()
        .ok_or_else(|| "state has no Sway socket".to_string())?;
    let sway = SwayClient::connect(socket).map_err(|error| error.to_string())?;
    let window = sway
        .focused()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "no_focus: cannot map element bounds".to_string())?;
    let origin_x = window.rect.x + window.window_rect.x;
    let origin_y = window.rect.y + window.window_rect.y;
    Ok((origin_x + x + width / 2, origin_y + y + height / 2))
}
