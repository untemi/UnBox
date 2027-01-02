//! Tool dispatch handlers bridging MCP JSON arguments to `unbox-compositor`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};
use unbox_compositor::session;
use unbox_core::config::expand_tilde;
use unbox_core::{
    AfterAction, AssertSpec, BatchStep, ClipboardEntry, ColorQuery, DaemonRequest, DaemonResponse,
    ImageFormat, InputPace, KeyOp, MarkSpec, MountMode, MountSpec, PointerOp, Rect, Resolution,
    SandboxPolicy, WaitKind, WindowOp,
};

use crate::sessions::{SessionManager, StartPlan, StatusPlan, parse_session_selector};

#[derive(Debug)]
pub struct ToolOutput {
    pub text: Value,
    pub image: Option<(String, String)>,
}

impl ToolOutput {
    pub fn ok(text: Value) -> Self {
        Self { text, image: None }
    }
}

#[derive(Debug)]
pub struct ToolError {
    pub message: String,
    pub image: Option<(String, String)>,
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self {
            message,
            image: None,
        }
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_string(),
            image: None,
        }
    }
}

pub struct Context<'a> {
    pub sessions: &'a SessionManager,
    pub default_resolution: Resolution,
    pub default_policy: &'a SandboxPolicy,
}

pub fn dispatch(ctx: &Context<'_>, name: &str, args: &Value) -> Result<ToolOutput, ToolError> {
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
        other => Err(format!("not_found: unknown tool '{other}'").into()),
    }
}

fn send_daemon(base: &Path, req: &DaemonRequest) -> Result<ToolOutput, ToolError> {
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
        DaemonResponse::Err {
            code,
            message,
            image_base64,
            mime,
        } => {
            let is_batch_report = message.starts_with('{')
                && serde_json::from_str::<Value>(&message)
                    .ok()
                    .is_some_and(|v| {
                        v.get("failed_step").is_some() || v.get("validation_error_step").is_some()
                    });
            let formatted = if message.starts_with(&format!("{code}:")) || is_batch_report {
                message
            } else {
                format!("{code}: {message}")
            };
            Err(ToolError {
                message: formatted,
                image: image_base64.zip(mime),
            })
        }
    }
}

fn validate_allowed_keys(tool: &str, args: &Value, allowed: &[&str]) -> Result<(), String> {
    let Some(obj) = args.as_object() else {
        if args.is_null() {
            return Ok(());
        }
        return Err(format!(
            "invalid_args: {tool} arguments must be a JSON object"
        ));
    };
    if tool == "click" && (obj.contains_key("from_x") || obj.contains_key("from_y")) {
        return Err(
            "invalid_args: click does not accept from_x/from_y; use x/y for the start point (with to_x/to_y for drag)"
                .to_string(),
        );
    }
    let mut unexpected: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !unexpected.is_empty() {
        unexpected.sort_unstable();
        let keys = unexpected.join(", ");
        return Err(format!(
            "invalid_args: unknown argument key(s) [{keys}] for {tool}"
        ));
    }
    Ok(())
}

fn handle_session(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    validate_allowed_keys(
        "session",
        args,
        &[
            "session",
            "action",
            "width",
            "height",
            "res",
            "name",
            "fresh",
            "xwayland",
            "reason",
            "net",
            "mounts",
            "timeout_ms",
            "after",
            "grid",
        ],
    )?;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    let selector = parse_session_selector(args);

    match action {
        "status" => match ctx.sessions.plan_status(selector) {
            StatusPlan::Empty {
                root_base,
                root_isolated,
            } => Ok(ToolOutput::ok(json!({
                "running": false,
                "base": root_base.display().to_string(),
                "isolated": root_isolated,
                "policy": ctx.default_policy,
            }))),
            StatusPlan::NotFound { selector } => Ok(ToolOutput::ok(json!({
                "running": false,
                "session": selector,
            }))),
            StatusPlan::Multiple { active_count } => Ok(ToolOutput::ok(json!({
                "running": true,
                "multiple": true,
                "active_count": active_count,
                "hint": "Pass the session_id returned by your session start on every tool call.",
            }))),
            StatusPlan::Single {
                target,
                active_sessions,
            } => match session::load(&target.base).map_err(|e| e.to_string())? {
                Some(state) if session::is_alive(&state) => {
                    let mut out = send_daemon(&target.base, &DaemonRequest::Status)?;
                    if let Some(obj) = out.text.as_object_mut() {
                        if let Some(ref name) = state.name {
                            obj.insert("name".into(), json!(name));
                        }
                        obj.insert("base".into(), json!(target.base.display().to_string()));
                        obj.insert("isolated".into(), json!(target.isolated));
                        obj.insert("active_sessions".into(), json!(active_sessions));
                        obj.insert(
                            "stop_command".into(),
                            json!(format!("unbox stop {}", state.session_id)),
                        );
                    }
                    Ok(out)
                }
                _ => Ok(ToolOutput::ok(json!({
                    "running": false,
                    "base": target.base.display().to_string(),
                    "isolated": target.isolated,
                    "policy": ctx.default_policy,
                }))),
            },
        },
        "start" => {
            let fresh = opt_bool(args, "fresh")?.unwrap_or(false);
            let xwayland_override = opt_bool(args, "xwayland")?;
            let (width, height) = parse_session_dimensions(args, Some(ctx.default_resolution))?;
            let res = Resolution::new(width, height).map_err(|e| e.to_string())?;
            let raw_name = opt_str(args, "name")?;

            match ctx.sessions.plan_start(selector, raw_name, fresh)? {
                StartPlan::Attach {
                    target,
                    active_sessions,
                } => {
                    let state = session::load(&target.base).map_err(|e| e.to_string())?;
                    let mut out = send_daemon(&target.base, &DaemonRequest::Status)?;
                    if let Some(obj) = out.text.as_object_mut() {
                        obj.insert("attached".into(), json!(true));
                        if let Some(ref st) = state {
                            if let Some(ref name) = st.name {
                                obj.insert("name".into(), json!(name));
                            }
                            obj.insert(
                                "stop_command".into(),
                                json!(format!("unbox stop {}", st.session_id)),
                            );
                        }
                        obj.insert("base".into(), json!(target.base.display().to_string()));
                        obj.insert("isolated".into(), json!(target.isolated));
                        obj.insert("active_sessions".into(), json!(active_sessions));
                        if active_sessions > 1 {
                            obj.insert(
                                "multi_session_hint".into(),
                                json!("Multiple sessions are active on this MCP server; pass session: \"<session_id>\" on every subsequent tool call."),
                            );
                        }
                    }
                    Ok(out)
                }
                StartPlan::Start {
                    target,
                    slot_id,
                    replace_existing,
                    name,
                    is_new_slot,
                } => {
                    let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if replace_existing
                        && let Ok(Some(existing)) = session::load(&target.base)
                        && session::is_alive(&existing)
                    {
                        let _ = session::stop(&target.base);
                    }
                    let mut start_policy = ctx.default_policy.clone();
                    if let Some(xwl) = xwayland_override {
                        start_policy.xwayland = xwl;
                    }
                    let state = match session::start_named(
                        &target.base,
                        res,
                        start_policy,
                        name.as_deref(),
                    ) {
                        Ok(st) => st,
                        Err(err) => {
                            ctx.sessions.finish_start(slot_id, is_new_slot, None);
                            return Err(err.to_string().into());
                        }
                    };
                    let active_sessions =
                        ctx.sessions
                            .finish_start(slot_id, is_new_slot, Some(&state));

                    if let Ok(mut out) = send_daemon(&target.base, &DaemonRequest::Status) {
                        if let Some(obj) = out.text.as_object_mut() {
                            obj.insert("attached".into(), json!(false));
                            if let Some(ref n) = state.name {
                                obj.insert("name".into(), json!(n));
                            }
                            obj.insert(
                                "stop_command".into(),
                                json!(format!("unbox stop {}", state.session_id)),
                            );
                            obj.insert("base".into(), json!(target.base.display().to_string()));
                            obj.insert("isolated".into(), json!(target.isolated));
                            obj.insert("active_sessions".into(), json!(active_sessions));
                            if active_sessions > 1 {
                                obj.insert(
                                    "multi_session_hint".into(),
                                    json!("Multiple sessions are active on this MCP server; pass session: \"<session_id>\" on every subsequent tool call."),
                                );
                            }
                        }
                        return Ok(out);
                    }
                    let mut fallback = json!({
                        "running": true,
                        "attached": false,
                        "base": target.base.display().to_string(),
                        "isolated": target.isolated,
                        "active_sessions": active_sessions,
                        "session_id": state.session_id,
                        "stop_command": format!("unbox stop {}", state.session_id),
                        "shots_dir": state.paths.shots.display().to_string(),
                        "out_dir": state.paths.out.display().to_string(),
                        "in_dir": state.paths.input.display().to_string(),
                        "resolution": state.resolution.to_string(),
                        "width": state.resolution.width,
                        "height": state.resolution.height,
                        "policy": state.policy,
                    });
                    if let Some(obj) = fallback.as_object_mut() {
                        if let Some(ref n) = state.name {
                            obj.insert("name".into(), json!(n));
                        }
                        if active_sessions > 1 {
                            obj.insert(
                                "multi_session_hint".into(),
                                json!("Multiple sessions are active on this MCP server; pass session: \"<session_id>\" on every subsequent tool call."),
                            );
                        }
                    }
                    Ok(ToolOutput::ok(fallback))
                }
            }
        }
        "stop" => {
            let Some(target) = ctx.sessions.resolve_stop(selector)? else {
                return Ok(ToolOutput::ok(json!({"ok": true, "stopped": false})));
            };
            let stopped = session::stop(&target.base).map_err(|e| e.to_string())?;
            ctx.sessions.remove_slot(target.slot_id);
            Ok(ToolOutput::ok(json!({"ok": true, "stopped": stopped})))
        }
        "resize" => {
            let (width, height) = parse_session_dimensions(args, None)?;
            let target = ctx.sessions.resolve(selector)?;
            let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            send_daemon(&target.base, &DaemonRequest::Resize { width, height })
        }
        "request_access" => {
            let req = build_request_access(args)?;
            let target = ctx.sessions.resolve(selector)?;
            let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            send_daemon(&target.base, &req)
        }
        "request_human" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "invalid_args: request_human requires a non-empty reason".to_string()
                })?
                .to_string();
            let timeout_ms = opt_u64_range(args, "timeout_ms", 5_000, 600_000)?.unwrap_or(120_000);
            let after = parse_after(args.get("after"))?;
            if after == AfterAction::RegionCrop {
                return Err(
                    "invalid_args: request_human does not support after='region_crop'".into(),
                );
            }
            let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;
            let req = DaemonRequest::RequestHuman {
                reason,
                timeout_ms,
                after,
                grid,
            };
            let target = ctx.sessions.resolve(selector)?;
            let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            send_daemon(&target.base, &req)
        }
        other => Err(format!("invalid_args: unknown session action '{other}'").into()),
    }
}

fn build_exec_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "exec",
        args,
        &[
            "session",
            "command",
            "background",
            "timeout_ms",
            "cwd",
            "wait_window_ms",
            "maximize",
            "after",
            "grid",
        ],
    )?;
    let command = opt_str(args, "command")?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "invalid_args: command is required".to_string())?
        .to_string();
    let background = opt_bool(args, "background")?.unwrap_or(false);
    let timeout_ms = opt_u64_range(args, "timeout_ms", 100, 300_000)?.unwrap_or(30_000);
    let cwd = opt_str(args, "cwd")?.map(str::to_string);
    let wait_window_ms = opt_u64_range(args, "wait_window_ms", 0, 15_000)?
        .unwrap_or(if background { 10_000 } else { 0 });
    let maximize = opt_bool(args, "maximize")?.unwrap_or(background);
    let after = parse_after(args.get("after"))?;
    if after == AfterAction::RegionCrop {
        return Err(
            "invalid_args: exec does not support after='region_crop' (use 'thumbnail', 'full', or 'changed_crop')"
                .into(),
        );
    }
    let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;

    Ok(DaemonRequest::Exec {
        command,
        background,
        timeout_ms,
        cwd,
        wait_window_ms,
        maximize,
        after,
        grid,
    })
}

fn send_for_session(
    ctx: &Context<'_>,
    args: &Value,
    req: &DaemonRequest,
) -> Result<ToolOutput, ToolError> {
    let target = ctx.sessions.resolve(parse_session_selector(args))?;
    let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
    send_daemon(&target.base, req)
}

fn handle_exec(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let req = build_exec_request(args)?;
    send_for_session(ctx, args, &req)
}

fn build_windows_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "windows",
        args,
        &["session", "action", "window", "x", "y", "width", "height"],
    )?;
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
    let (window_id, query) = parse_window_selector(args.get("window"))?;
    Ok(DaemonRequest::WindowAction {
        action,
        window_id,
        query,
        x: opt_i32(args, "x")?,
        y: opt_i32(args, "y")?,
        width: opt_u32_range(args, "width", 1, u32::MAX)?,
        height: opt_u32_range(args, "height", 1, u32::MAX)?,
    })
}

fn handle_windows(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let req = build_windows_request(args)?;
    if matches!(
        req,
        DaemonRequest::WindowAction {
            action: WindowOp::List,
            ..
        }
    ) {
        let target = ctx.sessions.resolve(parse_session_selector(args))?;
        return send_daemon(&target.base, &req);
    }
    send_for_session(ctx, args, &req)
}

