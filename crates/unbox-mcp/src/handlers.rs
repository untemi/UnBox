//! Tool dispatch handlers bridging MCP JSON arguments to `unbox-compositor`.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use unbox_compositor::session;
use unbox_core::{
    BatchStep, DaemonRequest, DaemonResponse, ImageFormat, KeyOp, MarkSpec, PointerOp, Rect,
    Resolution, SandboxPolicy, WaitKind, WindowOp,
};

pub struct ToolOutput {
    pub text: Value,
    pub image: Option<(String, String)>,
}

impl ToolOutput {
    pub fn ok(text: Value) -> Self {
        Self { text, image: None }
    }
}

pub struct Context<'a> {
    pub base: &'a Path,
    pub default_resolution: Resolution,
    pub default_policy: &'a SandboxPolicy,
}

pub fn dispatch(ctx: &Context<'_>, name: &str, args: &Value) -> Result<ToolOutput, String> {
    match name {
        "session" => handle_session(ctx, args),
        "exec" => handle_exec(ctx, args),
        "windows" => handle_windows(ctx, args),
        "screenshot" => handle_screenshot(ctx, args),
        "click" => handle_click(ctx, args),
        "type" => handle_type(ctx, args),
        "wait" => handle_wait(ctx, args),
        "clipboard" => handle_clipboard(ctx, args),
        "files" => handle_files(ctx, args),
        "batch" => handle_batch(ctx, args),
        other => Err(format!("not_found: unknown tool '{other}'")),
    }
}

fn send_daemon(base: &Path, req: &DaemonRequest) -> Result<ToolOutput, String> {
    match session::send(base, req).map_err(|e| e.to_string())? {
        DaemonResponse::Ok { data } => Ok(ToolOutput::ok(data)),
        DaemonResponse::Image {
            meta,
            data_base64,
            mime,
        } => Ok(ToolOutput {
            text: serde_json::to_value(meta).unwrap_or_else(|_| json!({"ok": true})),
            image: Some((data_base64, mime)),
        }),
        DaemonResponse::Batch {
            data,
            image_base64,
            mime,
        } => Ok(ToolOutput {
            text: data,
            image: image_base64.zip(mime),
        }),
        DaemonResponse::Err { code, message } => {
            let is_batch_report = message.starts_with('{')
                && serde_json::from_str::<Value>(&message)
                    .ok()
                    .and_then(|v| v.get("failed_step").cloned())
                    .is_some();
            if message.starts_with(&format!("{code}:")) || is_batch_report {
                Err(message)
            } else {
                Err(format!("{code}: {message}"))
            }
        }
    }
}

fn handle_session(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");

    match action {
        "status" => match session::load(ctx.base).map_err(|e| e.to_string())? {
            Some(state) if session::is_alive(&state) => {
                send_daemon(ctx.base, &DaemonRequest::Status)
            }
            _ => Ok(ToolOutput::ok(json!({
                "running": false,
                "policy": ctx.default_policy,
            }))),
        },
        "start" => {
            if let Some(existing) = session::load(ctx.base).map_err(|e| e.to_string())?
                && session::is_alive(&existing)
            {
                let mut out = send_daemon(ctx.base, &DaemonRequest::Status)?;
                if let Some(obj) = out.text.as_object_mut() {
                    obj.insert("attached".into(), json!(true));
                }
                return Ok(out);
            }
            let width = opt_u32(args, "width")?.unwrap_or(ctx.default_resolution.width);
            let height = opt_u32(args, "height")?.unwrap_or(ctx.default_resolution.height);
            let res = Resolution::new(width, height).map_err(|e| e.to_string())?;
            let state = session::start(ctx.base, res, ctx.default_policy.clone())
                .map_err(|e| e.to_string())?;
            if let Ok(mut out) = send_daemon(ctx.base, &DaemonRequest::Status) {
                if let Some(obj) = out.text.as_object_mut() {
                    obj.insert("attached".into(), json!(false));
                }
                return Ok(out);
            }
            Ok(ToolOutput::ok(json!({
                "running": true,
                "attached": false,
                "session_id": state.session_id,
                "resolution": state.resolution.to_string(),
                "width": state.resolution.width,
                "height": state.resolution.height,
                "policy": state.policy,
            })))
        }
        "stop" => {
            let stopped = session::stop(ctx.base).map_err(|e| e.to_string())?;
            Ok(ToolOutput::ok(json!({"ok": true, "stopped": stopped})))
        }
        "resize" => {
            let width = req_u32(args, "width")?;
            let height = req_u32(args, "height")?;
            send_daemon(ctx.base, &DaemonRequest::Resize { width, height })
        }
        other => Err(format!("invalid_args: unknown session action '{other}'")),
    }
}

