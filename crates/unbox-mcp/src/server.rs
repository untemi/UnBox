use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};
use unbox_core::{Error, Grant, GrantMode, Resolution, SessionState};
use unbox_platform::input::{
    Keyboard, ScrollDirection, TextMethod, WaylandKeyboard, WaylandPointer,
};
use unbox_platform::{
    approval, audit, capture, clipboard, grants as live_grants, notify, requests, session,
};

use crate::protocol::{Request, Response};
use crate::tools::{ToolRegistry, control, files, input, lifecycle, observe, windows};

const SERVER_INSTRUCTIONS: &str = "\
ONLY THE USER CAN APPROVE. The agent must never approve access. \
UnBox sandbox control. You may start and stop the sandbox, set its resolution, \
run commands inside it, launch and close apps, list, wait for, close, move, and \
fullscreen windows, observe and screenshot the display, read the log, stage and \
read text files, use the sandbox clipboard, and send sandbox pointer and \
keyboard input. All of these act inside the sandbox, not on the host. Host \
access still requires request_access and a user click. Never run host commands, \
synthesize input against the approval dialog, use namespace tools, or touch the \
dialog to approve. The pointer, keyboard, and clipboard tools act only inside \
the sandbox. Do not claim access was granted until the tool returns decision \
approved and applied true. Only the user can approve. The agent must never approve. If the user has \
a host shell, the dialog is not a same-UID security boundary.";

pub struct Server {
    tools: ToolRegistry,
    base: PathBuf,
    interactive: bool,
}

impl Server {
    pub fn new() -> Self {
        Self::with_interactive(unbox_platform::base(), true)
    }

    pub fn with_base(base: PathBuf) -> Self {
        Self::with_interactive(base, true)
    }

    fn with_interactive(base: PathBuf, interactive: bool) -> Self {
        let mut tools = ToolRegistry::new();
        lifecycle::register(&mut tools);
        control::register(&mut tools);
        windows::register(&mut tools);
        observe::register(&mut tools);
        files::register(&mut tools);
        input::register(&mut tools);
        Self {
            tools,
            base,
            interactive,
        }
    }

    #[cfg(test)]
    fn test_server(base: PathBuf) -> Self {
        Self::with_interactive(base, false)
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    pub fn run_stdio(&mut self) -> io::Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut out = stdout.lock();

        for line in stdin.lock().lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }

            let request: Request = match serde_json::from_str(&line) {
                Ok(request) => request,
                Err(error) => {
                    let response = Response::err(None, -32700, format!("parse error: {error}"));
                    self.write_response(&mut out, &response)?;
                    continue;
                }
            };