fn parse_regions(raw: Option<&Value>) -> Result<Vec<Rect>, String> {
    let Some(val) = raw else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val.as_array().ok_or_else(|| {
        "invalid_args: regions must be an array of [x, y, width, height]".to_string()
    })?;
    if arr.is_empty() || arr.len() > 8 {
        return Err("invalid_args: regions must contain between 1 and 8 rectangles".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(r) = parse_region(Some(item))? {
            out.push(r);
        } else {
            return Err("invalid_args: each regions item must be [x, y, width, height]".into());
        }
    }
    Ok(out)
}

fn parse_find_color(raw: Option<&Value>) -> Result<Option<ColorQuery>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let obj = val.as_object().ok_or_else(|| {
        "invalid_args: find_color must be an object {hex, tolerance?}".to_string()
    })?;
    for k in obj.keys() {
        if !matches!(k.as_str(), "hex" | "tolerance") {
            return Err(format!(
                "invalid_args: unknown find_color key '{k}' (expected hex, tolerance)"
            ));
        }
    }
    let hex = obj
        .get("hex")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "invalid_args: find_color.hex is required".to_string())?;
    unbox_compositor::capture::parse_hex_rgb(hex).map_err(|e| e.to_string())?;
    let tolerance = opt_u64_range(val, "tolerance", 0, 255)?.unwrap_or(8) as u8;
    Ok(Some(ColorQuery {
        hex: hex.to_string(),
        tolerance,
    }))
}

fn build_screenshot_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "screenshot",
        args,
        &[
            "session",
            "window",
            "region",
            "regions",
            "format",
            "quality",
            "scale",
            "grid",
            "mark",
            "save_name",
            "sample",
            "find_color",
            "no_image",
            "if_changed",
            "cursor",
        ],
    )?;
    let (window_id, window_query) = parse_window_selector(args.get("window"))?;
    let region = parse_region(args.get("region"))?;
    let regions = parse_regions(args.get("regions"))?;
    if !regions.is_empty() && (region.is_some() || window_id.is_some() || window_query.is_some()) {
        return Err("invalid_args: regions is mutually exclusive with region and window".into());
    }
    let find_color = parse_find_color(args.get("find_color"))?;
    let save_path = match opt_str(args, "save_name")? {
        Some(raw) => Some(safe_filename(Some(raw))?.to_string()),
        None => None,
    };
    let format = match opt_str(args, "format")? {
        Some("png") => ImageFormat::Png,
        Some("jpeg" | "jpg") => ImageFormat::Jpeg,
        Some(other) => return Err(format!("invalid_args: unknown format '{other}'")),
        None => {
            if save_path
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with(".png"))
            {
                ImageFormat::Png
            } else {
                ImageFormat::Jpeg
            }
        }
    };
    let quality = opt_u64_range(args, "quality", 1, 100)?.unwrap_or(80) as u8;
    let scale = opt_f32_range(args, "scale", 0.1, 4.0)?.unwrap_or(1.0);
    let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;
    let mark = parse_mark(args.get("mark"))?;
    let sample = parse_sample_points(args.get("sample"))?;
    let no_image = opt_bool(args, "no_image")?.unwrap_or(false);
    let if_changed = opt_bool(args, "if_changed")?.unwrap_or(false);
    let cursor = opt_bool(args, "cursor")?.unwrap_or(true);

    Ok(DaemonRequest::Screenshot {
        window_id,
        window_query,
        region,
        regions,
        format,
        quality,
        scale,
        grid,
        mark,
        save_path,
        sample,
        find_color,
        no_image,
        if_changed,
        cursor,
    })
}

fn handle_screenshot(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let req = build_screenshot_request(args)?;
    send_for_session(ctx, args, &req)
}

fn build_click_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "click",
        args,
        &[
            "session",
            "action",
            "x",
            "y",
            "dx",
            "dy",
            "steps",
            "to_x",
            "to_y",
            "points",
            "window",
            "button",
            "count",
            "pace",
            "hover_ms",
            "hold_ms",
            "duration_ms",
            "direction",
            "amount",
            "scroll_dx",
            "scroll_dy",
            "modifiers",
            "region",
            "check_change",
            "expect_change",
            "min_change_pct",
            "settle_ms",
            "wait_ms",
            "after",
            "crop_pad",
            "grid",
        ],
    )?;
    let mut action = match args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("click")
    {
        "click" => PointerOp::Click,
        "move" => PointerOp::Move,
        "drag" => PointerOp::Drag,
        "drag_path" => PointerOp::DragPath,
        "scroll" => PointerOp::Scroll,
        "down" => PointerOp::Down,
        "up" => PointerOp::Up,
        other => return Err(format!("invalid_args: unknown click action '{other}'")),
    };
    let (window_id, window_query) = parse_window_selector(args.get("window"))?;
    let modifiers = match args.get("modifiers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    "invalid_args: modifiers must be an array of strings".to_string()
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("invalid_args: modifiers must be an array of strings".into()),
    };

    let (scroll_dx, scroll_dy) = if let Some(dir) = opt_str(args, "direction")? {
        let amt = opt_u64_range(args, "amount", 1, 50)?.unwrap_or(3) as i32;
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

    let pace = parse_pace(args.get("pace"))?;
    let region = parse_region(args.get("region"))?;
    let after = parse_after(args.get("after"))?;
    if after == AfterAction::RegionCrop && region.is_none() {
        return Err(
            "invalid_args: after='region_crop' requires region [x, y, width, height]".into(),
        );
    }
    let crop_pad = opt_u64_range(args, "crop_pad", 0, 200)?.unwrap_or(24) as u32;
    let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;
    let check_change = opt_bool(args, "check_change")?.unwrap_or(false);
    let expect_change = opt_bool(args, "expect_change")?.unwrap_or(false);
    let min_change_pct = opt_f64_range(args, "min_change_pct", 0.0, 100.0)?;
    let settle_ms = opt_u64_range(args, "settle_ms", 20, 3000)?.unwrap_or(350);
    let wait_ms = opt_u64_range(args, "wait_ms", 0, 15_000)?.unwrap_or(0);

    let x = opt_i32(args, "x")?;
    let y = opt_i32(args, "y")?;
    let to_x = opt_i32(args, "to_x")?;
    let to_y = opt_i32(args, "to_y")?;
    let dx = opt_i32_range(args, "dx", -10_000, 10_000)?;
    let dy = opt_i32_range(args, "dy", -10_000, 10_000)?;
    let steps = opt_u64_range(args, "steps", 1, 200)?.map(|v| v as u32);
    let points = parse_points(args.get("points"))?;
    if !points.is_empty() && action == PointerOp::Drag {
        action = PointerOp::DragPath;
    }
    if action == PointerOp::DragPath {
        if points.is_empty() {
            return Err(
                "invalid_args: drag_path requires points: [[x1, y1], [x2, y2], ...]".into(),
            );
        }
        if x.is_some()
            || y.is_some()
            || to_x.is_some()
            || to_y.is_some()
            || dx.is_some()
            || dy.is_some()
            || steps.is_some()
        {
            return Err(
                "invalid_args: drag_path points are mutually exclusive with x/y/to_x/to_y/dx/dy/steps"
                    .into(),
            );
        }
    } else if !points.is_empty() {
        return Err(
            "invalid_args: points is only supported with action='drag_path' or action='drag'"
                .into(),
        );
    }
    if dx.is_some() || dy.is_some() {
        if !matches!(
            action,
            PointerOp::Move | PointerOp::Click | PointerOp::Drag | PointerOp::Down | PointerOp::Up
        ) {
            return Err("invalid_args: dx and dy are not supported with action='scroll'".into());
        }
        if x.is_some() || y.is_some() || to_x.is_some() || to_y.is_some() {
            return Err(
                "invalid_args: specify either absolute x/y/to_x/to_y or relative dx/dy, not both"
                    .into(),
            );
        }
    } else if steps.is_some() {
        return Err("invalid_args: steps requires relative dx or dy".into());
    }
    if x.is_some() != y.is_some() {
        return Err("invalid_args: x and y must both be provided when targeting a point".into());
    }
    if to_x.is_some() != to_y.is_some() {
        return Err(
            "invalid_args: to_x and to_y must both be provided when specifying a drag endpoint"
                .into(),
        );
    }

    Ok(DaemonRequest::Pointer {
        action,
        x,
        y,
        dx,
        dy,
        steps,
        to_x,
        to_y,
        points,
        window_id,
        window_query,
        button: opt_u64_range(args, "button", 1, 5)?.unwrap_or(1) as u8,
        count: opt_u64_range(args, "count", 1, 5)?.unwrap_or(1) as u32,
        hover_ms: opt_u64_range(args, "hover_ms", 0, 500)?,
        hold_ms: opt_u64_range(args, "hold_ms", 5, 500)?,
        duration_ms: opt_u64_range(args, "duration_ms", 10, 5000)?,
        scroll_dx,
        scroll_dy,
        modifiers,
        pace,
        region,
        check_change,
        expect_change,
        min_change_pct,
        settle_ms,
        wait_ms,
        after,
        crop_pad,
        grid,
    })
}

fn handle_click(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let req = build_click_request(args)?;
    send_for_session(ctx, args, &req)
}

fn build_type_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "type",
        args,
        &[
            "session",
            "action",
            "text",
            "text_file",
            "key",
            "combo",
            "x",
            "y",
            "window",
            "pace",
            "delay_ms",
            "hold_ms",
            "method",
            "focus_click",
            "clear",
            "submit",
            "region",
            "check_change",
            "expect_change",
            "min_change_pct",
            "settle_ms",
            "wait_ms",
            "after",
            "crop_pad",
            "grid",
        ],
    )?;
    let explicit_action = opt_str(args, "action")?;
    let action = match explicit_action {
        Some("type") => KeyOp::Type,
        Some("key") => KeyOp::Tap,
        Some("hotkey") => KeyOp::Hotkey,
        Some("down") => KeyOp::Down,
        Some("up") => KeyOp::Up,
        Some("release") => KeyOp::ReleaseAll,
        Some(other) => return Err(format!("invalid_args: unknown type action '{other}'")),
        None => {
            if has_non_null(args, "combo") {
                KeyOp::Hotkey
            } else if has_non_null(args, "key") {
                KeyOp::Tap
            } else {
                KeyOp::Type
            }
        }
    };
    let method = match opt_str(args, "method")? {
        None => None,
        Some(m @ ("auto" | "keys" | "paste")) => Some(m.to_string()),
        Some(other) => {
            return Err(format!(
                "invalid_args: unknown type method '{other}' (expected auto, keys, or paste)"
            ));
        }
    };
    let pace = parse_pace(args.get("pace"))?;
    let region = parse_region(args.get("region"))?;
    let after = parse_after(args.get("after"))?;
    if after == AfterAction::RegionCrop && region.is_none() {
        return Err(
            "invalid_args: after='region_crop' requires region [x, y, width, height]".into(),
        );
    }
    let crop_pad = opt_u64_range(args, "crop_pad", 0, 200)?.unwrap_or(24) as u32;
    let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;
    let x = opt_i32(args, "x")?;
    let y = opt_i32(args, "y")?;
    if x.is_some() != y.is_some() {
        return Err("invalid_args: x and y must both be provided when targeting a point".into());
    }
    let default_delay = match pace {
        InputPace::Fast => 1,
        InputPace::Compat => {
            if action == KeyOp::Tap {
                20
            } else {
                4
            }
        }
        InputPace::Slow => 100,
    };
    let text = opt_str(args, "text")?.map(str::to_string);
    let text_file = opt_str(args, "text_file")?.map(str::to_string);
    if text.is_some() && text_file.is_some() {
        return Err("invalid_args: specify either text or text_file, not both".into());
    }
    let delay_max = if action == KeyOp::Tap { 5_000 } else { 250 };
    let delay_ms = opt_u64_range(args, "delay_ms", 1, delay_max)?.unwrap_or(default_delay);
    let hold_ms = opt_u64_range(args, "hold_ms", 1, 10_000)?;
    if hold_ms.is_some() && action != KeyOp::Tap {
        return Err("invalid_args: hold_ms is only supported with action='key'".into());
    }
    let (window_id, window_query) = parse_window_selector(args.get("window"))?;
    let focus_click = parse_focus_click(args.get("focus_click"))?;
    if focus_click > 0 && x.is_none() {
        return Err("invalid_args: focus_click requires x and y".into());
    }
    let clear = opt_bool(args, "clear")?.unwrap_or(false);
    let submit = opt_bool(args, "submit")?.unwrap_or(false);
    if (clear || submit) && action != KeyOp::Type {
        return Err("invalid_args: clear and submit are only supported with action='type'".into());
    }
    let check_change = opt_bool(args, "check_change")?.unwrap_or(false);
    let expect_change = opt_bool(args, "expect_change")?.unwrap_or(false);
    let min_change_pct = opt_f64_range(args, "min_change_pct", 0.0, 100.0)?;
    let settle_ms = opt_u64_range(args, "settle_ms", 20, 3000)?.unwrap_or(350);
    let wait_ms = opt_u64_range(args, "wait_ms", 0, 15_000)?.unwrap_or(0);

    Ok(DaemonRequest::Keyboard {
        action,
        text,
        text_file,
        key: opt_str(args, "key")?.map(str::to_string),
        combo: opt_str(args, "combo")?.map(str::to_string),
        x,
        y,
        window_id,
        window_query,
        delay_ms,
        hold_ms,
        method,
        focus_click,
        clear,
        submit,
        pace,
        region,
        check_change,
        expect_change,
        min_change_pct,
        settle_ms,
        wait_ms,
        after,
        crop_pad,
        grid,
    })
}

fn handle_type(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let req = build_type_request(args)?;
    send_for_session(ctx, args, &req)
}