fn build_exec_request(args: &Value) -> Result<DaemonRequest, String> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "invalid_args: command is required".to_string())?
        .to_string();
    let background = args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(30_000);
    let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_string);
    let wait_window_ms = args
        .get("wait_window_ms")
        .and_then(Value::as_u64)
        .unwrap_or(if background { 3_000 } else { 0 });

    Ok(DaemonRequest::Exec {
        command,
        background,
        timeout_ms,
        cwd,
        wait_window_ms,
    })
}

fn handle_exec(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_exec_request(args)?)
}

fn build_windows_request(args: &Value) -> Result<DaemonRequest, String> {
    let action_str = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let action = match action_str {
        "list" => WindowOp::List,
        "focus" => WindowOp::Focus,
        "close" => WindowOp::Close,
        "resize" => WindowOp::Resize,
        "move" => WindowOp::Move,
        "maximize" => WindowOp::Maximize,
        other => return Err(format!("invalid_args: unknown windows action '{other}'")),
    };
    let (window_id, query) = parse_window_selector(args.get("window"));
    Ok(DaemonRequest::WindowAction {
        action,
        window_id,
        query,
        x: opt_i32(args, "x")?,
        y: opt_i32(args, "y")?,
        width: opt_u32(args, "width")?,
        height: opt_u32(args, "height")?,
    })
}

fn handle_windows(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_windows_request(args)?)
}

fn build_screenshot_request(args: &Value) -> Result<DaemonRequest, String> {
    let (window_id, window_query) = parse_window_selector(args.get("window"));
    let region = parse_region(args.get("region"))?;
    let format = match args.get("format").and_then(Value::as_str).unwrap_or("jpeg") {
        "png" => ImageFormat::Png,
        "jpeg" | "jpg" => ImageFormat::Jpeg,
        other => return Err(format!("invalid_args: unknown format '{other}'")),
    };
    let quality = args.get("quality").and_then(Value::as_u64).unwrap_or(80) as u8;
    let scale = args.get("scale").and_then(Value::as_f64).unwrap_or(1.0) as f32;
    let grid = args.get("grid").and_then(Value::as_u64).unwrap_or(0) as u32;
    let mark = parse_mark(args.get("mark"))?;
    let save_path = match args.get("save_name").and_then(Value::as_str) {
        Some(raw) => Some(safe_filename(Some(raw))?.to_string()),
        None => None,
    };
    let sample = parse_sample_points(args.get("sample"))?;
    let no_image = args
        .get("no_image")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let if_changed = args
        .get("if_changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(DaemonRequest::Screenshot {
        window_id,
        window_query,
        region,
        format,
        quality,
        scale,
        grid,
        mark,
        save_path,
        sample,
        no_image,
        if_changed,
    })
}

fn handle_screenshot(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_screenshot_request(args)?)
}