            if let Some(response) = self.handle(request) {
                self.write_response(&mut out, &response)?;
            }
        }

        Ok(())
    }

    fn handle(&mut self, request: Request) -> Option<Response> {
        let id = request.id;
        match request.method.as_str() {
            "initialize" => Some(Response::ok(
                id,
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "unbox-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }),
            )),
            "notifications/initialized" => None,
            "ping" => Some(Response::ok(id, json!({}))),
            "tools/list" => Some(Response::ok(id, json!({"tools": self.tools.list()}))),
            "tools/call" => {
                let params = request.params.unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if name.is_empty() || self.tools.get(name).is_none() {
                    return Some(Response::err(id, -32602, format!("unknown tool: {name}")));
                }
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                Some(match self.call_tool(name, &arguments) {
                    Ok(output) => {
                        let mut content =
                            vec![json!({"type": "text", "text": render_text(&output.text)})];
                        if let Some((data, mime)) = output.image {
                            content.push(json!({
                                "type": "image",
                                "data": data,
                                "mimeType": mime
                            }));
                        }
                        Response::ok(id, json!({"content": content, "isError": false}))
                    }
                    Err(error) => Response::ok(
                        id,
                        json!({
                            "content": [{"type": "text", "text": error}],
                            "isError": true
                        }),
                    ),
                })
            }
            other => Some(Response::err(
                id,
                -32601,
                format!("method not found: {other}"),
            )),
        }
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<ToolOutput, String> {
        match name {
            "sandbox_status" => self.status().map(text),
            "sandbox_start" => self.start(arguments).map(text),
            "sandbox_stop" => self.stop().map(text),
            "sandbox_exec" => self.exec(arguments).map(text),
            "sandbox_log" => self.log(arguments).map(text),
            "resolution" => self.resolution(arguments).map(text),
            "windows" => self.list_windows().map(text),
            "wait_window" => self.wait_window(arguments).map(text),
            "wait" => self.wait(arguments).map(text),
            "window" => self.window(arguments).map(text),
            "app" => self.app(arguments).map(text),
            "screenshot" => self.screenshot(arguments),
            "observe" => self.observe(arguments),
            "copy_in" => self.copy_in(arguments).map(text),
            "copy_out" => self.copy_out(arguments).map(text),
            "move" => self.pointer_move(arguments).map(text),
            "click" => self.pointer_click(arguments).map(text),
            "scroll" => self.pointer_scroll(arguments).map(text),
            "drag" => self.pointer_drag(arguments).map(text),
            "stroke" => self.pointer_stroke(arguments).map(text),
            "type" => self.type_text(arguments).map(text),
            "key" => self.key_tap(arguments).map(text),
            "hotkey" => self.hotkey(arguments).map(text),
            "releasekeys" => self.release_keys().map(text),
            "clipboard" => self.clipboard(arguments).map(text),
            "guide" => self.guide(arguments).map(text),
            "grants" => self.grants().map(text),
            "request_access" => self.request_access(arguments).map(text),
            other => Err(format!("unknown tool: {other}")),
        }
    }

    fn status(&self) -> Result<Value, String> {
        let state = session::load(&self.base).map_err(|error| error.to_string())?;
        Ok(match state {
            None => json!({"running": false, "stale": false}),
            Some(state) => {
                let alive = session::is_alive(&state);
                json!({
                    "running": alive,
                    "stale": !alive,
                    "sessionId": state.session_id,
                    "pid": state.pid,
                    "sandboxPid": state.sandbox_pid,
                    "resolution": state.resolution,
                    "gpu": state.gpu,
                    "net": state.net,
                    "allow32Bit": state.allow_32bit,
                    "grants": state.grants,
                })
            }
        })
    }

    fn live_state(&self) -> Result<SessionState, String> {
        let state = session::load(&self.base)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "no_session: call sandbox_start".to_string())?;
        if !session::is_alive(&state) {
            return Err("no_session: the recorded session is not running".into());
        }
        Ok(state)
    }

    fn start(&self, arguments: &Value) -> Result<Value, String> {
        let res = arguments
            .get("res")
            .and_then(Value::as_str)
            .unwrap_or("1920x1080");
        let resolution: Resolution = res
            .parse::<Resolution>()
            .map_err(|error| error.to_string())?;
        let pass_env = arguments
            .get("pass_env")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let state = session::start(&session::StartOptions {
            base: self.base.clone(),
            resolution,
            grants: Vec::new(),
            gpu: arguments
                .get("gpu")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            net: arguments
                .get("net")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            allow_32bit: arguments
                .get("allow_32bit")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            pass_env,
            strict_home: arguments
                .get("strict_home")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hide_system_paths: arguments
                .get("hide_system_paths")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
        .map_err(|error| error.to_string())?;
        serde_json::to_value(&state).map_err(|error| error.to_string())
    }

    fn stop(&self) -> Result<Value, String> {
        let stopped = session::stop(&self.base).map_err(|error| error.to_string())?;
        Ok(json!({"stopped": stopped}))
    }

    fn exec(&self, arguments: &Value) -> Result<Value, String> {
        let command = arguments
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| "command is required".to_string())?;
        let state = self.live_state()?;
        let socket = state
            .sway_sock
            .clone()
            .ok_or_else(|| "state has no Sway socket".to_string())?;
        unbox_platform::sway::SwayClient::connect(socket)
            .map_err(|error| error.to_string())?
            .exec(command)
            .map_err(|error| error.to_string())?;
        Ok(json!({"ok": true, "command": command}))
    }

    fn log(&self, arguments: &Value) -> Result<Value, String> {
        let lines = arguments
            .get("lines")
            .and_then(Value::as_u64)
            .unwrap_or(200)
            .clamp(1, 2000) as usize;
        let state = self.live_state()?;
        let text = fs::read_to_string(&state.log)
            .map_err(|error| format!("could not read the sandbox log: {error}"))?;
        let mut tail: Vec<&str> = text.lines().rev().take(lines).collect();
        tail.reverse();
        Ok(json!({"path": state.log, "text": tail.join("\n")}))
    }

    fn list_windows(&self) -> Result<Value, String> {
        let state = self.live_state()?;
        let socket = state
            .sway_sock
            .clone()
            .ok_or_else(|| "state has no Sway socket".to_string())?;
        let list = unbox_platform::sway::SwayClient::connect(socket)
            .map_err(|error| error.to_string())?
            .windows()
            .map_err(|error| error.to_string())?;
        Ok(json!({"windows": list}))
    }

    fn wait_window(&self, arguments: &Value) -> Result<Value, String> {
        let app_id = arguments.get("app_id").and_then(Value::as_str);
        let title = arguments.get("title").and_then(Value::as_str);
        let timeout = arguments
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(5000)
            .clamp(100, 60_000);
        let gone = arguments
            .get("gone")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let state = self.live_state()?;
        let socket = state
            .sway_sock
            .clone()
            .ok_or_else(|| "state has no Sway socket".to_string())?;
        let client =
            unbox_platform::sway::SwayClient::connect(socket).map_err(|error| error.to_string())?;
        let deadline = Instant::now() + Duration::from_millis(timeout);
        loop {
            let windows = client.windows().map_err(|error| error.to_string())?;
            let found = windows.into_iter().find(|window| {
                app_id.is_none_or(|app_id| window.app_id == app_id)
                    && title.is_none_or(|title| {
                        window.title.to_lowercase().contains(&title.to_lowercase())
                    })
            });
            if gone {
                if found.is_none() {
                    return Ok(json!({"gone": true}));
                }
            } else if let Some(window) = found {
                return Ok(json!({"window": window}));
            }
            if Instant::now() >= deadline {
                return Err("timed_out: no matching window".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn window(&self, arguments: &Value) -> Result<Value, String> {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| "action is required".to_string())?;
        let id = arguments
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| "id is required".to_string())?;
        let state = self.live_state()?;
        let socket = state
            .sway_sock
            .clone()
            .ok_or_else(|| "state has no Sway socket".to_string())?;
        let client =
            unbox_platform::sway::SwayClient::connect(socket).map_err(|error| error.to_string())?;
        let command = match action {
            "close" => format!("[con_id={id}] kill"),
            "focus" => format!("[con_id={id}] focus"),
            "move" => {
                let x = arguments
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "x is required for move".to_string())?;
                let y = arguments
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "y is required for move".to_string())?;
                format!("[con_id={id}] floating enable, move position {x} {y}")
            }
            "fullscreen" => format!("[con_id={id}] fullscreen enable"),
            "unfullscreen" => format!("[con_id={id}] fullscreen disable"),
            "toggle_fullscreen" => format!("[con_id={id}] fullscreen toggle"),
            other => return Err(format!("unknown window action: {other}")),
        };
        client.run(&command).map_err(|error| error.to_string())?;
        Ok(json!({"ok": true, "action": action, "id": id}))
    }

    fn screenshot(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let format = arguments
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("jpeg");
        let scale = arguments
            .get("scale")
            .and_then(Value::as_f64)
            .unwrap_or(1.0) as f32;
        let state = self.live_state()?;
        let path = capture::shot_path(&state, format);
        capture::screenshot(&state, &path, format, scale).map_err(|error| error.to_string())?;
        let bytes =
            fs::read(&path).map_err(|error| format!("could not read the screenshot: {error}"))?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err("screenshot is larger than 8 MiB".into());
        }
        let mime = if format == "png" {
            "image/png"
        } else {
            "image/jpeg"
        };
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(ToolOutput {
            text: json!({"path": path, "format": format, "scale": scale}),
            image: Some((data, mime)),
        })
    }

    fn copy_in(&self, arguments: &Value) -> Result<Value, String> {
        let name = safe_name(
            arguments
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "name is required".to_string())?,
        )?;
        let text = arguments
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| "text is required".to_string())?;
        if text.len() > 1024 * 1024 {
            return Err("copy_in is limited to 1 MiB of text".into());
        }
        let state = self.live_state()?;
        let path = state.paths.input.join(name);
        fs::write(&path, text).map_err(|error| format!("could not write {name}: {error}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .map_err(|error| format!("could not set permissions on {name}: {error}"))?;
        Ok(json!({"ok": true, "path": format!("/tmp/in/{name}")}))
    }

    fn copy_out(&self, arguments: &Value) -> Result<Value, String> {
        let name = safe_name(
            arguments
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "name is required".to_string())?,
        )?;
        let state = self.live_state()?;
        let path = state.paths.out.join(name);
        let bytes = fs::read(&path).map_err(|error| format!("could not read {name}: {error}"))?;
        if bytes.len() > 1024 * 1024 {
            return Err("copy_out is limited to 1 MiB of text".into());
        }
        let text =
            String::from_utf8(bytes).map_err(|_| "copy_out only returns UTF-8 text".to_string())?;
        Ok(json!({"name": name, "text": text}))
    }

    fn grants(&self) -> Result<Value, String> {
        let state = session::load(&self.base).map_err(|error| error.to_string())?;
        let grants = state.map(|state| state.grants).unwrap_or_default();
        let pending = requests::list(&self.base).map_err(|error| error.to_string())?;
        Ok(json!({
            "grants": grants,
            "requests": pending,
            "note": "The agent cannot approve a request. The user must click Approve in the desktop dialog.",
        }))
    }

    fn pointer(&self) -> Result<WaylandPointer, String> {
        let state = self.live_state()?;
        let display = state
            .wayland
            .as_deref()
            .ok_or_else(|| "state has no Wayland display".to_string())?;
        WaylandPointer::connect(
            &state.run,
            display,
            state.resolution.width,
            state.resolution.height,
        )
        .map_err(|error| error.to_string())
    }

    fn keyboard(&self) -> Result<WaylandKeyboard, String> {
        let state = self.live_state()?;
        let display = state
            .wayland
            .as_deref()
            .ok_or_else(|| "state has no Wayland display".to_string())?;
        Ok(WaylandKeyboard::connect(&state.run, display))
    }

    fn settle(&self, arguments: &Value) -> Result<(), String> {
        let ms = arguments
            .get("settle_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(60_000);
        if ms > 0 {
            thread::sleep(Duration::from_millis(ms));
        }
        Ok(())
    }

    fn pointer_move(&self, arguments: &Value) -> Result<Value, String> {
        let x = integer(arguments, "x")?;
        let y = integer(arguments, "y")?;
        self.pointer()?
            .move_to(x, y)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "x": x, "y": y}))
    }

    fn pointer_click(&self, arguments: &Value) -> Result<Value, String> {
        let x = integer(arguments, "x")?;
        let y = integer(arguments, "y")?;
        let button = arguments
            .get("button")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 9) as u8;
        let count = arguments
            .get("count")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 3);
        let hold = arguments
            .get("hold_ms")
            .and_then(Value::as_u64)
            .unwrap_or(12)
            .clamp(1, 1000);
        let mut pointer = self.pointer()?;
        pointer.move_to(x, y).map_err(|error| error.to_string())?;
        for index in 0..count {
            pointer
                .click(button, hold)
                .map_err(|error| error.to_string())?;
            if index + 1 < count {
                thread::sleep(Duration::from_millis(80));
            }
        }
        self.settle(arguments)?;
        Ok(json!({"ok": true, "x": x, "y": y, "button": button, "count": count}))
    }

    fn pointer_scroll(&self, arguments: &Value) -> Result<Value, String> {
        let x = integer(arguments, "x")?;
        let y = integer(arguments, "y")?;
        let direction = match arguments
            .get("direction")
            .and_then(Value::as_str)
            .ok_or_else(|| "direction is required".to_string())?
        {
            "up" => ScrollDirection::Up,
            "down" => ScrollDirection::Down,
            "left" => ScrollDirection::Left,
            "right" => ScrollDirection::Right,
            other => return Err(format!("unknown scroll direction: {other}")),
        };
        let count = arguments
            .get("count")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 100) as u32;
        let mut pointer = self.pointer()?;
        pointer.move_to(x, y).map_err(|error| error.to_string())?;
        pointer
            .scroll(direction, count)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "x": x, "y": y, "count": count}))
    }

    fn pointer_drag(&self, arguments: &Value) -> Result<Value, String> {
        let from = point(arguments, "from")?;
        let to = point(arguments, "to")?;
        let button = arguments
            .get("button")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 9) as u8;
        self.pointer()?
            .drag(from, to, button)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "from": from, "to": to, "button": button}))
    }

    fn pointer_stroke(&self, arguments: &Value) -> Result<Value, String> {
        let points = arguments
            .get("points")
            .and_then(Value::as_array)
            .ok_or_else(|| "points are required".to_string())?
            .iter()
            .map(parse_point)
            .collect::<Result<Vec<_>, _>>()?;
        let rate = arguments
            .get("rate_ms")
            .and_then(Value::as_u64)
            .unwrap_or(4)
            .clamp(0, 1000);
        self.pointer()?
            .stroke(&points, rate)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "points": points.len()}))
    }

    fn type_text(&self, arguments: &Value) -> Result<Value, String> {
        let text = arguments
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| "text is required".to_string())?;
        if text.len() > 65_536 {
            return Err("text is limited to 65536 bytes".into());
        }
        self.keyboard()?
            .type_text(text, TextMethod::Keys)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "chars": text.chars().count()}))
    }

    fn key_tap(&self, arguments: &Value) -> Result<Value, String> {
        let key = arguments
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| "key is required".to_string())?;
        self.keyboard()?
            .tap(key)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "key": key}))
    }

    fn hotkey(&self, arguments: &Value) -> Result<Value, String> {
        let combo = arguments
            .get("combo")
            .and_then(Value::as_str)
            .filter(|combo| !combo.is_empty())
            .ok_or_else(|| "combo is required".to_string())?;
        self.keyboard()?
            .hotkey(combo)
            .map_err(|error| error.to_string())?;
        self.settle(arguments)?;
        Ok(json!({"ok": true, "combo": combo}))
    }

    fn release_keys(&self) -> Result<Value, String> {
        self.keyboard()?
            .release_all()
            .map_err(|error| error.to_string())?;
        Ok(json!({"ok": true}))
    }

    fn resolution(&self, arguments: &Value) -> Result<Value, String> {
        let value = arguments
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| "value is required".to_string())?;
        let resolution: Resolution = value
            .parse::<Resolution>()
            .map_err(|error| error.to_string())?;
        let state =
            session::set_resolution(&self.base, resolution).map_err(|error| error.to_string())?;
        Ok(json!({"resolution": state.resolution}))
    }

    fn clipboard(&self, arguments: &Value) -> Result<Value, String> {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| "action is required".to_string())?;
        let state = self.live_state()?;
        let display = state
            .wayland
            .as_deref()
            .ok_or_else(|| "state has no Wayland display".to_string())?;
        match action {
            "read" => Ok(json!({
                "text": clipboard::read(&state.run, display).map_err(|error| error.to_string())?
            })),
            "write" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "text is required for write".to_string())?;
                if text.len() > 65_536 {
                    return Err("clipboard text is limited to 65536 bytes".into());
                }
                clipboard::write(&state.run, display, text).map_err(|error| error.to_string())?;
                Ok(json!({"ok": true}))
            }
            other => Err(format!("unknown clipboard action: {other}")),
        }
    }

    fn guide(&self, arguments: &Value) -> Result<Value, String> {
        let topic = arguments
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("targeting");
        let text = match topic {
            "targeting" => {
                "Call windows to get Sway ids, titles, app ids, and rects. Prefer the window id. Use window action=focus before typing. Screenshot coordinates are session pixels; click takes x,y."
            }
            "input" => {
                "Keyboard: call window focus, then type, key, or hotkey. Pointer: move, click, scroll, drag, stroke. Click requires x,y. The pointer is absolute in session pixels. Use releasekeys after an interrupted input sequence."
            }
            "screenshots" => {
                "screenshot returns an image block and a host path. JPEG is the default for lower cost; use PNG for text-heavy frames. scale divides coordinates in the returned image. The output size is in sandbox_status.resolution."
            }
            "recovery" => {
                "If an app fails, call sandbox_log. If input is stuck, call releasekeys. If the session is stale, sandbox_stop then sandbox_start. Host access is never granted by these calls; use request_access and the user's approval."
            }
            "reference" => {
                "Lifecycle: sandbox_status, sandbox_start, sandbox_stop, resolution, sandbox_log. Run: sandbox_exec. Observe: windows, wait_window, screenshot. Control: window. Input: move, click, scroll, drag, stroke, type, key, hotkey, releasekeys. Files: copy_in, copy_out. Clipboard: clipboard. Access: grants, request_access."
            }
            other => return Err(format!("unknown guide topic: {other}")),
        };
        Ok(json!({"topic": topic, "text": text}))
    }

    fn wait(&self, arguments: &Value) -> Result<Value, String> {
        let kind = arguments
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "kind is required".to_string())?;
        match kind {
            "window" | "window_gone" => {
                let mut wait = arguments.clone();
                if let Some(object) = wait.as_object_mut() {
                    object.insert("gone".into(), json!(kind == "window_gone"));
                }
                self.wait_window(&wait)
            }
            "time" => {
                let ms = arguments
                    .get("ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(60_000);
                if ms > 0 {
                    thread::sleep(Duration::from_millis(ms));
                }
                Ok(json!({"slept_ms": ms}))
            }
            other => Err(format!("unsupported wait kind: {other}")),
        }
    }

    fn app(&self, arguments: &Value) -> Result<Value, String> {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| "action is required".to_string())?;
        let app_id = arguments.get("app_id").and_then(Value::as_str);
        let title = arguments.get("title").and_then(Value::as_str);
        let state = self.live_state()?;
        let socket = state
            .sway_sock
            .clone()
            .ok_or_else(|| "state has no Sway socket".to_string())?;
        let client =
            unbox_platform::sway::SwayClient::connect(socket).map_err(|error| error.to_string())?;
        match action {
            "list" => {
                let windows = client.windows().map_err(|error| error.to_string())?;
                let windows: Vec<_> = windows
                    .into_iter()
                    .filter(|window| matches_window(window, app_id, title))
                    .collect();
                Ok(json!({"windows": windows}))
            }
            "close" => {
                if app_id.is_none() && title.is_none() {
                    return Err("app close needs app_id or title".into());
                }
                let windows = client.windows().map_err(|error| error.to_string())?;
                let mut closed = 0;
                for window in windows
                    .iter()
                    .filter(|window| matches_window(window, app_id, title))
                {
                    client
                        .run(&format!("[con_id={}] kill", window.id.0))
                        .map_err(|error| error.to_string())?;
                    closed += 1;
                }
                Ok(json!({"closed": closed}))
            }
            "launch" => {
                let command = arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .filter(|command| !command.trim().is_empty())
                    .ok_or_else(|| "command is required for launch".to_string())?;
                let existing: Vec<u64> = client
                    .windows()
                    .map_err(|error| error.to_string())?
                    .iter()
                    .map(|window| window.id.0)
                    .collect();
                client.exec(command).map_err(|error| error.to_string())?;
                let wait = arguments
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(60_000);
                if wait == 0 {
                    return Ok(json!({"ok": true, "command": command}));
                }
                let deadline = Instant::now() + Duration::from_millis(wait);
                loop {
                    let windows = client.windows().map_err(|error| error.to_string())?;
                    if let Some(window) = windows.iter().find(|window| {
                        !existing.contains(&window.id.0) && matches_window(window, app_id, title)
                    }) {
                        return Ok(json!({"window": window, "existing": false}));
                    }
                    if Instant::now() >= deadline {
                        if let Some(window) = windows
                            .iter()
                            .find(|window| matches_window(window, app_id, title))
                        {
                            return Ok(json!({"window": window, "existing": true}));
                        }
                        return Err("launch_failed: no matching window appeared".into());
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            other => Err(format!("unknown app action: {other}")),
        }
    }

    fn observe(&self, arguments: &Value) -> Result<ToolOutput, String> {
        let app_id = arguments.get("app_id").and_then(Value::as_str);
        let title = arguments.get("title").and_then(Value::as_str);
        let state = self.live_state()?;
        let socket = state
            .sway_sock
            .clone()
            .ok_or_else(|| "state has no Sway socket".to_string())?;
        let windows = unbox_platform::sway::SwayClient::connect(socket)
            .map_err(|error| error.to_string())?
            .windows()
            .map_err(|error| error.to_string())?;
        let windows: Vec<_> = windows
            .into_iter()
            .filter(|window| matches_window(window, app_id, title))
            .collect();
        let mut output = self.screenshot(arguments)?;
        if let Some(object) = output.text.as_object_mut() {
            object.insert("windows".into(), json!(windows));
            object.insert("ax".into(), json!(false));
        }
        Ok(output)
    }

    fn request_access(&self, arguments: &Value) -> Result<Value, String> {
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "path is required".to_string())?;
        let mode = arguments
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| "mode is required".to_string())?
            .parse::<GrantMode>()
            .map_err(|error| error.to_string())?;
        let reason = arguments
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("no reason given");

        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("path must be absolute".into());
        }
        Grant::new(path.clone(), mode).map_err(|error| error.to_string())?;
        let canonical = std::fs::canonicalize(&path)
            .map_err(|error| format!("path does not exist: {}: {error}", path.display()))?;
        let grant = Grant::new(canonical, mode).map_err(|error| error.to_string())?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        match home {
            Some(home) if !grant.path.starts_with(&home) || grant.path == home => {
                return Err(format!(
                    "path must be inside the user's home directory: {}",
                    grant.path.display()
                ));
            }
            None => return Err("HOME is not set".into()),
            _ => {}
        }

        let mut request = requests::add(&self.base, &grant.path, mode, reason)
            .map_err(|error| error.to_string())?;
        audit::record(
            &self.base,
            "request",
            &grant.path,
            Some(mode),
            "agent",
            Some(reason),
        )
        .map_err(|error| error.to_string())?;

        if !self.interactive {
            return Ok(json!({
                "status": request.status,
                "decision": "pending",
                "applied": false,
                "request": request,
                "note": "Headless mode: no approval dialog was opened.",
            }));
        }

        let running = session::load(&self.base)
            .map_err(|error| error.to_string())?
            .is_some_and(|state| session::is_alive(&state));
        if !running {
            if let Ok(Some(_lock)) = requests::try_approval_lock(&self.base) {
                approval::no_session();
            }
            return Ok(json!({
                "status": "pending",
                "decision": "no_session",
                "applied": false,
                "request": request,
                "note": "No sandbox session is running. Start one with unbox start and request again.",
            }));
        }

        let decision_grant =
            Grant::new(grant.path.clone(), mode).map_err(|error| error.to_string())?;
        match live_grants::add_requested(&self.base, decision_grant, reason, &request.id) {
            Ok(state) => {
                let applied = state
                    .grants
                    .iter()
                    .find(|item| item.path == grant.path && item.mode == mode)
                    .cloned();
                request.status = "approved".into();
                Ok(json!({
                    "status": "approved",
                    "decision": "approved",
                    "applied": true,
                    "request": request,
                    "grant": applied,
                    "note": "The user clicked Approve in the desktop dialog.",
                }))
            }
            Err(Error::ApprovalDenied { reason }) => {
                requests::deny(&self.base, &grant.path, Some(mode), reason.as_deref())
                    .map_err(|error| error.to_string())?;
                request.status = "denied".into();
                request.deny_reason = reason.clone();
                report_audit(&self.base, "deny", &grant.path, mode, reason.as_deref());
                let note = match &reason {
                    Some(reason) => format!("The user denied the request: {reason}"),
                    None => "The user denied the request without a reason.".into(),
                };
                Ok(json!({
                    "status": "denied",
                    "decision": "denied",
                    "applied": false,
                    "denyReason": reason,
                    "request": request,
                    "note": note,
                }))
            }
            Err(Error::ApprovalTimedOut) => {
                requests::set_status(&self.base, &grant.path, Some(mode), "expired")
                    .map_err(|error| error.to_string())?;
                request.status = "expired".into();
                report_audit(&self.base, "expire", &grant.path, mode, None);
                Ok(json!({
                    "status": "expired",
                    "decision": "timed_out",
                    "applied": false,
                    "request": request,
                    "note": "The approval dialog timed out.",
                }))
            }
            Err(Error::ApprovalBusy) => Ok(json!({
                "status": "busy",
                "decision": "busy",
                "applied": false,
                "request": request,
                "note": "Another approval dialog is already open.",
            })),
            Err(Error::ApprovalUnavailable(error)) => {
                let notified = match notify::access_request(&request) {
                    Ok(()) => true,
                    Err(notify_error) => {
                        eprintln!("warning: {notify_error}");
                        false
                    }
                };
                Ok(json!({
                    "status": "pending",
                    "decision": "unavailable",
                    "applied": false,
                    "request": request,
                    "notified": notified,
                    "note": format!(
                        "Could not open the approval dialog: {error}. The request is pending."
                    ),
                }))
            }
            Err(error) => {
                let _ = requests::set_status(&self.base, &grant.path, Some(mode), "error");
                Err(format!(
                    "the user approved the request, but the grant failed: {error}"
                ))
            }
        }
    }

    fn write_response(&self, out: &mut impl Write, response: &Response) -> io::Result<()> {
        let encoded = serde_json::to_string(response).map_err(io::Error::other)?;
        writeln!(out, "{encoded}")?;
        out.flush()
    }
}