fn build_wait_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "wait",
        args,
        &[
            "session",
            "kind",
            "window",
            "region",
            "ms",
            "timeout_ms",
            "quiet_ms",
            "min_change_pct",
            "max_change_pct",
            "since_last_shot",
            "wait_ms",
            "after",
            "crop_pad",
            "grid",
        ],
    )?;
    let kind = match args.get("kind").and_then(Value::as_str).unwrap_or("time") {
        "time" => WaitKind::Time,
        "window" => WaitKind::Window,
        "window_gone" => WaitKind::WindowGone,
        "stable" => WaitKind::Stable,
        "change" => WaitKind::Change,
        other => return Err(format!("invalid_args: unknown wait kind '{other}'")),
    };
    let (window_id, window_query) = parse_window_selector(args.get("window"))?;
    let region = parse_region(args.get("region"))?;
    let after = parse_after(args.get("after"))?;
    if after == AfterAction::RegionCrop && region.is_none() {
        return Err(
            "invalid_args: after='region_crop' requires region [x, y, width, height]".into(),
        );
    }
    let min_change_pct = opt_f64_range(args, "min_change_pct", 0.0, 100.0)?;
    if min_change_pct.is_some() && kind != WaitKind::Change {
        return Err("invalid_args: min_change_pct is only supported with kind='change'".into());
    }
    let max_change_pct = opt_f64_range(args, "max_change_pct", 0.0, 100.0)?;
    if max_change_pct.is_some() && kind != WaitKind::Stable {
        return Err("invalid_args: max_change_pct is only supported with kind='stable'".into());
    }
    let since_last_shot = opt_bool(args, "since_last_shot")?;
    if since_last_shot.is_some() && kind != WaitKind::Change {
        return Err("invalid_args: since_last_shot is only supported with kind='change'".into());
    }
    let wait_ms = opt_u64_range(args, "wait_ms", 0, 15_000)?.unwrap_or(0);
    let crop_pad = opt_u64_range(args, "crop_pad", 0, 200)?.unwrap_or(24) as u32;
    let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;
    Ok(DaemonRequest::Wait {
        kind,
        window_id,
        window_query,
        region,
        timeout_ms: opt_u64_range(args, "timeout_ms", 50, 300_000)?.unwrap_or(5_000),
        quiet_ms: opt_u64_range(args, "quiet_ms", 50, 10_000)?.unwrap_or(300),
        ms: opt_u64_range(args, "ms", 0, 180_000)?.unwrap_or(500),
        min_change_pct,
        max_change_pct,
        since_last_shot,
        wait_ms,
        after,
        crop_pad,
        grid,
    })
}

fn build_assert_request(args: &Value) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "assert",
        args,
        &[
            "kind",
            "x",
            "y",
            "hex",
            "tolerance",
            "negate",
            "window",
            "name",
            "dir",
            "area",
            "min_bytes",
        ],
    )?;
    let kind = args.get("kind").and_then(Value::as_str).ok_or_else(|| {
        "invalid_args: assert requires kind (pixel_equals, window_exists, or file_exists)"
            .to_string()
    })?;
    let negate = opt_bool(args, "negate")?.unwrap_or(false);
    let spec = match kind {
        "pixel_equals" => {
            let x = opt_i32(args, "x")?
                .ok_or_else(|| "invalid_args: pixel_equals requires x".to_string())?;
            let y = opt_i32(args, "y")?
                .ok_or_else(|| "invalid_args: pixel_equals requires y".to_string())?;
            let hex = opt_str(args, "hex")?
                .ok_or_else(|| "invalid_args: pixel_equals requires hex (#RRGGBB)".to_string())?
                .to_string();
            unbox_compositor::capture::parse_hex_rgb(&hex).map_err(|e| e.to_string())?;
            let tolerance = opt_u64_range(args, "tolerance", 0, 255)?.unwrap_or(0) as u8;
            AssertSpec::PixelEquals {
                x,
                y,
                hex,
                tolerance,
                negate,
            }
        }
        "window_exists" => {
            let (window_id, query) = parse_window_selector(args.get("window"))?;
            AssertSpec::WindowExists {
                window_id,
                query,
                negate,
            }
        }
        "file_exists" => {
            let name = safe_filename(opt_str(args, "name")?)?.to_string();
            let raw_dir = match opt_str(args, "dir")? {
                Some(d) => Some(d),
                None => opt_str(args, "area")?,
            };
            let dir = match raw_dir {
                None => None,
                Some(d @ ("out" | "in" | "shots")) => Some(d.to_string()),
                Some(other) => {
                    return Err(format!(
                        "invalid_args: unknown assert file dir '{other}' (expected out, in, or shots)"
                    ));
                }
            };
            let min_bytes = match args.get("min_bytes") {
                None | Some(Value::Null) => 0,
                Some(v) => v.as_u64().ok_or_else(|| {
                    "invalid_args: min_bytes must be a non-negative integer".to_string()
                })?,
            };
            AssertSpec::FileExists {
                name,
                dir,
                min_bytes,
                negate,
            }
        }
        other => {
            return Err(format!(
                "invalid_args: unknown assert kind '{other}' (expected pixel_equals, window_exists, or file_exists)"
            ));
        }
    };
    Ok(DaemonRequest::Assert(spec))
}

fn handle_wait(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let req = build_wait_request(args)?;
    send_for_session(ctx, args, &req)
}

fn infer_mime_from_filename(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".txt") || lower.ends_with(".md") {
        "text/plain;charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn build_clipboard_request(
    args: &Value,
    session_base: Option<&Path>,
) -> Result<DaemonRequest, String> {
    validate_allowed_keys(
        "clipboard",
        args,
        &[
            "session",
            "action",
            "text",
            "html",
            "mime",
            "base64",
            "file",
            "dir",
            "save_name",
            "encoding",
        ],
    )?;
    let action =
        opt_str(args, "action")?.ok_or_else(|| "invalid_args: action is required".to_string())?;
    match action {
        "read" => {
            let mime = opt_str(args, "mime")?
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let save_name = match opt_str(args, "save_name")? {
                Some(raw) => Some(safe_filename(Some(raw))?.to_string()),
                None => None,
            };
            let encoding = match opt_str(args, "encoding")? {
                None => None,
                Some(e @ ("auto" | "utf8" | "base64")) => Some(e.to_string()),
                Some(other) => {
                    return Err(format!(
                        "invalid_args: unknown clipboard encoding '{other}' (expected auto, utf8, or base64)"
                    ));
                }
            };
            Ok(DaemonRequest::ClipboardRead {
                mime,
                save_name,
                encoding,
            })
        }
        "mimes" => Ok(DaemonRequest::ClipboardMimes),
        "clear" => Ok(DaemonRequest::ClipboardClear),
        "write" => {
            let mut entries: Vec<ClipboardEntry> = Vec::new();
            let mut total_bytes: usize = 0;
            let custom_mime = opt_str(args, "mime")?
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let text_val = opt_str(args, "text")?;
            let html_val = opt_str(args, "html")?;
            let b64_val = opt_str(args, "base64")?;
            let file_val = opt_str(args, "file")?;

            if text_val.is_none() && html_val.is_none() && b64_val.is_none() && file_val.is_none() {
                return Err(
                    "invalid_args: clipboard write requires text, html, base64, or file".into(),
                );
            }
            if b64_val.is_some() && file_val.is_some() {
                return Err(
                    "invalid_args: clipboard write base64 and file are mutually exclusive".into(),
                );
            }

            if let Some(html) = html_val {
                total_bytes = total_bytes.saturating_add(html.len());
                if total_bytes > MAX_FILE_BYTES {
                    return Err(format!(
                        "invalid_args: clipboard payload exceeds {MAX_FILE_BYTES} bytes"
                    ));
                }
                entries.push(ClipboardEntry {
                    mime: "text/html".to_string(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(html.as_bytes()),
                });
            }
            if let Some(b64) = b64_val {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .map_err(|err| format!("invalid_args: invalid base64: {err}"))?;
                total_bytes = total_bytes.saturating_add(raw.len());
                if total_bytes > MAX_FILE_BYTES {
                    return Err(format!(
                        "invalid_args: clipboard payload exceeds {MAX_FILE_BYTES} bytes"
                    ));
                }
                let mime = custom_mime
                    .unwrap_or("application/octet-stream")
                    .to_string();
                entries.push(ClipboardEntry {
                    mime,
                    data_base64: b64.trim().to_string(),
                });
            }
            if let Some(raw_name) = file_val {
                let name = safe_filename(Some(raw_name))?;
                let base = session_base.ok_or_else(|| {
                    "invalid_args: clipboard write file requires an active session".to_string()
                })?;
                let area = match opt_str(args, "dir")? {
                    None | Some("in") => "in",
                    Some("out") => "out",
                    Some("shots") => "shots",
                    Some(other) => {
                        return Err(format!(
                            "invalid_args: unknown clipboard dir '{other}' (expected in, out, or shots)"
                        ));
                    }
                };
                let path = base.join(area).join(name);
                let raw = read_file_nofollow(
                    &path,
                    MAX_FILE_BYTES,
                    &format!("clipboard file '{name}' in {area}"),
                )?;
                total_bytes = total_bytes.saturating_add(raw.len());
                if total_bytes > MAX_FILE_BYTES {
                    return Err(format!(
                        "invalid_args: clipboard payload exceeds {MAX_FILE_BYTES} bytes"
                    ));
                }
                let mime = custom_mime
                    .unwrap_or_else(|| infer_mime_from_filename(name))
                    .to_string();
                entries.push(ClipboardEntry {
                    mime,
                    data_base64: base64::engine::general_purpose::STANDARD.encode(&raw),
                });
            }

            let text_only = if let Some(t) = text_val {
                total_bytes = total_bytes.saturating_add(t.len());
                if total_bytes > MAX_FILE_BYTES {
                    return Err(format!(
                        "invalid_args: clipboard payload exceeds {MAX_FILE_BYTES} bytes"
                    ));
                }
                if let Some(m) = custom_mime
                    && b64_val.is_none()
                    && file_val.is_none()
                    && !unbox_compositor::state::is_plain_text_mime(m)
                {
                    entries.push(ClipboardEntry {
                        mime: m.to_string(),
                        data_base64: base64::engine::general_purpose::STANDARD.encode(t.as_bytes()),
                    });
                    None
                } else {
                    Some(t.to_string())
                }
            } else {
                None
            };

            Ok(DaemonRequest::ClipboardWrite {
                text: text_only,
                entries,
            })
        }
        other => Err(format!(
            "invalid_args: unknown clipboard action '{other}' (expected read, write, mimes, or clear)"
        )),
    }
}

fn handle_clipboard(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    let target = ctx.sessions.resolve(parse_session_selector(args))?;
    let req = build_clipboard_request(args, Some(&target.base))?;
    let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
    send_daemon(&target.base, &req)
}

const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_BATCH_STEPS: usize = 500;
const MAX_REPEAT_DEPTH: usize = 4;
const MAX_BATCH_EXPANDED_BYTES: usize = 16 * 1024 * 1024;

#[cfg(target_os = "linux")]
const O_CLOEXEC: i32 = 0o2000000;
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "aarch64", target_arch = "arm"))
))]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(target_os = "linux")]
const ELOOP: i32 = 40;

fn read_file_nofollow(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    opts.custom_flags(O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
    let file = opts.open(path).map_err(|err| {
        #[cfg(target_os = "linux")]
        if err.raw_os_error() == Some(ELOOP) {
            return format!("invalid_args: {label} must not be a symlink");
        }
        if err.kind() == std::io::ErrorKind::NotFound {
            format!("not_found: {label} does not exist")
        } else {
            format!("io_error: open {label}: {err}")
        }
    })?;
    let meta = file
        .metadata()
        .map_err(|err| format!("io_error: stat {label}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("invalid_args: {label} must be a regular file"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "invalid_args: {label} exceeds {max_bytes} byte limit"
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|err| format!("io_error: read {label}: {err}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "invalid_args: {label} exceeds {max_bytes} byte limit"
        ));
    }
    Ok(buf)
}

fn write_file_nofollow(path: &Path, bytes: &[u8], overwrite: bool) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    if overwrite {
        opts.create(true).truncate(false);
        #[cfg(target_os = "linux")]
        opts.custom_flags(O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
    } else {
        opts.create_new(true);
        #[cfg(target_os = "linux")]
        opts.custom_flags(O_NOFOLLOW | O_CLOEXEC);
    }
    let mut file = opts.open(path).map_err(|err| {
        #[cfg(target_os = "linux")]
        if err.raw_os_error() == Some(ELOOP) {
            return "invalid_args: target must not be a symlink".to_string();
        }
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            "invalid_args: file already exists (pass overwrite: true)".to_string()
        } else {
            format!("io_error: {err}")
        }
    })?;
    let meta = file.metadata().map_err(|e| format!("io_error: {e}"))?;
    if !meta.is_file() {
        return Err("invalid_args: target must be a regular file".into());
    }
    if overwrite {
        file.set_len(0).map_err(|e| format!("io_error: {e}"))?;
    }
    file.write_all(bytes).map_err(|e| format!("io_error: {e}"))
}

fn estimate_json_bytes(val: &Value) -> usize {
    match val {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len().saturating_add(2),
        Value::Array(arr) => arr.iter().fold(2usize, |acc, v| {
            acc.saturating_add(estimate_json_bytes(v) + 1)
        }),
        Value::Object(map) => map.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(
                k.len()
                    .saturating_add(4)
                    .saturating_add(estimate_json_bytes(v)),
            )
        }),
    }
}

fn charge_batch_bytes(remaining: &mut usize, bytes: usize) -> Result<(), String> {
    if bytes > *remaining {
        return Err(format!(
            "invalid_args: expanded batch payload exceeds max {MAX_BATCH_EXPANDED_BYTES} bytes"
        ));
    }
    *remaining -= bytes;
    Ok(())
}