fn build_click_request(args: &Value) -> Result<DaemonRequest, String> {
    let action = match args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("click")
    {
        "click" => PointerOp::Click,
        "move" => PointerOp::Move,
        "drag" => PointerOp::Drag,
        "scroll" => PointerOp::Scroll,
        other => return Err(format!("invalid_args: unknown click action '{other}'")),
    };
    let (window_id, window_query) = parse_window_selector(args.get("window"));
    let modifiers = args
        .get("modifiers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let (scroll_dx, scroll_dy) = if let Some(dir) = args.get("direction").and_then(Value::as_str) {
        let amt = args
            .get("amount")
            .and_then(Value::as_i64)
            .unwrap_or(3)
            .clamp(1, 50) as i32;
        match dir {
            "up" => (0, -amt),
            "down" => (0, amt),
            "left" => (-amt, 0),
            "right" => (amt, 0),
            other => {
                return Err(format!(
                    "invalid_args: unknown scroll direction '{other}' (expected up, down, left, right)"
                ));
            }
        }
    } else {
        (
            opt_i32(args, "scroll_dx")?.unwrap_or(0),
            opt_i32(args, "scroll_dy")?.unwrap_or(0),
        )
    };

    let check_change = args
        .get("check_change")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expect_change = args
        .get("expect_change")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let settle_ms = args.get("settle_ms").and_then(Value::as_u64).unwrap_or(200);

    Ok(DaemonRequest::Pointer {
        action,
        x: opt_i32(args, "x")?,
        y: opt_i32(args, "y")?,
        to_x: opt_i32(args, "to_x")?,
        to_y: opt_i32(args, "to_y")?,
        window_id,
        window_query,
        button: args.get("button").and_then(Value::as_u64).unwrap_or(1) as u8,
        count: args.get("count").and_then(Value::as_u64).unwrap_or(1) as u32,
        hover_ms: args.get("hover_ms").and_then(Value::as_u64).unwrap_or(20),
        hold_ms: args.get("hold_ms").and_then(Value::as_u64).unwrap_or(35),
        duration_ms: args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(150),
        scroll_dx,
        scroll_dy,
        modifiers,
        check_change,
        expect_change,
        settle_ms,
    })
}

fn handle_click(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_click_request(args)?)
}

fn build_type_request(args: &Value) -> Result<DaemonRequest, String> {
    let explicit_action = args.get("action").and_then(Value::as_str);
    let action = match explicit_action {
        Some("type") => KeyOp::Type,
        Some("key") => KeyOp::Tap,
        Some("hotkey") => KeyOp::Hotkey,
        Some("down") => KeyOp::Down,
        Some("up") => KeyOp::Up,
        Some("release") => KeyOp::ReleaseAll,
        Some(other) => return Err(format!("invalid_args: unknown type action '{other}'")),
        None => {
            if args.get("combo").is_some() {
                KeyOp::Hotkey
            } else if args.get("key").is_some() {
                KeyOp::Tap
            } else {
                KeyOp::Type
            }
        }
    };
    let method = match args.get("method").and_then(Value::as_str) {
        None => None,
        Some(m @ ("auto" | "keys" | "paste")) => Some(m.to_string()),
        Some(other) => {
            return Err(format!(
                "invalid_args: unknown type method '{other}' (expected auto, keys, or paste)"
            ));
        }
    };
    let (window_id, window_query) = parse_window_selector(args.get("window"));
    let check_change = args
        .get("check_change")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expect_change = args
        .get("expect_change")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let settle_ms = args.get("settle_ms").and_then(Value::as_u64).unwrap_or(200);

    Ok(DaemonRequest::Keyboard {
        action,
        text: args.get("text").and_then(Value::as_str).map(str::to_string),
        key: args.get("key").and_then(Value::as_str).map(str::to_string),
        combo: args
            .get("combo")
            .and_then(Value::as_str)
            .map(str::to_string),
        window_id,
        window_query,
        delay_ms: args.get("delay_ms").and_then(Value::as_u64).unwrap_or(4),
        method,
        check_change,
        expect_change,
        settle_ms,
    })
}

fn handle_type(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_type_request(args)?)
}

fn build_wait_request(args: &Value) -> Result<DaemonRequest, String> {
    let kind = match args.get("kind").and_then(Value::as_str).unwrap_or("time") {
        "time" => WaitKind::Time,
        "window" => WaitKind::Window,
        "window_gone" => WaitKind::WindowGone,
        "stable" => WaitKind::Stable,
        "change" => WaitKind::Change,
        other => return Err(format!("invalid_args: unknown wait kind '{other}'")),
    };
    let (window_id, window_query) = parse_window_selector(args.get("window"));
    Ok(DaemonRequest::Wait {
        kind,
        window_id,
        window_query,
        timeout_ms: args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(5_000),
        quiet_ms: args.get("quiet_ms").and_then(Value::as_u64).unwrap_or(300),
        ms: args.get("ms").and_then(Value::as_u64).unwrap_or(500),
    })
}