fn report_audit(base: &Path, action: &str, path: &Path, mode: GrantMode, detail: Option<&str>) {
    if let Err(error) = audit::record(base, action, path, Some(mode), "user", detail) {
        eprintln!("warning: could not write the audit log: {error}");
    }
}

struct ToolOutput {
    text: Value,
    image: Option<(String, &'static str)>,
}

fn text(value: Value) -> ToolOutput {
    ToolOutput {
        text: value,
        image: None,
    }
}

fn render_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
    }
}

fn integer(arguments: &Value, key: &str) -> Result<i32, String> {
    arguments
        .get(key)
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| format!("{key} is required"))
}

fn point(arguments: &Value, key: &str) -> Result<(i32, i32), String> {
    arguments
        .get(key)
        .ok_or_else(|| format!("{key} is required"))
        .and_then(parse_point)
}

fn parse_point(value: &Value) -> Result<(i32, i32), String> {
    let array = value
        .as_array()
        .ok_or_else(|| "point must be [x, y]".to_string())?;
    if array.len() != 2 {
        return Err("point must be [x, y]".into());
    }
    let x = array[0]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| "point x is not an integer".to_string())?;
    let y = array[1]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| "point y is not an integer".to_string())?;
    Ok((x, y))
}

fn matches_window(
    window: &unbox_platform::sway::Window,
    app_id: Option<&str>,
    title: Option<&str>,
) -> bool {
    app_id.is_none_or(|app_id| window.app_id == app_id)
        && title.is_none_or(|title| window.title.to_lowercase().contains(&title.to_lowercase()))
}