fn handle_files(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    validate_allowed_keys(
        "files",
        args,
        &[
            "session",
            "action",
            "name",
            "text",
            "base64",
            "encoding",
            "overwrite",
        ],
    )?;
    let target = ctx.sessions.resolve(parse_session_selector(args))?;
    let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
    let state = session::load_live(&target.base).map_err(|e| e.to_string())?;
    let action =
        opt_str(args, "action")?.ok_or_else(|| "invalid_args: action is required".to_string())?;

    match action {
        "list" => {
            let list_dir = |dir: &Path| -> Vec<Value> {
                let Ok(entries) = fs::read_dir(dir) else {
                    return Vec::new();
                };
                let mut items: Vec<Value> = entries
                    .flatten()
                    .filter_map(|e| {
                        let meta = fs::symlink_metadata(e.path()).ok()?;
                        if meta.file_type().is_symlink() || !meta.is_file() {
                            return None;
                        }
                        Some(json!({
                            "name": e.file_name().to_string_lossy(),
                            "bytes": meta.len(),
                        }))
                    })
                    .collect();
                items.sort_by(|a, b| {
                    a.get("name")
                        .and_then(Value::as_str)
                        .cmp(&b.get("name").and_then(Value::as_str))
                });
                items
            };
            Ok(ToolOutput::ok(json!({
                "in": list_dir(&state.paths.input),
                "out": list_dir(&state.paths.out),
                "shots": list_dir(&state.paths.shots),
            })))
        }
        "put" => {
            let name = safe_filename(opt_str(args, "name")?)?;
            let text = opt_str(args, "text")?;
            let b64 = opt_str(args, "base64")?;
            let bytes: Vec<u8> = match (text, b64) {
                (Some(_), Some(_)) => {
                    return Err(
                        "invalid_args: specify either text or base64 for put, not both".into(),
                    );
                }
                (None, None) => {
                    return Err("invalid_args: text or base64 is required for put".into());
                }
                (Some(t), None) => {
                    if t.len() > MAX_FILE_BYTES {
                        return Err("invalid_args: put payload limited to 10 MiB".into());
                    }
                    t.as_bytes().to_vec()
                }
                (None, Some(encoded)) => {
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(encoded.trim())
                        .map_err(|e| format!("invalid_args: invalid base64 payload: {e}"))?;
                    if decoded.len() > MAX_FILE_BYTES {
                        return Err("invalid_args: decoded base64 payload limited to 10 MiB".into());
                    }
                    decoded
                }
            };
            let overwrite = opt_bool(args, "overwrite")?.unwrap_or(false);
            let dst = state.paths.input.join(name);
            write_file_nofollow(&dst, &bytes, overwrite)?;
            Ok(ToolOutput::ok(json!({
                "ok": true,
                "name": name,
                "bytes": bytes.len(),
                "sandbox_path": format!("/sandbox/in/{name}"),
            })))
        }
        "get" => {
            let name = safe_filename(opt_str(args, "name")?)?;
            let encoding = opt_str(args, "encoding")?.unwrap_or("auto");
            if !matches!(encoding, "auto" | "utf8" | "base64") {
                return Err(format!(
                    "invalid_args: unknown encoding '{encoding}' (expected auto, utf8, or base64)"
                )
                .into());
            }
            let src = state.paths.out.join(name);
            let bytes = read_file_nofollow(&src, MAX_FILE_BYTES, &format!("/sandbox/out/{name}"))?;
            let len = bytes.len();
            match encoding {
                "base64" => {
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    Ok(ToolOutput::ok(json!({
                        "ok": true,
                        "name": name,
                        "bytes": len,
                        "encoding": "base64",
                        "base64": encoded,
                    })))
                }
                "utf8" => {
                    let text = String::from_utf8(bytes).map_err(|_| {
                        "invalid_args: file is not valid UTF-8 (pass encoding: 'base64')"
                            .to_string()
                    })?;
                    Ok(ToolOutput::ok(json!({
                        "ok": true,
                        "name": name,
                        "bytes": len,
                        "encoding": "utf8",
                        "text": text,
                    })))
                }
                _ => match String::from_utf8(bytes) {
                    Ok(text) => Ok(ToolOutput::ok(json!({
                        "ok": true,
                        "name": name,
                        "bytes": len,
                        "encoding": "utf8",
                        "text": text,
                    }))),
                    Err(err) => {
                        let encoded =
                            base64::engine::general_purpose::STANDARD.encode(err.into_bytes());
                        Ok(ToolOutput::ok(json!({
                            "ok": true,
                            "name": name,
                            "bytes": len,
                            "encoding": "base64",
                            "base64": encoded,
                        })))
                    }
                },
            }
        }
        other => Err(format!("invalid_args: unknown files action '{other}'").into()),
    }
}

fn handle_batch(ctx: &Context<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    validate_allowed_keys(
        "batch",
        args,
        &[
            "session",
            "vars",
            "step_delay_ms",
            "compact",
            "continue_on_error",
            "after",
            "grid",
            "steps",
        ],
    )?;
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "invalid_args: steps array is required".to_string())?;
    let step_delay_ms = opt_u64_range(args, "step_delay_ms", 0, 2000)?.unwrap_or(0);
    let compact = opt_bool(args, "compact")?.unwrap_or(true);
    let continue_on_error = opt_bool(args, "continue_on_error")?.unwrap_or(false);
    let after = parse_after(args.get("after"))?;
    if after == AfterAction::RegionCrop {
        return Err(
            "invalid_args: batch does not support after='region_crop' (use 'thumbnail', 'full', or 'changed_crop')"
                .into(),
        );
    }
    let grid = opt_u64_range(args, "grid", 0, 1000)?.unwrap_or(0) as u32;

    let mut root_vars = BTreeMap::new();
    if let Some(vars_val) = args.get("vars") {
        let obj = vars_val
            .as_object()
            .ok_or_else(|| "invalid_args: vars must be a JSON object".to_string())?;
        for (k, v) in obj {
            root_vars.insert(k.clone(), v.clone());
        }
    }

    let mut work_budget = 10_000usize;
    let total_expanded = count_expanded_batch_steps(steps, &root_vars, 0, &mut work_budget)?;
    if total_expanded == 0 {
        return Err(
            format!("invalid_args: batch requires 1 to {MAX_BATCH_STEPS} expanded steps").into(),
        );
    }
    if total_expanded > MAX_BATCH_STEPS {
        return Err(format!(
            "invalid_args: batch expanded to {total_expanded} steps; max is {MAX_BATCH_STEPS}"
        )
        .into());
    }

    let mut expanded = Vec::with_capacity(total_expanded);
    let mut byte_budget = MAX_BATCH_EXPANDED_BYTES;
    expand_batch_steps(steps, &root_vars, 0, &mut expanded, &mut byte_budget)?;
    if expanded.is_empty() {
        return Err(
            format!("invalid_args: batch requires 1 to {MAX_BATCH_STEPS} expanded steps").into(),
        );
    }
    if expanded.len() > MAX_BATCH_STEPS {
        return Err(format!(
            "invalid_args: batch expanded to {} steps; max is {MAX_BATCH_STEPS}",
            expanded.len()
        )
        .into());
    }

    let resolved_target = ctx.sessions.resolve(parse_session_selector(args)).ok();
    let session_base = resolved_target.as_ref().map(|t| t.base.as_path());
    let mut batch_steps = Vec::with_capacity(expanded.len());

    for (idx, step) in expanded.iter().enumerate() {
        let tool = step
            .get("tool")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("invalid_args: step {idx} missing tool"))?;
        let label = step
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_string);
        let step_args = normalize_batch_step_args(idx, step.get("args")).map_err(|err| {
            let mut report = json!({
                "ok": false,
                "validation_error_step": idx,
                "completed_steps": 0,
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
        let request = match tool {
            "click" => build_click_request(&step_args),
            "type" => build_type_request(&step_args),
            "wait" => build_wait_request(&step_args),
            "windows" => build_windows_request(&step_args),
            "screenshot" => build_screenshot_request(&step_args),
            "exec" => build_exec_request(&step_args),
            "clipboard" => build_clipboard_request(&step_args, session_base),
            "assert" => build_assert_request(&step_args),
            "batch" => Err(
                "invalid_args: nested tool 'batch' is not supported; for loops, use a repeat block with repeat + steps and no tool/args"
                    .to_string(),
            ),
            other => Err(format!("invalid_args: step {idx} unsupported tool '{other}'")),
        }
        .map_err(|err| {
            let mut report = json!({
                "ok": false,
                "validation_error_step": idx,
                "completed_steps": 0,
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

    let req = DaemonRequest::Batch {
        steps: batch_steps,
        step_delay_ms,
        compact,
        continue_on_error,
        after,
        grid,
    };
    let target = match resolved_target {
        Some(t) => t,
        None => ctx.sessions.resolve(parse_session_selector(args))?,
    };
    let _guard = target.op_lock.lock().unwrap_or_else(|e| e.into_inner());
    send_daemon(&target.base, &req)
}

fn validate_batch_step_obj(idx: usize, obj: &serde_json::Map<String, Value>) -> Result<(), String> {
    let is_repeat = obj.contains_key("repeat");
    let allowed: &[&str] = if is_repeat {
        &["label", "repeat", "steps"]
    } else {
        &["label", "tool", "args"]
    };
    let mut unexpected: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !unexpected.is_empty() {
        unexpected.sort_unstable();
        let keys = unexpected.join(", ");
        if is_repeat {
            return Err(format!(
                "invalid_args: step {idx} has unexpected top-level key(s) [{keys}]; repeat steps only allow label, repeat, and steps (place tool parameters inside \"args\": {{...}} on nested steps)"
            ));
        }
        return Err(format!(
            "invalid_args: step {idx} has unexpected top-level key(s) [{keys}]; place tool parameters inside \"args\": {{...}} (allowed top-level step keys: label, tool, args, repeat, steps)"
        ));
    }
    Ok(())
}

fn validate_batch_steps_tree(steps: &[Value], depth: usize) -> Result<(), String> {
    if depth > MAX_REPEAT_DEPTH {
        return Err(format!(
            "invalid_args: batch repeat nesting exceeds max depth of {MAX_REPEAT_DEPTH}"
        ));
    }
    for (idx, raw_step) in steps.iter().enumerate() {
        let Some(obj) = raw_step.as_object() else {
            return Err(format!("invalid_args: step {idx} must be an object"));
        };
        validate_batch_step_obj(idx, obj)?;
        if obj.contains_key("repeat") {
            let sub_steps = obj.get("steps").and_then(Value::as_array).ok_or_else(|| {
                format!("invalid_args: repeat block at step {idx} requires a steps array")
            })?;
            validate_batch_steps_tree(sub_steps, depth + 1)?;
        }
    }
    Ok(())
}

fn steps_contain_repeat(steps: &[Value]) -> bool {
    steps
        .iter()
        .any(|s| s.as_object().is_some_and(|o| o.contains_key("repeat")))
}

fn count_expanded_batch_steps(
    steps: &[Value],
    vars: &BTreeMap<String, Value>,
    depth: usize,
    work_budget: &mut usize,
) -> Result<usize, String> {
    if depth > MAX_REPEAT_DEPTH {
        return Err(format!(
            "invalid_args: batch repeat nesting exceeds max depth of {MAX_REPEAT_DEPTH}"
        ));
    }
    let mut total = 0usize;
    for (idx, raw_step) in steps.iter().enumerate() {
        let Some(obj) = raw_step.as_object() else {
            return Err(format!("invalid_args: step {idx} must be an object"));
        };
        validate_batch_step_obj(idx, obj)?;
        if let Some(repeat_spec) = obj.get("repeat") {
            let sub_steps = obj.get("steps").and_then(Value::as_array).ok_or_else(|| {
                format!("invalid_args: repeat block at step {idx} requires a steps array")
            })?;
            let mut repeat_budget = MAX_BATCH_EXPANDED_BYTES;
            let resolved_repeat = substitute_value(repeat_spec, vars, &mut repeat_budget)?;
            match resolved_repeat {
                Value::Number(n) => {
                    let count = n.as_u64().ok_or_else(|| {
                        format!(
                            "invalid_args: repeat count at step {idx} must be a non-negative integer"
                        )
                    })?;
                    if count == 0 || !steps_contain_repeat(sub_steps) {
                        validate_batch_steps_tree(sub_steps, depth + 1)?;
                        let count_usize = usize::try_from(count).unwrap_or(usize::MAX);
                        total = total.saturating_add(count_usize.saturating_mul(sub_steps.len()));
                    } else {
                        for i in 0..count {
                            if *work_budget == 0 {
                                return Ok(total.max(MAX_BATCH_STEPS + 1));
                            }
                            *work_budget -= 1;
                            let mut scope = vars.clone();
                            scope.insert("index".to_string(), json!(i));
                            let sub = count_expanded_batch_steps(
                                sub_steps,
                                &scope,
                                depth + 1,
                                work_budget,
                            )?;
                            total = total.saturating_add(sub);
                        }
                    }
                }
                Value::Array(items) => {
                    if items.is_empty() || !steps_contain_repeat(sub_steps) {
                        validate_batch_steps_tree(sub_steps, depth + 1)?;
                        total = total.saturating_add(items.len().saturating_mul(sub_steps.len()));
                    } else {
                        for (i, item) in items.into_iter().enumerate() {
                            if *work_budget == 0 {
                                return Ok(total.max(MAX_BATCH_STEPS + 1));
                            }
                            *work_budget -= 1;
                            let mut scope = vars.clone();
                            scope.insert("index".to_string(), json!(i));
                            match item {
                                Value::Object(map) => {
                                    for (k, v) in map {
                                        scope.insert(k, v);
                                    }
                                }
                                other => {
                                    scope.insert("item".to_string(), other);
                                }
                            }
                            let sub = count_expanded_batch_steps(
                                sub_steps,
                                &scope,
                                depth + 1,
                                work_budget,
                            )?;
                            total = total.saturating_add(sub);
                        }
                    }
                }
                _ => {
                    return Err(format!(
                        "invalid_args: repeat at step {idx} must be an integer or array"
                    ));
                }
            }
        } else {
            total = total.saturating_add(1);
        }
    }
    Ok(total)
}

fn expand_batch_steps(
    steps: &[Value],
    vars: &BTreeMap<String, Value>,
    depth: usize,
    out: &mut Vec<Value>,
    byte_budget: &mut usize,
) -> Result<(), String> {
    if depth > MAX_REPEAT_DEPTH {
        return Err(format!(
            "invalid_args: batch repeat nesting exceeds max depth of {MAX_REPEAT_DEPTH}"
        ));
    }
    for (idx, raw_step) in steps.iter().enumerate() {
        let Some(obj) = raw_step.as_object() else {
            return Err(format!("invalid_args: step {idx} must be an object"));
        };
        validate_batch_step_obj(idx, obj)?;
        if let Some(repeat_spec) = obj.get("repeat") {
            let sub_steps = obj.get("steps").and_then(Value::as_array).ok_or_else(|| {
                format!("invalid_args: repeat block at step {idx} requires a steps array")
            })?;
            let mut repeat_budget = *byte_budget;
            let resolved_repeat = substitute_value(repeat_spec, vars, &mut repeat_budget)?;
            match resolved_repeat {
                Value::Number(n) => {
                    let count = n.as_u64().ok_or_else(|| {
                        format!("invalid_args: repeat count at step {idx} must be a non-negative integer")
                    })?;
                    if count > MAX_BATCH_STEPS as u64 {
                        return Err(format!(
                            "invalid_args: repeat count {count} exceeds max {MAX_BATCH_STEPS} steps"
                        ));
                    }
                    if count == 0 {
                        validate_batch_steps_tree(sub_steps, depth + 1)?;
                    }
                    for i in 0..count {
                        let mut scope = vars.clone();
                        scope.insert("index".to_string(), json!(i));
                        expand_batch_steps(sub_steps, &scope, depth + 1, out, byte_budget)?;
                        if out.len() > MAX_BATCH_STEPS {
                            return Err(format!(
                                "invalid_args: batch exceeds max {MAX_BATCH_STEPS} expanded steps"
                            ));
                        }
                    }
                }
                Value::Array(items) => {
                    if items.len() > MAX_BATCH_STEPS {
                        return Err(format!(
                            "invalid_args: repeat array length {} exceeds max {MAX_BATCH_STEPS} steps",
                            items.len()
                        ));
                    }
                    if items.is_empty() {
                        validate_batch_steps_tree(sub_steps, depth + 1)?;
                    }
                    for (i, item) in items.into_iter().enumerate() {
                        let mut scope = vars.clone();
                        scope.insert("index".to_string(), json!(i));
                        match item {
                            Value::Object(map) => {
                                for (k, v) in map {
                                    scope.insert(k, v);
                                }
                            }
                            other => {
                                scope.insert("item".to_string(), other);
                            }
                        }
                        expand_batch_steps(sub_steps, &scope, depth + 1, out, byte_budget)?;
                        if out.len() > MAX_BATCH_STEPS {
                            return Err(format!(
                                "invalid_args: batch exceeds max {MAX_BATCH_STEPS} expanded steps"
                            ));
                        }
                    }
                }
                _ => {
                    return Err(format!(
                        "invalid_args: repeat at step {idx} must be an integer or array"
                    ));
                }
            }
        } else {
            if out.len() >= MAX_BATCH_STEPS {
                return Err(format!(
                    "invalid_args: batch exceeds max {MAX_BATCH_STEPS} expanded steps"
                ));
            }
            if vars.is_empty() {
                charge_batch_bytes(byte_budget, estimate_json_bytes(raw_step))?;
                out.push(raw_step.clone());
            } else {
                out.push(substitute_value(raw_step, vars, byte_budget)?);
            }
        }
    }
    Ok(())
}

fn substitute_value(
    val: &Value,
    vars: &BTreeMap<String, Value>,
    remaining_bytes: &mut usize,
) -> Result<Value, String> {
    if vars.is_empty() {
        charge_batch_bytes(remaining_bytes, estimate_json_bytes(val))?;
        return Ok(val.clone());
    }
    match val {
        Value::String(s) => substitute_string(s, vars, remaining_bytes),
        Value::Array(arr) => {
            charge_batch_bytes(remaining_bytes, 2)?;
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                out.push(substitute_value(v, vars, remaining_bytes)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            charge_batch_bytes(remaining_bytes, 2)?;
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                charge_batch_bytes(remaining_bytes, k.len().saturating_add(4))?;
                out.insert(k.clone(), substitute_value(v, vars, remaining_bytes)?);
            }
            Ok(Value::Object(out))
        }
        other => {
            charge_batch_bytes(remaining_bytes, estimate_json_bytes(other))?;
            Ok(other.clone())
        }
    }
}

fn substitute_string(
    s: &str,
    vars: &BTreeMap<String, Value>,
    remaining_bytes: &mut usize,
) -> Result<Value, String> {
    // Exact "${var}" preserves native JSON types (integers, floats, booleans, arrays).
    if let Some(inner) = s.strip_prefix("${").and_then(|t| t.strip_suffix('}'))
        && !inner.is_empty()
        && !inner.contains('{')
        && !inner.contains('}')
        && let Some(found) = vars.get(inner)
    {
        charge_batch_bytes(remaining_bytes, estimate_json_bytes(found))?;
        return Ok(found.clone());
    }
    if !s.contains("${") {
        charge_batch_bytes(remaining_bytes, s.len().saturating_add(2))?;
        return Ok(Value::String(s.to_string()));
    }
    charge_batch_bytes(remaining_bytes, 2)?;
    let mut out = String::with_capacity(s.len().min(*remaining_bytes));
    let mut rest = s;
    while let Some(pos) = rest.find("${") {
        let prefix = &rest[..pos];
        charge_batch_bytes(remaining_bytes, prefix.len())?;
        out.push_str(prefix);
        let after_open = &rest[pos + 2..];
        if let Some(end) = after_open.find('}') {
            let key = &after_open[..end];
            if let Some(found) = vars.get(key) {
                match found {
                    Value::String(vs) => {
                        charge_batch_bytes(remaining_bytes, vs.len())?;
                        out.push_str(vs);
                    }
                    Value::Null => {}
                    other => {
                        let rendered = other.to_string();
                        charge_batch_bytes(remaining_bytes, rendered.len())?;
                        out.push_str(&rendered);
                    }
                }
            } else {
                let raw_len = key.len().saturating_add(3);
                charge_batch_bytes(remaining_bytes, raw_len)?;
                out.push_str("${");
                out.push_str(key);
                out.push('}');
            }
            rest = &after_open[end + 1..];
        } else {
            let tail = &rest[pos..];
            charge_batch_bytes(remaining_bytes, tail.len())?;
            out.push_str(tail);
            rest = "";
            break;
        }
    }
    charge_batch_bytes(remaining_bytes, rest.len())?;
    out.push_str(rest);
    Ok(Value::String(out))
}

fn build_request_access(args: &Value) -> Result<DaemonRequest, String> {
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "invalid_args: reason is required to explain why access is needed".to_string()
        })?
        .to_string();
    let net = opt_bool(args, "net")?.unwrap_or(false);
    let mut mounts = Vec::new();
    if let Some(raw_mounts) = args.get("mounts")
        && !raw_mounts.is_null()
    {
        let arr = raw_mounts.as_array().ok_or_else(|| {
            "invalid_args: mounts must be an array of {source, mode, target?}".to_string()
        })?;
        if arr.len() > 8 {
            return Err("invalid_args: at most 8 mounts may be requested at once".into());
        }
        for (idx, item) in arr.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                format!("invalid_args: mounts[{idx}] must be an object with source and mode")
            })?;
            for k in obj.keys() {
                if !matches!(k.as_str(), "source" | "path" | "mode" | "target") {
                    return Err(format!(
                        "invalid_args: unknown key '{k}' in mounts[{idx}] (expected source, mode, target)"
                    ));
                }
            }
            let raw_src = match opt_str(item, "source")? {
                Some(s) => Some(s),
                None => opt_str(item, "path")?,
            }
            .ok_or_else(|| format!("invalid_args: mounts[{idx}].source is required"))?;
            let mode_str = opt_str(item, "mode")?.unwrap_or("cow");
            let mode: MountMode = mode_str
                .parse()
                .map_err(|e: unbox_core::Error| format!("invalid_args: mounts[{idx}]: {e}"))?;
            let src_path = expand_tilde(raw_src)
                .map_err(|e| format!("invalid_args: mounts[{idx}].source: {e}"))?;
            let mut spec = MountSpec::new(src_path, mode)
                .map_err(|e| format!("invalid_args: mounts[{idx}]: {e}"))?
                .with_guards(true);
            if let Some(raw_target) = opt_str(item, "target")? {
                let target_path = expand_tilde(raw_target)
                    .map_err(|e| format!("invalid_args: mounts[{idx}].target: {e}"))?;
                spec = spec
                    .with_target(target_path)
                    .map_err(|e| format!("invalid_args: mounts[{idx}].target: {e}"))?;
            }
            mounts.push(spec);
        }
    }
    if !net && mounts.is_empty() {
        return Err(
            "invalid_args: request_access requires net=true and/or at least one mount".into(),
        );
    }
    Ok(DaemonRequest::RequestAccess {
        reason,
        net,
        mounts,
    })
}

fn parse_session_dimensions(
    args: &Value,
    default: Option<Resolution>,
) -> Result<(u32, u32), String> {
    let from_res = match args.get("res") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let r: Resolution = s.parse().map_err(|e: unbox_core::Error| e.to_string())?;
            Some((r.width, r.height))
        }
        Some(_) => {
            return Err("invalid_args: res must be a 'WIDTHxHEIGHT' string".into());
        }
    };
    let explicit_w = opt_u32(args, "width")?;
    let explicit_h = opt_u32(args, "height")?;
    let fallback = from_res.or_else(|| default.map(|r| (r.width, r.height)));
    let width = match (explicit_w, fallback) {
        (Some(w), _) => w,
        (None, Some((w, _))) => w,
        (None, None) => return Err("invalid_args: width (or res) is required".into()),
    };
    let height = match (explicit_h, fallback) {
        (Some(h), _) => h,
        (None, Some((_, h))) => h,
        (None, None) => return Err("invalid_args: height (or res) is required".into()),
    };
    Ok((width, height))
}