fn handle_wait(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_wait_request(args)?)
}

fn build_clipboard_request(args: &Value) -> Result<DaemonRequest, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_args: action is required".to_string())?;
    match action {
        "read" => Ok(DaemonRequest::ClipboardRead),
        "write" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "invalid_args: text is required for clipboard write".to_string())?
                .to_string();
            Ok(DaemonRequest::ClipboardWrite { text })
        }
        other => Err(format!("invalid_args: unknown clipboard action '{other}'")),
    }
}

fn handle_clipboard(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    send_daemon(ctx.base, &build_clipboard_request(args)?)
}

fn handle_files(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    let state = session::load_live(ctx.base).map_err(|e| e.to_string())?;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_args: action is required".to_string())?;

    match action {
        "list" => {
            let list_dir = |dir: &Path| -> Vec<Value> {
                let Ok(entries) = fs::read_dir(dir) else {
                    return Vec::new();
                };
                entries
                    .flatten()
                    .filter_map(|e| {
                        let meta = e.metadata().ok()?;
                        if !meta.is_file() {
                            return None;
                        }
                        Some(json!({
                            "name": e.file_name().to_string_lossy(),
                            "bytes": meta.len(),
                        }))
                    })
                    .collect()
            };
            Ok(ToolOutput::ok(json!({
                "in": list_dir(&state.paths.input),
                "out": list_dir(&state.paths.out),
            })))
        }
        "put" => {
            let name = safe_filename(args.get("name").and_then(Value::as_str))?;
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "invalid_args: text is required for put".to_string())?;
            if text.len() > 1024 * 1024 {
                return Err("invalid_args: put text limited to 1 MiB".into());
            }
            let overwrite = args
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dst = state.paths.input.join(name);
            if dst.exists() && !overwrite {
                return Err("invalid_args: file already exists (pass overwrite: true)".into());
            }
            fs::write(&dst, text).map_err(|e| format!("io_error: {e}"))?;
            Ok(ToolOutput::ok(json!({
                "ok": true,
                "name": name,
                "bytes": text.len(),
                "sandbox_path": format!("/sandbox/in/{name}"),
            })))
        }
        "get" => {
            let name = safe_filename(args.get("name").and_then(Value::as_str))?;
            let src = state.paths.out.join(name);
            let meta = fs::symlink_metadata(&src)
                .map_err(|_| format!("not_found: /sandbox/out/{name} does not exist"))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("invalid_args: target must be a regular file".into());
            }
            if meta.len() > 1024 * 1024 {
                return Err("invalid_args: file exceeds 1 MiB text read limit".into());
            }
            let bytes = fs::read(&src).map_err(|e| format!("io_error: {e}"))?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            Ok(ToolOutput::ok(json!({
                "ok": true,
                "name": name,
                "bytes": bytes.len(),
                "text": text,
            })))
        }
        other => Err(format!("invalid_args: unknown files action '{other}'")),
    }
}

fn handle_batch(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, String> {
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "invalid_args: steps array is required".to_string())?;
    if steps.is_empty() || steps.len() > 200 {
        return Err("invalid_args: batch requires 1 to 200 steps".into());
    }
    let step_delay_ms = args
        .get("step_delay_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(2000);
    let compact = args.get("compact").and_then(Value::as_bool).unwrap_or(true);

    let mut batch_steps = Vec::with_capacity(steps.len());

    for (idx, step) in steps.iter().enumerate() {
        let tool = step
            .get("tool")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("invalid_args: step {idx} missing tool"))?;
        let label = step
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_string);
        let step_args = step.get("args").cloned().unwrap_or_else(|| json!({}));
        let request = match tool {
            "click" => build_click_request(&step_args),
            "type" => build_type_request(&step_args),
            "wait" => build_wait_request(&step_args),
            "windows" => build_windows_request(&step_args),
            "screenshot" => build_screenshot_request(&step_args),
            "exec" => build_exec_request(&step_args),
            "clipboard" => build_clipboard_request(&step_args),
            other => {
                return Err(format!(
                    "invalid_args: step {idx} unsupported tool '{other}'"
                ));
            }
        }
        .map_err(|err| {
            let mut report = json!({
                "ok": false,
                "failed_step": idx,
                "completed_steps": idx,
                "tool": tool,
                "error": err,
            });
            if let Some(ref lbl) = label
                && let Some(obj) = report.as_object_mut()
            {
                obj.insert("label".into(), json!(lbl));
            }
            serde_json::to_string(&report).unwrap_or(err)
        })?;
        batch_steps.push(BatchStep {
            label,
            tool: tool.to_string(),
            request,
        });
    }

    send_daemon(
        ctx.base,
        &DaemonRequest::Batch {
            steps: batch_steps,
            step_delay_ms,
            compact,
        },
    )
}