fn safe_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err("name must be a single file name with no slashes".into());
    }
    Ok(name)
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Server;
    use crate::protocol::Request;
    use serde_json::json;

    fn temp_base() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "unbox-mcp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn call(server: &mut Server, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        let request = Request {
            _jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(json!({"name": name, "arguments": arguments})),
        };
        let response = server.handle(request).expect("response");
        response.result.expect("result")
    }

    #[test]
    fn registry_contains_status() {
        let server = Server::new();
        assert!(server.tools().get("sandbox_status").is_some());
    }

    #[test]
    fn registry_contains_grants() {
        let server = Server::new();
        assert!(server.tools().get("grants").is_some());
    }

    #[test]
    fn registry_contains_request_access() {
        let server = Server::new();
        assert!(server.tools().get("request_access").is_some());
    }

    #[test]
    fn registry_contains_sandbox_tools() {
        let server = Server::new();
        for name in [
            "sandbox_start",
            "sandbox_stop",
            "sandbox_exec",
            "sandbox_log",
            "windows",
            "wait_window",
            "window",
            "screenshot",
            "copy_in",
            "copy_out",
            "move",
            "click",
            "scroll",
            "drag",
            "stroke",
            "type",
            "key",
            "hotkey",
            "releasekeys",
            "resolution",
            "clipboard",
            "guide",
            "app",
            "wait",
            "observe",
        ] {
            assert!(server.tools().get(name).is_some(), "{name} is missing");
        }
    }

    #[test]
    fn copy_names_reject_paths() {
        assert!(super::safe_name("script.sh").is_ok());
        for name in ["", ".", "..", "a/b", "../x", "a\0b"] {
            assert!(super::safe_name(name).is_err(), "{name:?} should fail");
        }
    }

    #[test]
    fn status_reports_no_session() {
        let base = temp_base();
        let mut server = Server::test_server(base.clone());
        let result = call(&mut server, "sandbox_status", json!({}));
        assert_eq!(result["isError"], json!(false));
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"running\": false"));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_does_not_create_a_grant() {
        let base = temp_base();
        let home = std::env::var("HOME").unwrap();
        let path = std::path::PathBuf::from(home).join(format!(
            ".unbox-mcp-request-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        let path = path.display().to_string();
        let mut server = Server::test_server(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": path, "mode": "read", "reason": "read a file"}),
        );
        assert_eq!(result["isError"], json!(false));
        let grants = call(&mut server, "grants", json!({}));
        let text = grants["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"grants\": []"));
        assert!(text.contains("\"status\": \"pending\""));
        std::fs::remove_dir_all(path.as_str()).unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_rejects_paths_outside_home() {
        let base = temp_base();
        let mut server = Server::test_server(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": "/etc", "mode": "read"}),
        );
        assert_eq!(result["isError"], json!(true));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_rejects_parent_traversal() {
        let base = temp_base();
        let home = std::env::var("HOME").unwrap();
        let path = format!("{home}/../etc");
        let mut server = Server::test_server(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": path, "mode": "read"}),
        );
        assert_eq!(result["isError"], json!(true));
        std::fs::remove_dir_all(base).unwrap();
    }
}