fn normalize_batch_step_args(idx: usize, raw: Option<&Value>) -> Result<Value, String> {
    match raw {
        None | Some(Value::Null) => Ok(json!({})),
        Some(v @ Value::Object(_)) => Ok(v.clone()),
        Some(Value::String(s)) => {
            if let Ok(parsed @ Value::Object(_)) = serde_json::from_str::<Value>(s.trim()) {
                Ok(parsed)
            } else {
                Err(format!(
                    "invalid_args: step[{idx}].args must be a JSON object, got string"
                ))
            }
        }
        Some(other) => {
            let kind = match other {
                Value::Array(_) => "array",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                _ => "non-object",
            };
            Err(format!(
                "invalid_args: step[{idx}].args must be a JSON object, got {kind}"
            ))
        }
    }
}

fn parse_pace(val: Option<&Value>) -> Result<InputPace, String> {
    match val {
        None | Some(Value::Null) => Ok(InputPace::Compat),
        Some(v) => match v.as_str() {
            Some("compat") => Ok(InputPace::Compat),
            Some("fast") => Ok(InputPace::Fast),
            Some("slow") => Ok(InputPace::Slow),
            _ => Err("invalid_args: pace must be 'compat', 'fast', or 'slow'".into()),
        },
    }
}

fn parse_after(val: Option<&Value>) -> Result<AfterAction, String> {
    match val {
        None | Some(Value::Null) => Ok(AfterAction::None),
        Some(v) => match v.as_str() {
            Some("none") => Ok(AfterAction::None),
            Some("changed_crop") => Ok(AfterAction::ChangedCrop),
            Some("region_crop") => Ok(AfterAction::RegionCrop),
            Some("full") => Ok(AfterAction::Full),
            Some("thumbnail") => Ok(AfterAction::Thumbnail),
            _ => Err(
                "invalid_args: after must be 'none', 'changed_crop', 'region_crop', 'full', or 'thumbnail'".into(),
            ),
        },
    }
}

fn parse_window_selector(val: Option<&Value>) -> Result<(Option<u64>, Option<String>), String> {
    match val {
        None | Some(Value::Null) => Ok((None, None)),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|id| (Some(id), None))
            .ok_or_else(|| "invalid_args: window id must be a non-negative integer".to_string()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok((None, None))
            } else if let Ok(id) = trimmed.parse::<u64>() {
                Ok((Some(id), None))
            } else {
                Ok((None, Some(trimmed.to_string())))
            }
        }
        Some(_) => Err(
            "invalid_args: window must be a non-negative integer id or title/app_id string".into(),
        ),
    }
}

fn parse_region(val: Option<&Value>) -> Result<Option<Rect>, String> {
    let Some(v) = val else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
    let arr = v
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| "invalid_args: region must be [x, y, width, height]".to_string())?;
    let x = value_to_i32(&arr[0]).ok_or_else(|| "invalid_args: invalid region x".to_string())?;
    let y = value_to_i32(&arr[1]).ok_or_else(|| "invalid_args: invalid region y".to_string())?;
    let width =
        value_to_u32(&arr[2]).ok_or_else(|| "invalid_args: invalid region width".to_string())?;
    let height =
        value_to_u32(&arr[3]).ok_or_else(|| "invalid_args: invalid region height".to_string())?;
    Ok(Some(Rect {
        x,
        y,
        width,
        height,
    }))
}

fn parse_mark(val: Option<&Value>) -> Result<Option<MarkSpec>, String> {
    let Some(v) = val else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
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
    let x = value_to_i32(&arr[0]).ok_or_else(|| "invalid_args: invalid mark x".to_string())?;
    let y = value_to_i32(&arr[1]).ok_or_else(|| "invalid_args: invalid mark y".to_string())?;
    Ok(Some(MarkSpec::Point([x, y])))
}

fn parse_points(val: Option<&Value>) -> Result<Vec<[i32; 2]>, String> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let arr = v
        .as_array()
        .ok_or_else(|| "invalid_args: points must be an array of [x, y] pairs".to_string())?;
    if arr.is_empty() || arr.len() > 200 {
        return Err("invalid_args: points must contain between 1 and 200 [x, y] pairs".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let pt = item
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| "invalid_args: each point must be [x, y]".to_string())?;
        let x = value_to_i32(&pt[0]).ok_or_else(|| "invalid_args: invalid point x".to_string())?;
        let y = value_to_i32(&pt[1]).ok_or_else(|| "invalid_args: invalid point y".to_string())?;
        out.push([x, y]);
    }
    Ok(out)
}