fn parse_window_selector(val: Option<&Value>) -> (Option<u64>, Option<String>) {
    match val {
        Some(Value::Number(n)) => (n.as_u64(), None),
        Some(Value::String(s)) => {
            if let Ok(id) = s.trim().parse::<u64>() {
                (Some(id), None)
            } else if !s.trim().is_empty() {
                (None, Some(s.trim().to_string()))
            } else {
                (None, None)
            }
        }
        _ => (None, None),
    }
}

fn parse_region(val: Option<&Value>) -> Result<Option<Rect>, String> {
    let Some(v) = val else { return Ok(None) };
    let arr = v
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| "invalid_args: region must be [x, y, width, height]".to_string())?;
    let x = arr[0]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| "invalid_args: invalid region x".to_string())?;
    let y = arr[1]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| "invalid_args: invalid region y".to_string())?;
    let width = arr[2]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "invalid_args: invalid region width".to_string())?;
    let height = arr[3]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "invalid_args: invalid region height".to_string())?;
    Ok(Some(Rect {
        x,
        y,
        width,
        height,
    }))
}

fn parse_mark(val: Option<&Value>) -> Result<Option<MarkSpec>, String> {
    let Some(v) = val else { return Ok(None) };
    if let Some(s) = v.as_str() {
        if s.eq_ignore_ascii_case("last") {
            return Ok(Some(MarkSpec::Last("last".to_string())));
        }
        return Err(format!(
            "invalid_args: mark must be [x, y] or 'last', got '{s}'"
        ));
    }
    let arr = v
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| "invalid_args: mark must be [x, y] or 'last'".to_string())?;
    let x = arr[0]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| "invalid_args: invalid mark x".to_string())?;
    let y = arr[1]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| "invalid_args: invalid mark y".to_string())?;
    Ok(Some(MarkSpec::Point([x, y])))
}

fn parse_sample_points(val: Option<&Value>) -> Result<Vec<[i32; 2]>, String> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    let arr = v
        .as_array()
        .ok_or_else(|| "invalid_args: sample must be an array of [x, y] points".to_string())?;
    if arr.len() > 32 {
        return Err("invalid_args: sample supports at most 32 points".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let pt = item
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| "invalid_args: each sample point must be [x, y]".to_string())?;
        let x = pt[0]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| "invalid_args: invalid sample x".to_string())?;
        let y = pt[1]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| "invalid_args: invalid sample y".to_string())?;
        out.push([x, y]);
    }
    Ok(out)
}

fn safe_filename(raw: Option<&str>) -> Result<&str, String> {
    let name = raw.ok_or_else(|| "invalid_args: name is required".to_string())?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err("invalid_args: name must be a single filename with no path separators".into());
    }
    Ok(name)
}

fn opt_u32(args: &Value, key: &str) -> Result<Option<u32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("invalid_args: {key} must be a non-negative integer")),
    }
}

fn req_u32(args: &Value, key: &str) -> Result<u32, String> {
    opt_u32(args, key)?.ok_or_else(|| format!("invalid_args: {key} is required"))
}

fn opt_i32(args: &Value, key: &str) -> Result<Option<i32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("invalid_args: {key} must be an integer")),
    }
}