fn parse_sample_points(val: Option<&Value>) -> Result<Vec<[i32; 2]>, String> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let arr = v
        .as_array()
        .ok_or_else(|| "invalid_args: sample must be an array of [x, y] points".to_string())?;
    if arr.len() > 256 {
        return Err("invalid_args: sample supports at most 256 points".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let pt = item
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| "invalid_args: each sample point must be [x, y]".to_string())?;
        let x = value_to_i32(&pt[0]).ok_or_else(|| "invalid_args: invalid sample x".to_string())?;
        let y = value_to_i32(&pt[1]).ok_or_else(|| "invalid_args: invalid sample y".to_string())?;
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

fn value_to_i32(v: &Value) -> Option<i32> {
    if let Some(i) = v.as_i64() {
        return i32::try_from(i).ok();
    }
    if let Some(u) = v.as_u64() {
        return i32::try_from(u).ok();
    }
    if let Some(f) = v.as_f64() {
        if !f.is_finite() {
            return None;
        }
        let rounded = f.round();
        if rounded >= i32::MIN as f64 && rounded <= i32::MAX as f64 {
            return Some(rounded as i32);
        }
    }
    None
}

fn value_to_u32(v: &Value) -> Option<u32> {
    if let Some(u) = v.as_u64() {
        return u32::try_from(u).ok();
    }
    if let Some(i) = v.as_i64() {
        return u32::try_from(i).ok();
    }
    if let Some(f) = v.as_f64() {
        if !f.is_finite() || f < 0.0 {
            return None;
        }
        let rounded = f.round();
        if rounded <= u32::MAX as f64 {
            return Some(rounded as u32);
        }
    }
    None
}

fn parse_focus_click(val: Option<&Value>) -> Result<u32, String> {
    match val {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Bool(false)) => Ok(0),
        Some(Value::Bool(true)) => Ok(1),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=3).contains(&n) => Ok(n as u32),
            _ => Err(
                "invalid_args: focus_click must be a boolean or an integer between 1 and 3".into(),
            ),
        },
    }
}

fn has_non_null(args: &Value, key: &str) -> bool {
    args.get(key).is_some_and(|v| !v.is_null())
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("invalid_args: {key} must be a string")),
    }
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("invalid_args: {key} must be a boolean")),
    }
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

fn opt_u32_range(args: &Value, key: &str, min: u32, max: u32) -> Result<Option<u32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "invalid_args: {key} must be an integer between {min} and {max}"
            )),
        },
    }
}

fn opt_i32(args: &Value, key: &str) -> Result<Option<i32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => value_to_i32(v)
            .map(Some)
            .ok_or_else(|| format!("invalid_args: {key} must be an integer")),
    }
}

fn opt_i32_range(args: &Value, key: &str, min: i32, max: i32) -> Result<Option<i32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match value_to_i32(v) {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "invalid_args: {key} must be an integer between {min} and {max}"
            )),
        },
    }
}

fn opt_u64_range(args: &Value, key: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "invalid_args: {key} must be an integer between {min} and {max}"
            )),
        },
    }
}

fn opt_f32_range(args: &Value, key: &str, min: f32, max: f32) -> Result<Option<f32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() && (min as f64..=max as f64).contains(&n) => {
                Ok(Some(n as f32))
            }
            _ => Err(format!(
                "invalid_args: {key} must be a number between {min} and {max}"
            )),
        },
    }
}

fn opt_f64_range(args: &Value, key: &str, min: f64, max: f64) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() && (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "invalid_args: {key} must be a number between {min} and {max}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_numeric_range_rejects_out_of_bounds_values() {
        assert!(build_screenshot_request(&json!({"quality": 300})).is_err());
        assert!(build_screenshot_request(&json!({"quality": 0})).is_err());
        assert!(build_screenshot_request(&json!({"scale": 9.0})).is_err());
        assert!(build_click_request(&json!({"button": 99})).is_err());
        assert!(build_click_request(&json!({"count": 10})).is_err());
        assert!(build_click_request(&json!({"hover_ms": 999})).is_err());
        assert!(build_type_request(&json!({"delay_ms": 0})).is_err());
        assert!(build_click_request(&json!({"button": 1, "hover_ms": 0, "pace": "fast"})).is_ok());
    }

    #[test]
    fn batch_repeat_and_vars_expand_with_native_types() {
        let raw = vec![json!({
            "repeat": [
                {"x": 100, "y": 200, "name": "alpha"},
                {"x": 300, "y": 400, "name": "beta"}
            ],
            "steps": [
                {
                    "label": "click-${name}-${index}",
                    "tool": "click",
                    "args": {"x": "${x}", "y": "${y}", "pace": "${pace}"}
                }
            ]
        })];
        let mut vars = BTreeMap::new();
        vars.insert("pace".to_string(), json!("fast"));
        let mut expanded = Vec::new();
        let mut budget = MAX_BATCH_EXPANDED_BYTES;
        expand_batch_steps(&raw, &vars, 0, &mut expanded, &mut budget).unwrap();
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0]["label"], json!("click-alpha-0"));
        assert_eq!(expanded[0]["args"]["x"], json!(100));
        assert_eq!(expanded[0]["args"]["y"], json!(200));
        assert_eq!(expanded[0]["args"]["pace"], json!("fast"));
        assert_eq!(expanded[1]["label"], json!("click-beta-1"));
        assert_eq!(expanded[1]["args"]["x"], json!(300));
    }

    #[test]
    fn screenshot_infers_png_from_save_name_when_format_omitted() {
        let format_of = |args: Value| match build_screenshot_request(&args).unwrap() {
            DaemonRequest::Screenshot { format, .. } => format,
            other => panic!("expected Screenshot request, got {other:?}"),
        };

        assert_eq!(
            format_of(json!({"save_name": "duck.png"})),
            ImageFormat::Png
        );
        assert_eq!(
            format_of(json!({"save_name": "DUCK.PNG"})),
            ImageFormat::Png
        );
        assert_eq!(
            format_of(json!({"save_name": "duck.png", "format": "jpeg"})),
            ImageFormat::Jpeg
        );
        assert_eq!(
            format_of(json!({"save_name": "duck.jpg"})),
            ImageFormat::Jpeg
        );
    }

    #[test]
    fn parses_session_res_batch_args_and_type_pointer_target() {
        let def = Resolution::new(800, 600).unwrap();
        assert_eq!(
            parse_session_dimensions(&json!({"res": "1280x720"}), Some(def)).unwrap(),
            (1280, 720)
        );
        assert_eq!(
            parse_session_dimensions(&json!({"res": "1280x720", "width": 1024}), Some(def))
                .unwrap(),
            (1024, 720)
        );
        assert!(parse_session_dimensions(&json!({}), None).is_err());

        // Stringified JSON object args are auto-parsed; invalid non-objects give a clear error.
        let parsed = normalize_batch_step_args(2, Some(&json!("{\"text\": \"hi\"}"))).unwrap();
        assert_eq!(parsed["text"], json!("hi"));
        let bad = normalize_batch_step_args(2, Some(&json!("not-json"))).unwrap_err();
        assert!(bad.contains("step[2].args must be a JSON object"));
        let bad_arr = normalize_batch_step_args(1, Some(&json!([1, 2]))).unwrap_err();
        assert!(bad_arr.contains("step[1].args must be a JSON object, got array"));

        // type x/y requires both coordinates and threads grid cleanly.
        assert!(build_type_request(&json!({"key": "a", "x": 100})).is_err());
        match build_type_request(&json!({"key": "KP_Decimal", "x": 120, "y": 240, "grid": 50}))
            .unwrap()
        {
            DaemonRequest::Keyboard { x, y, grid, .. } => {
                assert_eq!((x, y, grid), (Some(120), Some(240), 50));
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }
    }

    #[test]
    fn request_access_validates_reason_mounts_and_enforces_guards() {
        // Missing reason or empty capabilities rejected
        assert!(build_request_access(&json!({"net": true})).is_err());
        assert!(build_request_access(&json!({"reason": "just because"})).is_err());
        assert!(
            build_request_access(&json!({
                "reason": "bad path",
                "mounts": [{"source": "/", "mode": "ro"}]
            }))
            .is_err()
        );

        // Valid request parses cleanly and always forces guards=true
        match build_request_access(&json!({
            "reason": "Need browser profile and internet",
            "net": true,
            "mounts": [{"source": "/tmp/profile", "mode": "rw"}]
        }))
        .unwrap()
        {
            DaemonRequest::RequestAccess {
                reason,
                net,
                mounts,
            } => {
                assert_eq!(reason, "Need browser profile and internet");
                assert!(net);
                assert_eq!(mounts.len(), 1);
                assert_eq!(mounts[0].mode, MountMode::Rw);
                assert!(mounts[0].guards);
            }
            other => panic!("expected RequestAccess, got {other:?}"),
        }
    }

    #[test]
    fn click_relative_move_validation_and_parsing() {
        match build_click_request(&json!({
            "action": "move",
            "dx": 50,
            "dy": -25,
            "steps": 5,
            "duration_ms": 100
        }))
        .unwrap()
        {
            DaemonRequest::Pointer {
                action,
                x,
                y,
                dx,
                dy,
                steps,
                duration_ms,
                ..
            } => {
                assert_eq!(action, PointerOp::Move);
                assert_eq!((x, y), (None, None));
                assert_eq!((dx, dy), (Some(50), Some(-25)));
                assert_eq!(steps, Some(5));
                assert_eq!(duration_ms, Some(100));
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }

        // Single-axis relative move is allowed.
        match build_click_request(&json!({"action": "move", "dx": -12})).unwrap() {
            DaemonRequest::Pointer { dx, dy, steps, .. } => {
                assert_eq!(dx, Some(-12));
                assert_eq!(dy, None);
                assert_eq!(steps, None);
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }

        // Relative move+click in one call is also supported.
        match build_click_request(&json!({
            "action": "click",
            "dx": 30,
            "dy": -15,
            "pace": "slow",
            "wait_ms": 500
        }))
        .unwrap()
        {
            DaemonRequest::Pointer {
                action,
                dx,
                dy,
                pace,
                wait_ms,
                ..
            } => {
                assert_eq!(action, PointerOp::Click);
                assert_eq!((dx, dy), (Some(30), Some(-15)));
                assert_eq!(pace, InputPace::Slow);
                assert_eq!(wait_ms, 500);
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }

        // Relative drag and button down/up are supported.
        match build_click_request(&json!({
            "action": "drag",
            "dx": 40,
            "dy": -20,
            "steps": 8,
            "duration_ms": 160
        }))
        .unwrap()
        {
            DaemonRequest::Pointer {
                action,
                dx,
                dy,
                steps,
                duration_ms,
                ..
            } => {
                assert_eq!(action, PointerOp::Drag);
                assert_eq!((dx, dy), (Some(40), Some(-20)));
                assert_eq!(steps, Some(8));
                assert_eq!(duration_ms, Some(160));
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }
        match build_click_request(&json!({"action": "down", "button": 3})).unwrap() {
            DaemonRequest::Pointer { action, button, .. } => {
                assert_eq!(action, PointerOp::Down);
                assert_eq!(button, 3);
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }
        match build_click_request(&json!({"action": "up", "button": 3})).unwrap() {
            DaemonRequest::Pointer { action, button, .. } => {
                assert_eq!(action, PointerOp::Up);
                assert_eq!(button, 3);
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }

        // Reject mixing relative drag with absolute to_x/to_y, and reject dx/dy on scroll.
        assert!(
            build_click_request(&json!({"action": "drag", "dy": 10, "to_x": 20, "to_y": 20}))
                .unwrap_err()
                .contains("not both")
        );
        assert!(
            build_click_request(&json!({"action": "scroll", "dx": 10, "direction": "down"}))
                .unwrap_err()
                .contains("not supported with action='scroll'")
        );

        // Key hold_ms and text_file parsing & validation.
        match build_type_request(&json!({"action": "key", "key": "w", "hold_ms": 2500})).unwrap() {
            DaemonRequest::Keyboard {
                action,
                key,
                hold_ms,
                ..
            } => {
                assert_eq!(action, KeyOp::Tap);
                assert_eq!(key.as_deref(), Some("w"));
                assert_eq!(hold_ms, Some(2500));
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }
        assert!(
            build_type_request(&json!({"action": "type", "text": "abc", "hold_ms": 500})).is_err()
        );
        match build_type_request(&json!({"action": "type", "text_file": "/tmp/secret.txt"}))
            .unwrap()
        {
            DaemonRequest::Keyboard {
                action,
                text,
                text_file,
                ..
            } => {
                assert_eq!(action, KeyOp::Type);
                assert_eq!(text, None);
                assert_eq!(text_file.as_deref(), Some("/tmp/secret.txt"));
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }
        assert!(
            build_type_request(&json!({"action": "type", "text": "a", "text_file": "/tmp/b"}))
                .unwrap_err()
                .contains("not both")
        );

        // Reject mixing absolute x/y and relative dx/dy.
        assert!(
            build_click_request(&json!({"action": "move", "x": 100, "dx": 10}))
                .unwrap_err()
                .contains("not both")
        );

        // Reject steps without dx/dy.
        assert!(
            build_click_request(&json!({"action": "move", "x": 100, "y": 100, "steps": 4}))
                .unwrap_err()
                .contains("steps requires relative dx or dy")
        );

        // Reject out-of-range dx/dy, steps, and wait_ms.
        assert!(build_click_request(&json!({"action": "move", "dx": 20_000})).is_err());
        assert!(build_click_request(&json!({"action": "move", "dy": -20_000})).is_err());
        assert!(build_click_request(&json!({"action": "move", "dx": 10, "steps": 0})).is_err());
        assert!(build_click_request(&json!({"action": "move", "dx": 10, "steps": 201})).is_err());
        assert!(build_click_request(&json!({"wait_ms": 20_000})).is_err());

        // Type pace defaults: compat key tap holds 20ms, slow holds 100ms, fast holds 1ms.
        match build_type_request(&json!({"action": "key", "key": "F4"})).unwrap() {
            DaemonRequest::Keyboard { delay_ms, pace, .. } => {
                assert_eq!(pace, InputPace::Compat);
                assert_eq!(delay_ms, 20);
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }
        match build_type_request(
            &json!({"action": "key", "key": "F4", "pace": "slow", "wait_ms": 300}),
        )
        .unwrap()
        {
            DaemonRequest::Keyboard {
                delay_ms,
                pace,
                wait_ms,
                ..
            } => {
                assert_eq!(pace, InputPace::Slow);
                assert_eq!(delay_ms, 100);
                assert_eq!(wait_ms, 300);
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }

        // Wait supports after, crop_pad, and grid.
        match build_wait_request(
            &json!({"kind": "time", "ms": 250, "after": "thumbnail", "grid": 100, "crop_pad": 32}),
        )
        .unwrap()
        {
            DaemonRequest::Wait {
                after,
                grid,
                crop_pad,
                min_change_pct,
                ..
            } => {
                assert_eq!(after, AfterAction::Thumbnail);
                assert_eq!(grid, 100);
                assert_eq!(crop_pad, 32);
                assert_eq!(min_change_pct, None);
            }
            other => panic!("expected Wait request, got {other:?}"),
        }

        // after='region_crop' parses when region is present and fails fast when missing.
        match build_click_request(&json!({
            "action": "click",
            "region": [10, 20, 100, 50],
            "after": "region_crop"
        }))
        .unwrap()
        {
            DaemonRequest::Pointer { after, region, .. } => {
                assert_eq!(after, AfterAction::RegionCrop);
                assert!(region.is_some());
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }
        assert!(build_click_request(&json!({"after": "region_crop"})).is_err());
        assert!(build_type_request(&json!({"text": "hi", "after": "region_crop"})).is_err());
        assert!(build_wait_request(&json!({"kind": "time", "after": "region_crop"})).is_err());
        match build_type_request(&json!({
            "text": "hi",
            "region": [0, 0, 80, 40],
            "after": "region_crop"
        }))
        .unwrap()
        {
            DaemonRequest::Keyboard { after, region, .. } => {
                assert_eq!(after, AfterAction::RegionCrop);
                assert!(region.is_some());
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }

        // Coordinate-less click parses cleanly (clicks in place when pointer is locked).
        match build_click_request(&json!({"action": "click"})).unwrap() {
            DaemonRequest::Pointer {
                action,
                x,
                y,
                dx,
                dy,
                ..
            } => {
                assert_eq!(action, PointerOp::Click);
                assert_eq!((x, y, dx, dy), (None, None, None, None));
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }

        // drag_path and drag+points parsing & validation.
        match build_click_request(&json!({
            "action": "drag_path",
            "points": [[10, 20], [50, 60], [90, 40]],
            "duration_ms": 3000
        }))
        .unwrap()
        {
            DaemonRequest::Pointer {
                action,
                points,
                duration_ms,
                ..
            } => {
                assert_eq!(action, PointerOp::DragPath);
                assert_eq!(points, vec![[10, 20], [50, 60], [90, 40]]);
                assert_eq!(duration_ms, Some(3000));
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }
        match build_click_request(&json!({
            "action": "drag",
            "points": [[10, 20], [50, 60]]
        }))
        .unwrap()
        {
            DaemonRequest::Pointer { action, points, .. } => {
                assert_eq!(action, PointerOp::DragPath);
                assert_eq!(points, vec![[10, 20], [50, 60]]);
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }
        assert!(build_click_request(&json!({"action": "drag_path"})).is_err());
        assert!(build_click_request(&json!({"action": "drag_path", "points": []})).is_err());
        match build_click_request(&json!({"action": "drag_path", "points": [[10, 20]]})).unwrap() {
            DaemonRequest::Pointer { action, points, .. } => {
                assert_eq!(action, PointerOp::DragPath);
                assert_eq!(points, vec![[10, 20]]);
            }
            other => panic!("expected 1-point DragPath, got {other:?}"),
        }
        let too_many: Vec<Value> = (0..201).map(|i| json!([i, i])).collect();
        assert!(build_click_request(&json!({"action": "drag_path", "points": too_many})).is_err());
        assert!(
            build_click_request(&json!({
                "action": "drag_path",
                "points": [[10, 20], [30, 40]],
                "x": 10
            }))
            .is_err()
        );
        assert!(
            build_click_request(&json!({
                "action": "click",
                "points": [[10, 20], [30, 40]]
            }))
            .is_err()
        );

        // Wait min_change_pct, max_change_pct, since_last_shot, wait_ms, and extended limits.
        match build_wait_request(&json!({
            "kind": "change",
            "min_change_pct": 12.5,
            "since_last_shot": true,
            "wait_ms": 400,
            "timeout_ms": 300_000,
            "region": [0, 0, 200, 100],
            "after": "region_crop"
        }))
        .unwrap()
        {
            DaemonRequest::Wait {
                kind,
                min_change_pct,
                max_change_pct,
                since_last_shot,
                wait_ms,
                timeout_ms,
                after,
                ..
            } => {
                assert_eq!(kind, WaitKind::Change);
                assert_eq!(min_change_pct, Some(12.5));
                assert_eq!(max_change_pct, None);
                assert_eq!(since_last_shot, Some(true));
                assert_eq!(wait_ms, 400);
                assert_eq!(timeout_ms, 300_000);
                assert_eq!(after, AfterAction::RegionCrop);
            }
            other => panic!("expected Wait request, got {other:?}"),
        }
        match build_wait_request(&json!({
            "kind": "stable",
            "max_change_pct": 1.5,
            "quiet_ms": 400,
            "wait_ms": 200
        }))
        .unwrap()
        {
            DaemonRequest::Wait {
                kind,
                max_change_pct,
                wait_ms,
                ..
            } => {
                assert_eq!(kind, WaitKind::Stable);
                assert_eq!(max_change_pct, Some(1.5));
                assert_eq!(wait_ms, 200);
            }
            other => panic!("expected Wait request, got {other:?}"),
        }
        assert!(build_wait_request(&json!({"kind": "time", "ms": 180_000})).is_ok());
        assert!(build_wait_request(&json!({"kind": "time", "ms": 180_001})).is_err());
        assert!(build_wait_request(&json!({"kind": "change", "timeout_ms": 300_001})).is_err());
        assert!(build_wait_request(&json!({"kind": "change", "wait_ms": 15_001})).is_err());
        assert!(build_wait_request(&json!({"kind": "time", "min_change_pct": 10.0})).is_err());
        assert!(build_wait_request(&json!({"kind": "time", "max_change_pct": 2.0})).is_err());
        assert!(build_wait_request(&json!({"kind": "change", "max_change_pct": 2.0})).is_err());
        assert!(build_wait_request(&json!({"kind": "stable", "max_change_pct": -1.0})).is_err());
        assert!(build_wait_request(&json!({"kind": "stable", "max_change_pct": 101.0})).is_err());
        assert!(build_wait_request(&json!({"kind": "time", "since_last_shot": true})).is_err());
        assert!(build_wait_request(&json!({"kind": "stable", "since_last_shot": true})).is_err());
        assert!(build_wait_request(&json!({"kind": "change", "since_last_shot": "yes"})).is_err());
        assert!(build_wait_request(&json!({"kind": "change", "min_change_pct": -1.0})).is_err());
        assert!(build_wait_request(&json!({"kind": "change", "min_change_pct": 101.0})).is_err());

        // Exec defaults for background GUI launches: 10s wait, auto-maximize, optional after+grid.
        match build_exec_request(&json!({
            "command": "demo-app",
            "background": true,
            "after": "thumbnail",
            "grid": 100
        }))
        .unwrap()
        {
            DaemonRequest::Exec {
                background,
                wait_window_ms,
                maximize,
                after,
                grid,
                ..
            } => {
                assert!(background);
                assert_eq!(wait_window_ms, 10_000);
                assert!(maximize);
                assert_eq!(after, AfterAction::Thumbnail);
                assert_eq!(grid, 100);
            }
            other => panic!("expected Exec request, got {other:?}"),
        }
        assert!(build_exec_request(&json!({"command": "demo", "after": "region_crop"})).is_err());
    }

    #[test]
    fn batch_rejects_misplaced_top_level_keys_on_regular_and_repeat_steps() {
        let vars = BTreeMap::new();

        // Misplaced tool parameters directly on a regular step.
        let mut out = Vec::new();
        let mut budget = MAX_BATCH_EXPANDED_BYTES;
        let err = expand_batch_steps(
            &[json!({"tool": "click", "action": "click", "x": 100, "y": 200})],
            &vars,
            0,
            &mut out,
            &mut budget,
        )
        .unwrap_err();
        assert!(err.starts_with("invalid_args:"), "got: {err}");
        assert!(err.contains("step 0"), "got: {err}");
        assert!(err.contains("action") && err.contains("x") && err.contains("y"));
        assert!(err.contains("\"args\": {...}"), "got: {err}");

        // Misplaced key on second step names step 1.
        let err_idx1 = expand_batch_steps(
            &[
                json!({"tool": "wait", "args": {"kind": "time", "ms": 10}}),
                json!({"tool": "exec", "command": "echo hi"}),
            ],
            &vars,
            0,
            &mut out,
            &mut budget,
        )
        .unwrap_err();
        assert!(err_idx1.contains("step 1") && err_idx1.contains("command"));

        // Misplaced `steps` without `repeat` on a regular step.
        let err_steps = expand_batch_steps(
            &[json!({"tool": "wait", "steps": []})],
            &vars,
            0,
            &mut out,
            &mut budget,
        )
        .unwrap_err();
        assert!(err_steps.contains("step 0") && err_steps.contains("steps"));

        // Misplaced keys on a repeat step object itself.
        let err_repeat_top = expand_batch_steps(
            &[json!({
                "repeat": 2,
                "x": 10,
                "tool": "click",
                "steps": [{"tool": "wait", "args": {"kind": "time", "ms": 5}}]
            })],
            &vars,
            0,
            &mut out,
            &mut budget,
        )
        .unwrap_err();
        assert!(err_repeat_top.starts_with("invalid_args:"));
        assert!(err_repeat_top.contains("step 0"));
        assert!(err_repeat_top.contains("tool") && err_repeat_top.contains("x"));
        assert!(err_repeat_top.contains("\"args\": {...}"));

        // Misplaced key inside nested steps of a repeat block (including repeat: 0).
        for repeat_val in [json!(2), json!(0), json!([])] {
            let err_nested = expand_batch_steps(
                &[json!({
                    "repeat": repeat_val,
                    "steps": [{"tool": "type", "text": "hello"}]
                })],
                &vars,
                0,
                &mut out,
                &mut budget,
            )
            .unwrap_err();
            assert!(err_nested.starts_with("invalid_args:"));
            assert!(err_nested.contains("text"));
            assert!(err_nested.contains("\"args\": {...}"));
        }

        // Valid labeled repeat block passes cleanly.
        out.clear();
        expand_batch_steps(
            &[json!({
                "label": "loop",
                "repeat": 2,
                "steps": [{"label": "w", "tool": "wait", "args": {"kind": "time", "ms": 5}}]
            })],
            &vars,
            0,
            &mut out,
            &mut budget,
        )
        .unwrap();
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn rejects_unknown_argument_keys_and_hints_from_x_y_on_click() {
        let from_err = build_click_request(&json!({
            "action": "drag",
            "from_x": 10,
            "from_y": 20,
            "to_x": 100,
            "to_y": 100
        }))
        .unwrap_err();
        assert!(from_err.starts_with("invalid_args:"), "got: {from_err}");
        assert!(from_err.contains("from_x/from_y") && from_err.contains("x/y"));

        for err in [
            build_click_request(&json!({"x": 10, "bogus": true})).unwrap_err(),
            build_type_request(&json!({"text": "hi", "typo_key": 1})).unwrap_err(),
            build_screenshot_request(&json!({"grid": 50, "crop": [0, 0, 10, 10]})).unwrap_err(),
            build_wait_request(&json!({"kind": "time", "delay": 100})).unwrap_err(),
            build_windows_request(&json!({"action": "list", "title": "foo"})).unwrap_err(),
            build_exec_request(&json!({"command": "true", "cmd": "true"})).unwrap_err(),
            build_clipboard_request(&json!({"action": "read", "value": "x"}), None).unwrap_err(),
            build_assert_request(&json!({"kind": "window_exists", "extra": 1})).unwrap_err(),
        ] {
            assert!(err.starts_with("invalid_args:"), "got: {err}");
            assert!(err.contains("unknown argument key"), "got: {err}");
        }

        // Session, files, and batch top-level unknown keys also fail fast before touching any session.
        let sessions = SessionManager::new(std::path::PathBuf::from("/tmp/unbox-test-keys"));
        let policy = SandboxPolicy::default();
        let ctx = Context {
            sessions: &sessions,
            default_resolution: Resolution::DEFAULT,
            default_policy: &policy,
        };
        for (tool, args) in [
            ("session", json!({"action": "status", "unknown_opt": 1})),
            ("files", json!({"action": "list", "path": "/etc/passwd"})),
            ("batch", json!({"steps": [], "parallel": true})),
        ] {
            let err = dispatch(&ctx, tool, &args).unwrap_err().message;
            assert!(err.starts_with("invalid_args:"), "{tool} got: {err}");
            assert!(err.contains("unknown argument key"), "{tool} got: {err}");
        }
    }

    #[test]
    fn accepts_and_rounds_finite_float_coordinates_and_rejects_invalid() {
        match build_click_request(&json!({
            "action": "drag",
            "x": 100.0,
            "y": 100.5,
            "to_x": 250.4,
            "to_y": 300.6,
            "region": [10.4, 20.6, 100.5, 50.2],
            "min_change_pct": 2.5
        }))
        .unwrap()
        {
            DaemonRequest::Pointer {
                x,
                y,
                to_x,
                to_y,
                region,
                min_change_pct,
                ..
            } => {
                assert_eq!(
                    (x, y, to_x, to_y),
                    (Some(100), Some(101), Some(250), Some(301))
                );
                assert_eq!(
                    region,
                    Some(Rect {
                        x: 10,
                        y: 21,
                        width: 101,
                        height: 50
                    })
                );
                assert_eq!(min_change_pct, Some(2.5));
            }
            other => panic!("expected Pointer request, got {other:?}"),
        }

        match build_click_request(&json!({
            "action": "drag_path",
            "points": [[12.4, 18.6], [44.5, 99.1]]
        }))
        .unwrap()
        {
            DaemonRequest::Pointer { points, .. } => {
                assert_eq!(points, vec![[12, 19], [45, 99]]);
            }
            other => panic!("expected DragPath request, got {other:?}"),
        }

        match build_screenshot_request(&json!({
            "mark": [55.5, 77.2],
            "sample": [[1.4, 2.6], [10.0, 20.5]],
            "region": [0.0, 5.5, 200.4, 100.6]
        }))
        .unwrap()
        {
            DaemonRequest::Screenshot {
                mark,
                sample,
                region,
                ..
            } => {
                assert_eq!(mark, Some(MarkSpec::Point([56, 77])));
                assert_eq!(sample, vec![[1, 3], [10, 21]]);
                assert_eq!(
                    region,
                    Some(Rect {
                        x: 0,
                        y: 6,
                        width: 200,
                        height: 101
                    })
                );
            }
            other => panic!("expected Screenshot request, got {other:?}"),
        }

        // Strings, out-of-range floats, and negative region sizes are rejected.
        assert!(build_click_request(&json!({"x": "100"})).is_err());
        assert!(build_click_request(&json!({"x": 1e20})).is_err());
        assert!(build_screenshot_request(&json!({"region": [0, 0, -5.0, 10]})).is_err());
        assert!(build_screenshot_request(&json!({"mark": ["10", 20]})).is_err());
    }

    #[test]
    fn type_form_fill_and_min_change_pct_and_sample_cap_256() {
        match build_type_request(&json!({
            "text": "hello",
            "x": 100.5,
            "y": 200.2,
            "focus_click": true,
            "clear": true,
            "submit": true,
            "min_change_pct": 1.25
        }))
        .unwrap()
        {
            DaemonRequest::Keyboard {
                x,
                y,
                focus_click,
                clear,
                submit,
                min_change_pct,
                ..
            } => {
                assert_eq!((x, y), (Some(101), Some(200)));
                assert_eq!(focus_click, 1);
                assert!(clear);
                assert!(submit);
                assert_eq!(min_change_pct, Some(1.25));
            }
            other => panic!("expected Keyboard request, got {other:?}"),
        }

        match build_type_request(&json!({
            "text": "world",
            "x": 50,
            "y": 60,
            "focus_click": 3
        }))
        .unwrap()
        {
            DaemonRequest::Keyboard { focus_click, .. } => assert_eq!(focus_click, 3),
            other => panic!("expected Keyboard request, got {other:?}"),
        }

        assert!(build_type_request(&json!({"text": "hi", "focus_click": true})).is_err());
        assert!(
            build_type_request(&json!({"text": "hi", "x": 10, "y": 10, "focus_click": 4})).is_err()
        );
        assert!(build_type_request(&json!({"action": "key", "key": "a", "clear": true})).is_err());
        assert!(
            build_type_request(&json!({"action": "hotkey", "combo": "ctrl+c", "submit": true}))
                .is_err()
        );
        assert!(build_click_request(&json!({"min_change_pct": 101.0})).is_err());
        assert!(build_type_request(&json!({"text": "a", "min_change_pct": -0.5})).is_err());

        // Screenshot sample cap raised to 256.
        let pts_256: Vec<Value> = (0..256).map(|i| json!([i, 0])).collect();
        assert!(build_screenshot_request(&json!({"sample": pts_256})).is_ok());
        let pts_257: Vec<Value> = (0..257).map(|i| json!([i, 0])).collect();
        let cap_err = build_screenshot_request(&json!({"sample": pts_257})).unwrap_err();
        assert!(cap_err.contains("256"), "got: {cap_err}");
    }

    #[test]
    fn batch_reports_exact_expanded_count_and_nested_batch_hint() {
        let sessions = SessionManager::new(std::path::PathBuf::from("/tmp/unbox-test-batch"));
        let policy = SandboxPolicy::default();
        let ctx = Context {
            sessions: &sessions,
            default_resolution: Resolution::DEFAULT,
            default_policy: &policy,
        };

        // 306 * 2 = 612 expanded steps reports exact count cleanly without echoing payload.
        let over_err = dispatch(
            &ctx,
            "batch",
            &json!({
                "steps": [{
                    "repeat": 306,
                    "steps": [
                        {"tool": "wait", "args": {"kind": "time", "ms": 1}},
                        {"tool": "wait", "args": {"kind": "time", "ms": 1}}
                    ]
                }]
            }),
        )
        .unwrap_err()
        .message;
        assert_eq!(
            over_err,
            "invalid_args: batch expanded to 612 steps; max is 500"
        );

        // Nested tool: "batch" includes the repeat-block hint.
        let nested_err = dispatch(
            &ctx,
            "batch",
            &json!({
                "steps": [{
                    "tool": "batch",
                    "args": {"steps": []}
                }]
            }),
        )
        .unwrap_err()
        .message;
        assert!(
            nested_err
                .contains("for loops, use a repeat block with repeat + steps and no tool/args"),
            "got: {nested_err}"
        );
    }

    #[test]
    fn nofollow_helpers_reject_symlinks_and_dangling_targets() {
        let dir =
            std::env::temp_dir().join(format!("unbox-mcp-nofollow-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let real_file = dir.join("real.txt");
        fs::write(&real_file, b"hello").unwrap();
        let sym_file = dir.join("sym.txt");
        std::os::unix::fs::symlink(&real_file, &sym_file).unwrap();
        let dangling_target = dir.join("should-not-exist.txt");
        let dangling_sym = dir.join("dangling.txt");
        std::os::unix::fs::symlink(&dangling_target, &dangling_sym).unwrap();

        // Read rejects symlink.
        let read_err = read_file_nofollow(&sym_file, 1024, "sym.txt").unwrap_err();
        assert!(read_err.contains("symlink"), "got: {read_err}");
        // Read succeeds on regular file.
        assert_eq!(
            read_file_nofollow(&real_file, 1024, "real.txt").unwrap(),
            b"hello"
        );
        // Write rejects dangling symlink even when overwrite=false or true.
        assert!(write_file_nofollow(&dangling_sym, b"bad", false).is_err());
        assert!(!dangling_target.exists());
        assert!(write_file_nofollow(&dangling_sym, b"bad", true).is_err());
        assert!(!dangling_target.exists());
        // Write rejects existing file when overwrite=false, succeeds when overwrite=true.
        assert!(
            write_file_nofollow(&real_file, b"new", false)
                .unwrap_err()
                .contains("already exists")
        );
        write_file_nofollow(&real_file, b"updated", true).unwrap();
        assert_eq!(fs::read(&real_file).unwrap(), b"updated");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_expanded_byte_budget_blocks_var_amplification() {
        let mut vars = BTreeMap::new();
        vars.insert("big".to_string(), json!("A".repeat(64 * 1024)));
        let steps = vec![json!({
            "repeat": 300,
            "steps": [{"tool": "type", "args": {"text": "${big}"}}]
        })];
        let mut out = Vec::new();
        let mut budget = MAX_BATCH_EXPANDED_BYTES;
        let err = expand_batch_steps(&steps, &vars, 0, &mut out, &mut budget).unwrap_err();
        assert!(err.contains("exceeds max"), "got: {err}");
    }

    #[test]
    fn strict_validation_catches_window_selector_hex_pairing_and_types() {
        // Invalid window selectors fail instead of defaulting to focused window.
        assert!(build_windows_request(&json!({"action": "close", "window": -1})).is_err());
        assert!(build_windows_request(&json!({"action": "close", "window": 1.5})).is_err());
        assert!(build_windows_request(&json!({"action": "close", "window": true})).is_err());
        assert!(build_windows_request(&json!({"action": "resize", "width": 0})).is_err());
        assert!(build_windows_request(&json!({"action": "resize", "height": 0})).is_err());

        // assert pixel_equals validates hex in pre-flight.
        assert!(
            build_assert_request(&json!({"kind": "pixel_equals", "x": 1, "y": 2, "hex": "nope"}))
                .is_err()
        );
        assert!(
            build_assert_request(
                &json!({"kind": "pixel_equals", "x": 1, "y": 2, "hex": "#FF00AA"})
            )
            .is_ok()
        );

        // click enforces x/y and to_x/to_y pairing.
        assert!(build_click_request(&json!({"x": 10})).is_err());
        assert!(build_click_request(&json!({"to_x": 10})).is_err());
        assert!(build_click_request(&json!({"modifiers": ["ctrl", 42]})).is_err());

        // type focus_click rejects 0, explicit null combo/key does not override implicit type.
        assert!(
            build_type_request(&json!({"text": "hi", "x": 10, "y": 10, "focus_click": 0})).is_err()
        );
        match build_type_request(&json!({"text": "hi", "combo": null, "key": null})).unwrap() {
            DaemonRequest::Keyboard { action, .. } => assert_eq!(action, KeyOp::Type),
            other => panic!("expected Keyboard Type, got {other:?}"),
        }

        // Strict bool/string checks reject wrong types.
        assert!(build_screenshot_request(&json!({"no_image": "yes"})).is_err());
        assert!(build_click_request(&json!({"check_change": 1})).is_err());
        assert!(build_type_request(&json!({"expect_change": "true"})).is_err());
        assert!(build_exec_request(&json!({"command": "true", "cwd": 123})).is_err());

        // Null optional fields accepted consistently.
        assert!(
            build_screenshot_request(&json!({"region": null, "mark": null, "sample": null}))
                .is_ok()
        );
        assert!(
            build_request_access(&json!({"reason": "net", "net": true, "mounts": null})).is_ok()
        );

        // request_access rejects unknown keys inside mounts[i].
        assert!(
            build_request_access(&json!({
                "reason": "test",
                "mounts": [{"source": "/tmp/a", "bogus": true}]
            }))
            .is_err()
        );

        // Cumulative clipboard write size check rejects combined > 10 MiB.
        let big = "a".repeat(6 * 1024 * 1024);
        assert!(
            build_clipboard_request(&json!({"action": "write", "html": big, "text": big}), None)
                .is_err()
        );
    }

    #[test]
    fn status_window_list_and_stop_do_not_block_on_op_lock() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
        use unbox_core::{SessionPaths, SessionState};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("unbox-mcp-oplock-{}-{nanos}", std::process::id()));
        let sid = "s-test-oplock-nonblock";
        let sessions = SessionManager::new(base.clone());
        let (slot_id, is_new_slot, target_base, op_lock) =
            match sessions.plan_start(None, None, true).unwrap() {
                StartPlan::Start {
                    target,
                    slot_id,
                    is_new_slot,
                    ..
                } => (slot_id, is_new_slot, target.base, target.op_lock),
                StartPlan::Attach { .. } => panic!("expected Start"),
            };
        let paths = SessionPaths::for_session(&target_base, sid);
        fs::create_dir_all(&paths.work).unwrap();

        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep dummy daemon");
        let pid = child.id();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let daemon_start: u64 = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap()
            .trim()
            .to_string();

        let state = SessionState {
            session_id: sid.to_string(),
            name: Some("test-oplock".to_string()),
            boot_id,
            daemon_pid: pid,
            daemon_start,
            resolution: Resolution::DEFAULT,
            policy: SandboxPolicy::default(),
            paths: paths.clone(),
        };
        fs::write(
            target_base.join("session.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();

        let listener = UnixListener::bind(&paths.ctl_sock).unwrap();
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let mut got_shutdown = false;
            while !got_shutdown {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line.trim().is_empty() {
                        line.clear();
                        continue;
                    }
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    line.clear();
                    let resp = match req {
                        DaemonRequest::Status => DaemonResponse::Ok {
                            data: json!({"running": true, "session_id": sid}),
                        },
                        DaemonRequest::WindowAction {
                            action: WindowOp::List,
                            ..
                        } => DaemonResponse::Ok {
                            data: json!({"windows": [], "popups": []}),
                        },
                        DaemonRequest::Shutdown => {
                            got_shutdown = true;
                            let _ = shutdown_tx.send(());
                            DaemonResponse::Ok {
                                data: json!({"ok": true, "stopping": true}),
                            }
                        }
                        other => panic!("unexpected mock daemon request: {other:?}"),
                    };
                    let mut buf = serde_json::to_vec(&resp).unwrap();
                    buf.push(b'\n');
                    let _ = stream.write_all(&buf);
                    let _ = stream.flush();
                    if got_shutdown {
                        break;
                    }
                }
            }
        });

        assert_eq!(sessions.finish_start(slot_id, is_new_slot, Some(&state)), 1);

        // Hold target.op_lock on another thread to simulate an in-flight blocking op.
        let (locked_tx, locked_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let lock_holder = std::thread::spawn(move || {
            let _guard = op_lock.lock().unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        let policy = SandboxPolicy::default();
        let ctx = Context {
            sessions: &sessions,
            default_resolution: Resolution::DEFAULT,
            default_policy: &policy,
        };

        let t0 = Instant::now();
        let status_out = handle_session(&ctx, &json!({"action": "status"})).unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "session status blocked on op_lock: {:?}",
            t0.elapsed()
        );
        assert_eq!(status_out.text["running"], json!(true));
        assert_eq!(status_out.text["session_id"], json!(sid));

        let t1 = Instant::now();
        let win_out = handle_windows(&ctx, &json!({"action": "list"})).unwrap();
        assert!(
            t1.elapsed() < Duration::from_millis(500),
            "windows list blocked on op_lock: {:?}",
            t1.elapsed()
        );
        assert_eq!(win_out.text["windows"], json!([]));

        // Terminate the dummy child as soon as the mock daemon receives Shutdown.
        let reaper = std::thread::spawn(move || {
            let _ = shutdown_rx.recv_timeout(Duration::from_secs(2));
            let _ = child.kill();
            let _ = child.wait();
        });

        let t2 = Instant::now();
        let stop_out = handle_session(&ctx, &json!({"action": "stop"})).unwrap();
        assert!(
            t2.elapsed() < Duration::from_millis(500),
            "session stop blocked on op_lock: {:?}",
            t2.elapsed()
        );
        assert_eq!(stop_out.text["stopped"], json!(true));

        let _ = release_tx.send(());
        lock_holder.join().unwrap();
        reaper.join().unwrap();
        server_thread.join().unwrap();
        let _ = fs::remove_dir_all(&base);
    }
}
