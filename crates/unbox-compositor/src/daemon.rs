//! Embedded compositor daemon loop and host-only Unix RPC server.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::json;
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use smithay::wayland::selection::data_device::request_data_device_client_selection;
use unbox_core::{
    BatchStep, DaemonRequest, DaemonResponse, Error, KeyOp, MarkSpec, PointerOp, Resolution,
    Result, SandboxPolicy, ScreenshotMeta, SessionPaths, WaitKind, WindowOp,
};
use unbox_sandbox::{ENV_SPEC, LaunchSpec};

use crate::capture;
use crate::keys;
use crate::state::{UnboxCompositor, new_client_data};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DaemonConfig {
    pub session_id: String,
    pub host_home: PathBuf,
    pub resolution: Resolution,
    pub policy: SandboxPolicy,
    pub paths: SessionPaths,
}

pub fn run(config: DaemonConfig) -> Result<()> {
    let mut display: Display<UnboxCompositor> = Display::new()
        .map_err(|err| Error::Protocol(format!("failed to create Wayland display: {err}")))?;
    let dh = display.handle();

    if config.paths.wayland_sock.exists() {
        let _ = fs::remove_file(&config.paths.wayland_sock);
    }
    let wl_listener = ListeningSocket::bind(&config.paths.wayland_sock).map_err(|err| {
        Error::Protocol(format!(
            "failed to bind Wayland socket {}: {err}",
            config.paths.wayland_sock.display()
        ))
    })?;
    let _ = fs::set_permissions(
        &config.paths.wayland_sock,
        fs::Permissions::from_mode(0o600),
    );

    if config.paths.ctl_sock.exists() {
        let _ = fs::remove_file(&config.paths.ctl_sock);
    }
    let ctl_listener = UnixListener::bind(&config.paths.ctl_sock).map_err(|source| Error::Io {
        path: config.paths.ctl_sock.clone(),
        source,
    })?;
    fs::set_permissions(&config.paths.ctl_sock, fs::Permissions::from_mode(0o600)).map_err(
        |source| Error::Io {
            path: config.paths.ctl_sock.clone(),
            source,
        },
    )?;
    ctl_listener
        .set_nonblocking(true)
        .map_err(|source| Error::Io {
            path: config.paths.ctl_sock.clone(),
            source,
        })?;

    let mut state = UnboxCompositor::new(dh, config.resolution, config.policy.gpu)?;
    let mut last_frame_tick = Instant::now();
    let mut running = true;

    while running {
        pump_wayland(&mut display, &wl_listener, &mut state, &mut last_frame_tick);
        state.reap_children();

        match ctl_listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                if handle_rpc_connection(
                    stream,
                    &ctl_listener,
                    &mut display,
                    &wl_listener,
                    &mut state,
                    &config,
                    &mut last_frame_tick,
                ) {
                    running = false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let idle_wait = if state.windows.is_empty() {
                    Duration::from_millis(250)
                } else {
                    Duration::from_millis(50)
                };
                wait_wayland_or_timeout(
                    &mut display,
                    &wl_listener,
                    Some(&ctl_listener),
                    idle_wait,
                    &last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    state.kill_all_children();
    let _ = fs::remove_file(&config.paths.ctl_sock);
    let _ = fs::remove_file(&config.paths.wayland_sock);
    Ok(())
}

fn poll_timeout(dur: Duration) -> Timespec {
    Timespec {
        tv_sec: dur.as_secs() as _,
        tv_nsec: dur.subsec_nanos() as _,
    }
}

fn wait_wayland_or_timeout(
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    ctl_listener: Option<&UnixListener>,
    max_wait: Duration,
    last_frame_tick: &Instant,
    cap_to_frame_tick: bool,
) {
    let _ = display.flush_clients();
    let wait = if cap_to_frame_tick {
        let frame_rem = Duration::from_millis(16).saturating_sub(last_frame_tick.elapsed());
        max_wait.min(frame_rem)
    } else {
        max_wait
    };
    let ts = poll_timeout(wait);
    let backend_fd = display.backend().poll_fd();
    if let Some(ctl) = ctl_listener {
        let mut fds = [
            PollFd::new(ctl, PollFlags::IN),
            PollFd::new(wl_listener, PollFlags::IN),
            PollFd::new(&backend_fd, PollFlags::IN),
        ];
        let _ = poll(&mut fds, Some(&ts));
    } else {
        let mut fds = [
            PollFd::new(wl_listener, PollFlags::IN),
            PollFd::new(&backend_fd, PollFlags::IN),
        ];
        let _ = poll(&mut fds, Some(&ts));
    }
}

fn pump_wayland(
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    while let Ok(Some(stream)) = wl_listener.accept() {
        let _ = display.handle().insert_client(stream, new_client_data());
    }
    let _ = display.dispatch_clients(state);
    if last_frame_tick.elapsed() >= Duration::from_millis(16) {
        state.send_frames();
        *last_frame_tick = Instant::now();
    }
    let _ = display.flush_clients();
}

fn pump_for(
    duration: Duration,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let deadline = Instant::now() + duration;
    loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        wait_wayland_or_timeout(
            display,
            wl_listener,
            None,
            deadline.saturating_duration_since(now),
            last_frame_tick,
            !state.windows.is_empty(),
        );
    }
}

/// Serve one or more newline-delimited RPC requests over a keep-alive connection.
/// Yields cleanly if another client connects on `ctl_listener` while idle, and
/// returns `true` if shutdown was requested.
fn handle_rpc_connection(
    mut stream: UnixStream,
    ctl_listener: &UnixListener,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
    last_frame_tick: &mut Instant,
) -> bool {
    let Ok(read_stream) = stream.try_clone() else {
        return false;
    };
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    let mut last_activity = Instant::now();

    loop {
        // If BufReader has no buffered bytes, poll the client fd alongside
        // Wayland fds and ctl_listener so Wayland keeps ticking while an MCP
        // client is idle and competing CLI clients are never starved.
        if reader.buffer().is_empty() {
            loop {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                state.reap_children();
                let cap_frame = !state.windows.is_empty();
                let base_wait = if cap_frame {
                    Duration::from_millis(16).saturating_sub(last_frame_tick.elapsed())
                } else {
                    Duration::from_millis(250)
                };
                let ts = poll_timeout(base_wait);
                let _ = display.flush_clients();
                let backend_fd = display.backend().poll_fd();
                let mut fds = [
                    PollFd::new(reader.get_ref(), PollFlags::IN),
                    PollFd::new(ctl_listener, PollFlags::IN),
                    PollFd::new(wl_listener, PollFlags::IN),
                    PollFd::new(&backend_fd, PollFlags::IN),
                ];
                let _ = poll(&mut fds, Some(&ts));
                let client_ready = !fds[0].revents().is_empty();
                let other_ctl_ready = fds[1].revents().contains(PollFlags::IN);
                if client_ready {
                    break;
                }
                if other_ctl_ready {
                    return false;
                }
                if last_activity.elapsed() >= Duration::from_secs(60) {
                    return false;
                }
            }
        }

        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        last_activity = Instant::now();
        if line.trim().is_empty() {
            continue;
        }

        let request: DaemonRequest = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(err) => {
                if !write_resp(
                    &mut stream,
                    &DaemonResponse::Err {
                        code: "invalid_args".into(),
                        message: format!("malformed rpc request: {err}"),
                    },
                ) {
                    return false;
                }
                continue;
            }
        };

        let shutdown = matches!(request, DaemonRequest::Shutdown);
        let response = dispatch_rpc(
            request,
            display,
            wl_listener,
            state,
            config,
            last_frame_tick,
        );
        if !write_resp(&mut stream, &response) || shutdown {
            return shutdown;
        }
    }
}

fn write_resp(stream: &mut UnixStream, resp: &DaemonResponse) -> bool {
    let Ok(mut bytes) = serde_json::to_vec(resp) else {
        return false;
    };
    bytes.push(b'\n');
    stream.write_all(&bytes).is_ok() && stream.flush().is_ok()
}

fn err_resp(err: Error) -> DaemonResponse {
    DaemonResponse::Err {
        code: err.code().into(),
        message: err.to_string(),
    }
}

fn dispatch_rpc(
    req: DaemonRequest,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    dispatch_rpc_inner(
        req,
        display,
        wl_listener,
        state,
        config,
        last_frame_tick,
        false,
    )
}

fn dispatch_rpc_inner(
    req: DaemonRequest,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
    last_frame_tick: &mut Instant,
    skip_base64: bool,
) -> DaemonResponse {
    pump_wayland(display, wl_listener, state, last_frame_tick);

    match req {
        DaemonRequest::Ping => DaemonResponse::Ok {
            data: json!({"ok": true}),
        },
        DaemonRequest::Status => {
            let windows = state.list_windows();
            DaemonResponse::Ok {
                data: json!({
                    "running": true,
                    "session_id": config.session_id,
                    "resolution": state.resolution.to_string(),
                    "width": state.resolution.width,
                    "height": state.resolution.height,
                    "pointer": [state.pointer_pos.x.round() as i32, state.pointer_pos.y.round() as i32],
                    "windows": windows.len(),
                    "focused_window_id": state.focused_window_id,
                    "renderer": state.renderer.kind_name(),
                    "policy": config.policy,
                }),
            }
        }
        DaemonRequest::Resize { width, height } => match Resolution::new(width, height) {
            Ok(res) => {
                state.resize_output(res);
                pump_for(
                    Duration::from_millis(12),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                DaemonResponse::Ok {
                    data: json!({"ok": true, "resolution": res.to_string(), "width": width, "height": height}),
                }
            }
            Err(err) => err_resp(err),
        },
        DaemonRequest::WindowAction {
            action,
            window_id,
            query,
            x,
            y,
            width,
            height,
        } => handle_window_action(
            action,
            window_id,
            query.as_deref(),
            x,
            y,
            width,
            height,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Screenshot {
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
        } => {
            let target_id = match (window_id, window_query.as_deref()) {
                (Some(id), _) => Some(id),
                (None, Some(q)) => match state.resolve_window(None, Some(q)) {
                    Ok(info) => Some(info.id),
                    Err(err) => return err_resp(err),
                },
                (None, None) => None,
            };
            pump_for(
                Duration::from_millis(4),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );

            let is_plain_fullscreen = target_id.is_none()
                && region.is_none()
                && grid == 0
                && mark.is_none()
                && sample.is_empty()
                && (scale - 1.0).abs() <= f32::EPSILON;

            if if_changed
                && is_plain_fullscreen
                && state.last_shot_gen == state.frame_gen
                && let Some(prev_hash) = state.last_frame_hash.as_deref()
            {
                return DaemonResponse::Ok {
                    data: json!({
                        "width": state.resolution.width,
                        "height": state.resolution.height,
                        "origin": [0, 0],
                        "frame": "screen",
                        "format": format,
                        "bytes": 0,
                        "sha256": prev_hash,
                        "unchanged": true,
                        "skipped": true,
                    }),
                };
            }

            let rendered = match state.render_rgba(target_id) {
                Ok(v) => v,
                Err(err) => return err_resp(err),
            };
            let resolved_origin = region
                .map(|r| [rendered.origin[0] + r.x, rendered.origin[1] + r.y])
                .unwrap_or(rendered.origin);

            // Sample RGB hex colors BEFORE drawing grid/mark overlays so colors are exact.
            let samples = if sample.is_empty() {
                None
            } else {
                let adjusted: Vec<[i32; 2]> = if let Some(r) = region {
                    sample
                        .iter()
                        .map(|&[sx, sy]| [sx + r.x, sy + r.y])
                        .collect()
                } else {
                    sample.clone()
                };
                match capture::sample_rgba(
                    &rendered.rgba,
                    rendered.width,
                    rendered.height,
                    &adjusted,
                ) {
                    Ok(mut colors) => {
                        for (c, &[ux, uy]) in colors.iter_mut().zip(sample.iter()) {
                            c.x = ux;
                            c.y = uy;
                        }
                        Some(colors)
                    }
                    Err(err) => return err_resp(err),
                }
            };

            let resolved_mark = match mark {
                None => None,
                Some(MarkSpec::Point(pt)) => Some(pt),
                Some(MarkSpec::Last(tag)) => {
                    if !tag.eq_ignore_ascii_case("last") {
                        return err_resp(Error::InvalidArgument(format!(
                            "mark string must be 'last', got '{tag}'"
                        )));
                    }
                    state
                        .last_click_pos
                        .map(|[lx, ly]| [lx - resolved_origin[0], ly - resolved_origin[1]])
                }
            };

            let encoded = match capture::process_rgba(
                rendered.rgba,
                rendered.width,
                rendered.height,
                region,
                scale,
                format,
                quality,
                grid,
                resolved_mark,
            ) {
                Ok(enc) => enc,
                Err(err) => return err_resp(err),
            };
            let unchanged = state
                .last_frame_hash
                .as_deref()
                .is_some_and(|prev| prev == encoded.sha256);
            state.last_frame_hash = Some(encoded.sha256.clone());
            state.last_shot_gen = if is_plain_fullscreen {
                state.frame_gen
            } else {
                0
            };

            if if_changed && unchanged {
                let mut skipped = json!({
                    "width": encoded.width,
                    "height": encoded.height,
                    "origin": resolved_origin,
                    "frame": rendered.frame,
                    "format": format,
                    "bytes": encoded.bytes.len(),
                    "sha256": encoded.sha256,
                    "unchanged": true,
                    "skipped": true,
                });
                if let Some(s) = samples
                    && let Some(obj) = skipped.as_object_mut()
                {
                    obj.insert(
                        "samples".into(),
                        serde_json::to_value(s).unwrap_or_default(),
                    );
                }
                return DaemonResponse::Ok { data: skipped };
            }

            let is_auto_save = save_path.is_none() && !no_image;
            let auto_save_name = if is_auto_save {
                state.shot_seq += 1;
                const MAX_AUTO_SHOTS: u64 = 64;
                if state.shot_seq > MAX_AUTO_SHOTS {
                    let old = state.shot_seq - MAX_AUTO_SHOTS;
                    for old_ext in ["jpg", "png"] {
                        let _ = fs::remove_file(
                            config.paths.shots.join(format!("shot-{old:04}.{old_ext}")),
                        );
                    }
                }
                let ext = match format {
                    unbox_core::ImageFormat::Png => "png",
                    unbox_core::ImageFormat::Jpeg => "jpg",
                };
                Some(format!("shot-{:04}.{ext}", state.shot_seq))
            } else {
                None
            };

            let custom_save = save_path.is_some();
            let saved = if let Some(raw_name) = save_path.or(auto_save_name) {
                let p = PathBuf::from(&raw_name);
                let out_path = if p.is_absolute() {
                    p
                } else {
                    config.paths.shots.join(raw_name)
                };
                if custom_save && let Some(parent) = out_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::write(&out_path, &encoded.bytes).is_ok() {
                    Some(out_path.display().to_string())
                } else {
                    None
                }
            } else {
                None
            };

            let meta = ScreenshotMeta {
                width: encoded.width,
                height: encoded.height,
                origin: resolved_origin,
                frame: rendered.frame.to_string(),
                format,
                bytes: encoded.bytes.len(),
                sha256: encoded.sha256,
                unchanged,
                path: saved,
                samples,
            };

            if no_image || skip_base64 {
                DaemonResponse::Ok {
                    data: serde_json::to_value(meta).unwrap_or_else(|_| json!({"ok": true})),
                }
            } else {
                let data_base64 = base64::engine::general_purpose::STANDARD.encode(&encoded.bytes);
                DaemonResponse::Image {
                    meta,
                    data_base64,
                    mime: format.mime().to_string(),
                }
            }
        }
        DaemonRequest::Pointer {
            action,
            x,
            y,
            to_x,
            to_y,
            window_id,
            window_query,
            button,
            count,
            hover_ms,
            hold_ms,
            duration_ms,
            scroll_dx,
            scroll_dy,
            modifiers,
            check_change,
            expect_change,
            settle_ms,
        } => handle_pointer(
            action,
            x,
            y,
            to_x,
            to_y,
            window_id,
            window_query.as_deref(),
            button,
            count,
            hover_ms,
            hold_ms,
            duration_ms,
            scroll_dx,
            scroll_dy,
            &modifiers,
            check_change,
            expect_change,
            settle_ms,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Keyboard {
            action,
            text,
            key,
            combo,
            window_id,
            window_query,
            delay_ms,
            method,
            check_change,
            expect_change,
            settle_ms,
        } => handle_keyboard(
            action,
            text.as_deref(),
            key.as_deref(),
            combo.as_deref(),
            window_id,
            window_query.as_deref(),
            delay_ms,
            method.as_deref(),
            check_change,
            expect_change,
            settle_ms,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::ClipboardWrite { text } => {
            state.set_clipboard(text.clone());
            pump_wayland(display, wl_listener, state, last_frame_tick);
            DaemonResponse::Ok {
                data: json!({"ok": true, "bytes": text.len()}),
            }
        }
        DaemonRequest::ClipboardRead => {
            let text = read_clipboard(display, wl_listener, state, last_frame_tick);
            match text {
                Ok(t) => DaemonResponse::Ok {
                    data: json!({"ok": true, "text": t}),
                },
                Err(err) => err_resp(err),
            }
        }
        DaemonRequest::Exec {
            command,
            background,
            timeout_ms,
            cwd,
            wait_window_ms,
        } => handle_exec(
            command,
            background,
            timeout_ms,
            cwd,
            wait_window_ms,
            config,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Wait {
            kind,
            window_id,
            window_query,
            timeout_ms,
            quiet_ms,
            ms,
        } => handle_wait(
            kind,
            window_id,
            window_query.as_deref(),
            timeout_ms,
            quiet_ms,
            ms,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Batch {
            steps,
            step_delay_ms,
            compact,
        } => handle_batch(
            steps,
            step_delay_ms,
            compact,
            display,
            wl_listener,
            state,
            config,
            last_frame_tick,
        ),
        DaemonRequest::Shutdown => DaemonResponse::Ok {
            data: json!({"ok": true, "stopping": true}),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_batch(
    steps: Vec<BatchStep>,
    step_delay_ms: u64,
    compact: bool,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if steps.is_empty() || steps.len() > 200 {
        return err_resp(Error::InvalidArgument(
            "batch requires 1 to 200 steps".into(),
        ));
    }
    let delay = step_delay_ms.min(2000);
    let total_steps = steps.len();

    // Only base64-encode the final screenshot step that actually produces an image.
    let last_image_idx = steps.iter().rposition(|s| {
        matches!(
            s.request,
            DaemonRequest::Screenshot {
                no_image: false,
                ..
            }
        )
    });

    let mut results = Vec::new();
    let mut last_screenshot_meta: Option<serde_json::Value> = None;
    let mut last_image: Option<(String, String)> = None;

    for (idx, step) in steps.into_iter().enumerate() {
        let BatchStep {
            label,
            tool,
            request,
        } = step;
        if matches!(
            request,
            DaemonRequest::Batch { .. } | DaemonRequest::Shutdown
        ) {
            return err_resp(Error::InvalidArgument(format!(
                "step {idx} unsupported request in batch"
            )));
        }
        let skip_b64 =
            matches!(request, DaemonRequest::Screenshot { .. }) && last_image_idx != Some(idx);

        let resp = dispatch_rpc_inner(
            request,
            display,
            wl_listener,
            state,
            config,
            last_frame_tick,
            skip_b64,
        );
        match resp {
            DaemonResponse::Ok { data } => {
                if tool == "screenshot" {
                    last_screenshot_meta = Some(data.clone());
                }
                let keep = !compact
                    || label.is_some()
                    || matches!(tool.as_str(), "exec" | "clipboard" | "windows")
                    || data.get("changed").is_some();
                if keep {
                    let mut entry = json!({"step": idx, "tool": tool, "result": data});
                    if let Some(lbl) = label
                        && let Some(obj) = entry.as_object_mut()
                    {
                        obj.insert("label".into(), json!(lbl));
                    }
                    results.push(entry);
                }
            }
            DaemonResponse::Image {
                meta,
                data_base64,
                mime,
            } => {
                let data = serde_json::to_value(meta).unwrap_or_else(|_| json!({"ok": true}));
                if tool == "screenshot" {
                    last_screenshot_meta = Some(data.clone());
                }
                last_image = Some((data_base64, mime));
                let keep = !compact || label.is_some();
                if keep {
                    let mut entry = json!({"step": idx, "tool": tool, "result": data});
                    if let Some(lbl) = label
                        && let Some(obj) = entry.as_object_mut()
                    {
                        obj.insert("label".into(), json!(lbl));
                    }
                    results.push(entry);
                }
            }
            DaemonResponse::Batch { .. } => {
                return err_resp(Error::Protocol("nested batch response".into()));
            }
            DaemonResponse::Err { code, message } => {
                let err_text = if message.starts_with(&format!("{code}:")) {
                    message
                } else {
                    format!("{code}: {message}")
                };
                let mut report = json!({
                    "ok": false,
                    "failed_step": idx,
                    "completed_steps": idx,
                    "tool": tool,
                    "error": err_text,
                });
                if !compact {
                    report["completed"] = json!(results);
                } else if !results.is_empty() {
                    let tail_start = results.len().saturating_sub(5);
                    report["recent"] = json!(&results[tail_start..]);
                }
                if let Some(lbl) = label
                    && let Some(obj) = report.as_object_mut()
                {
                    obj.insert("label".into(), json!(lbl));
                }
                return DaemonResponse::Err {
                    code,
                    message: serde_json::to_string(&report).unwrap_or(err_text),
                };
            }
        }

        if delay > 0 && idx + 1 < total_steps {
            pump_for(
                Duration::from_millis(delay),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        }
    }

    let summary = if compact {
        let mut obj = json!({
            "ok": true,
            "completed_steps": total_steps,
            "steps": results,
        });
        if let Some(meta) = last_screenshot_meta {
            obj["last_screenshot"] = meta;
        }
        obj
    } else {
        json!({"ok": true, "steps": results})
    };

    if let Some((image_base64, mime)) = last_image {
        DaemonResponse::Batch {
            data: summary,
            image_base64: Some(image_base64),
            mime: Some(mime),
        }
    } else {
        DaemonResponse::Ok { data: summary }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_window_action(
    action: WindowOp,
    window_id: Option<u64>,
    query: Option<&str>,
    x: Option<i32>,
    y: Option<i32>,
    width: Option<u32>,
    height: Option<u32>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if action == WindowOp::List {
        let windows = state.list_windows();
        return DaemonResponse::Ok {
            data: json!({"windows": windows}),
        };
    }
    let resolved = match state.resolve_window(window_id, query) {
        Ok(w) => w,
        Err(err) => return err_resp(err),
    };
    let result = match action {
        WindowOp::Focus => state
            .focus_window_by_id(resolved.id)
            .map(|w| json!({"ok": true, "window": w})),
        WindowOp::Close => state
            .close_window_by_id(resolved.id)
            .map(|()| json!({"ok": true, "closed": resolved.id})),
        WindowOp::Resize => {
            let (Some(w), Some(h)) = (width, height) else {
                return err_resp(Error::InvalidArgument(
                    "resize requires width and height".into(),
                ));
            };
            state
                .resize_window_by_id(resolved.id, w, h)
                .map(|w| json!({"ok": true, "window": w}))
        }
        WindowOp::Move => {
            let (Some(nx), Some(ny)) = (x, y) else {
                return err_resp(Error::InvalidArgument("move requires x and y".into()));
            };
            state
                .move_window_by_id(resolved.id, nx, ny)
                .map(|w| json!({"ok": true, "window": w}))
        }
        WindowOp::Maximize => state
            .maximize_window_by_id(resolved.id)
            .map(|w| json!({"ok": true, "window": w})),
        WindowOp::List => unreachable!(),
    };
    pump_for(
        Duration::from_millis(12),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    match result {
        Ok(data) => DaemonResponse::Ok { data },
        Err(err) => err_resp(err),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_pointer(
    action: PointerOp,
    x: Option<i32>,
    y: Option<i32>,
    to_x: Option<i32>,
    to_y: Option<i32>,
    window_id: Option<u64>,
    window_query: Option<&str>,
    button: u8,
    count: u32,
    hover_ms: u64,
    hold_ms: u64,
    duration_ms: u64,
    scroll_dx: i32,
    scroll_dy: i32,
    modifiers: &[String],
    check_change: bool,
    expect_change: bool,
    settle_ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    let origin = if window_id.is_some() || window_query.is_some() {
        match state.resolve_window(window_id, window_query) {
            Ok(w) => {
                if state.focused_window_id != Some(w.id) {
                    let _ = state.focus_window_by_id(w.id);
                    pump_for(
                        Duration::from_millis(15),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                (w.x, w.y)
            }
            Err(err) => return err_resp(err),
        }
    } else {
        (0, 0)
    };

    let mut mod_codes = Vec::new();
    for m in modifiers {
        match keys::modifier_evdev(m) {
            Ok(code) => mod_codes.push(code),
            Err(err) => return err_resp(err),
        }
    }

    let before = if check_change || expect_change {
        state.render_rgba(None).ok()
    } else {
        None
    };

    let cur_x = state.pointer_pos.x.round() as i32;
    let cur_y = state.pointer_pos.y.round() as i32;
    let sx = x.map(|v| v + origin.0).unwrap_or(cur_x);
    let sy = y.map(|v| v + origin.1).unwrap_or(cur_y);

    if !mod_codes.is_empty() {
        for &mc in &mod_codes {
            state.send_evdev(mc, true);
        }
        pump_for(
            Duration::from_millis(12),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }

    let outcome: Result<serde_json::Value> = (|| match action {
        PointerOp::Move => {
            move_pointer_with_hover(
                (cur_x, cur_y),
                (sx, sy),
                hover_ms.max(25),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            Ok(json!({"ok": true, "x": sx, "y": sy}))
        }
        PointerOp::Click => {
            let btn = keys::mouse_button_code(button)?;
            move_pointer_with_hover(
                (cur_x, cur_y),
                (sx, sy),
                hover_ms,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            state.last_click_pos = Some([sx, sy]);
            let clicks = count.clamp(1, 5);
            for i in 0..clicks {
                state.pointer_button(btn, true);
                pump_for(
                    Duration::from_millis(hold_ms.clamp(5, 500)),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.pointer_button(btn, false);
                pump_for(
                    Duration::from_millis(8),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if i + 1 < clicks {
                    pump_for(
                        Duration::from_millis(50),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            Ok(json!({"ok": true, "x": sx, "y": sy, "button": button, "count": clicks}))
        }
        PointerOp::Drag => {
            let (Some(tx), Some(ty)) = (to_x, to_y) else {
                return Err(Error::InvalidArgument("drag requires to_x and to_y".into()));
            };
            let btn = keys::mouse_button_code(button)?;
            let ex = tx + origin.0;
            let ey = ty + origin.1;
            state.pointer_move(sx as f64, sy as f64);
            if hover_ms > 0 {
                pump_for(
                    Duration::from_millis(hover_ms.min(500)),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            } else {
                pump_wayland(display, wl_listener, state, last_frame_tick);
            }
            state.pointer_button(btn, true);
            pump_wayland(display, wl_listener, state, last_frame_tick);

            let steps = (duration_ms / 10).clamp(4, 100) as usize;
            let step_delay = Duration::from_millis((duration_ms / steps as u64).max(2));
            for step in 1..=steps {
                let t = step as f64 / steps as f64;
                let px = sx as f64 + (ex - sx) as f64 * t;
                let py = sy as f64 + (ey - sy) as f64 * t;
                state.pointer_move(px, py);
                pump_for(step_delay, display, wl_listener, state, last_frame_tick);
            }
            state.pointer_button(btn, false);
            pump_wayland(display, wl_listener, state, last_frame_tick);
            Ok(json!({"ok": true, "from": [sx, sy], "to": [ex, ey], "button": button}))
        }
        PointerOp::Scroll => {
            state.pointer_move(sx as f64, sy as f64);
            pump_wayland(display, wl_listener, state, last_frame_tick);
            state.pointer_scroll(scroll_dx, scroll_dy);
            pump_for(
                Duration::from_millis(20),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            Ok(
                json!({"ok": true, "x": sx, "y": sy, "scroll_dx": scroll_dx, "scroll_dy": scroll_dy}),
            )
        }
    })();

    for &mc in mod_codes.iter().rev() {
        state.send_evdev(mc, false);
    }
    pump_wayland(display, wl_listener, state, last_frame_tick);

    finish_with_change_check(
        outcome,
        before,
        check_change,
        expect_change,
        settle_ms,
        display,
        wl_listener,
        state,
        last_frame_tick,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_with_change_check(
    outcome: Result<serde_json::Value>,
    before: Option<crate::state::RenderedFrame>,
    check_change: bool,
    expect_change: bool,
    settle_ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    let mut data = match outcome {
        Ok(d) => d,
        Err(err) => return err_resp(err),
    };
    if !(check_change || expect_change) {
        return DaemonResponse::Ok { data };
    }
    let Some(base) = before else {
        return DaemonResponse::Ok { data };
    };
    let deadline = Instant::now() + Duration::from_millis(settle_ms.clamp(20, 3000));
    let mut changed_box = None;
    let mut last_checked_gen = 0u64;
    loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        if state.has_screen_changed_since(last_checked_gen) {
            let cur_gen = state.frame_gen;
            if let Ok(after) = state.render_screen_cached()
                && let Some(bbox) =
                    capture::diff_rgba_bbox(&base.rgba, after, base.width, base.height)
            {
                changed_box = Some(bbox);
                break;
            }
            last_checked_gen = cur_gen;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        wait_wayland_or_timeout(
            display,
            wl_listener,
            None,
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(16)),
            last_frame_tick,
            !state.windows.is_empty(),
        );
    }
    if expect_change && changed_box.is_none() {
        return err_resp(Error::NoChange(
            "action produced no visible screen change".into(),
        ));
    }
    if let Some(obj) = data.as_object_mut() {
        obj.insert("changed".into(), json!(changed_box.is_some()));
        if let Some(bbox) = changed_box {
            obj.insert("changed_box".into(), json!(bbox));
        }
    }
    DaemonResponse::Ok { data }
}

#[allow(clippy::too_many_arguments)]
fn handle_keyboard(
    action: KeyOp,
    text: Option<&str>,
    key: Option<&str>,
    combo: Option<&str>,
    window_id: Option<u64>,
    window_query: Option<&str>,
    delay_ms: u64,
    method: Option<&str>,
    check_change: bool,
    expect_change: bool,
    settle_ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if let Some(m) = method
        && !matches!(m, "auto" | "keys" | "paste")
    {
        return err_resp(Error::InvalidArgument(format!(
            "unknown type method '{m}' (expected auto, keys, or paste)"
        )));
    }
    let before = if check_change || expect_change {
        state.render_rgba(None).ok()
    } else {
        None
    };
    if window_id.is_some() || window_query.is_some() {
        match state.resolve_window(window_id, window_query) {
            Ok(w) => {
                if state.focused_window_id != Some(w.id) {
                    let _ = state.focus_window_by_id(w.id);
                    pump_for(
                        Duration::from_millis(15),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            Err(err) => return err_resp(err),
        }
    } else if state.focused_window_id.is_none()
        && let Some(first_id) = state.windows.last().map(|w| w.id)
    {
        let _ = state.focus_window_by_id(first_id);
        pump_for(
            Duration::from_millis(15),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }

    let delay = Duration::from_millis(delay_ms.clamp(1, 250));
    let outcome: Result<serde_json::Value> = (|| match action {
        KeyOp::Type => {
            let text = text.ok_or_else(|| Error::InvalidArgument("text is required".into()))?;
            if text.len() > 65_536 {
                return Err(Error::InvalidArgument("text exceeds 65536 bytes".into()));
            }
            let use_paste = match method.unwrap_or("auto") {
                "paste" => true,
                "keys" => false,
                _ => !text.is_ascii() || text.len() > 2048,
            };
            if use_paste {
                let v_code = keys::lookup_char('v').map(|kp| kp.evdev).unwrap_or(47);
                state.set_clipboard(text.to_string());
                pump_for(
                    Duration::from_millis(12),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(keys::EVDEV_LEFTCTRL, true);
                pump_for(
                    Duration::from_millis(12),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(v_code, true);
                pump_for(
                    Duration::from_millis(20),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(v_code, false);
                pump_for(
                    Duration::from_millis(8),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(keys::EVDEV_LEFTCTRL, false);
                pump_for(
                    Duration::from_millis(20),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                return Ok(json!({"ok": true, "chars": text.chars().count(), "method": "paste"}));
            }
            // Pre-resolve all key presses so an unmapped char never leaves Shift stuck.
            let presses: Vec<keys::KeyPress> = text
                .chars()
                .map(|ch| {
                    keys::lookup_char(ch)
                        .ok_or_else(|| Error::InvalidArgument(format!("unmapped char: {ch:?}")))
                })
                .collect::<Result<_>>()?;
            let mut shift_held = false;
            for kp in presses {
                if kp.shift && !shift_held {
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
                    shift_held = true;
                    pump_for(
                        Duration::from_millis(4),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                } else if !kp.shift && shift_held {
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
                    shift_held = false;
                    pump_for(
                        Duration::from_millis(4),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                state.send_evdev(kp.evdev, true);
                pump_for(delay, display, wl_listener, state, last_frame_tick);
                state.send_evdev(kp.evdev, false);
                pump_for(delay, display, wl_listener, state, last_frame_tick);
            }
            if shift_held {
                state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
                pump_for(
                    Duration::from_millis(4),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            }
            Ok(json!({"ok": true, "chars": text.chars().count(), "method": "keys"}))
        }
        KeyOp::Tap => {
            let name = key.ok_or_else(|| Error::InvalidArgument("key is required".into()))?;
            let kp = keys::lookup_key(name)?;
            if kp.shift {
                state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
                pump_for(
                    Duration::from_millis(8),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            }
            state.send_evdev(kp.evdev, true);
            pump_for(delay, display, wl_listener, state, last_frame_tick);
            state.send_evdev(kp.evdev, false);
            if kp.shift {
                pump_for(
                    Duration::from_millis(8),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
            }
            pump_for(
                Duration::from_millis(12),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            Ok(json!({"ok": true, "key": name}))
        }
        KeyOp::Down => {
            let name = key.ok_or_else(|| Error::InvalidArgument("key is required".into()))?;
            let kp = keys::lookup_key(name)?;
            state.send_evdev(kp.evdev, true);
            pump_wayland(display, wl_listener, state, last_frame_tick);
            Ok(json!({"ok": true, "key": name, "state": "down"}))
        }
        KeyOp::Up => {
            let name = key.ok_or_else(|| Error::InvalidArgument("key is required".into()))?;
            let kp = keys::lookup_key(name)?;
            state.send_evdev(kp.evdev, false);
            pump_wayland(display, wl_listener, state, last_frame_tick);
            Ok(json!({"ok": true, "key": name, "state": "up"}))
        }
        KeyOp::Hotkey => {
            let raw = combo.ok_or_else(|| Error::InvalidArgument("combo is required".into()))?;
            let (mods, kp) = keys::parse_combo(raw)?;
            for &m in &mods {
                state.send_evdev(m, true);
            }
            if kp.shift && !mods.contains(&keys::EVDEV_LEFTSHIFT) {
                state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
            }
            // Flush and wait briefly so Wayland clients apply wl_keyboard.modifiers
            // with an earlier timestamp before receiving the main key press.
            pump_for(
                Duration::from_millis(12),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            state.send_evdev(kp.evdev, true);
            pump_for(
                Duration::from_millis(25),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            state.send_evdev(kp.evdev, false);
            pump_for(
                Duration::from_millis(12),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            if kp.shift && !mods.contains(&keys::EVDEV_LEFTSHIFT) {
                state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
            }
            for &m in mods.iter().rev() {
                state.send_evdev(m, false);
            }
            pump_for(
                Duration::from_millis(12),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            Ok(json!({"ok": true, "combo": raw}))
        }
        KeyOp::ReleaseAll => {
            let released = state.release_all_keys();
            pump_wayland(display, wl_listener, state, last_frame_tick);
            Ok(json!({"ok": true, "released": released}))
        }
    })();

    finish_with_change_check(
        outcome,
        before,
        check_change,
        expect_change,
        settle_ms,
        display,
        wl_listener,
        state,
        last_frame_tick,
    )
}

fn read_clipboard(
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> Result<String> {
    if !state.client_owns_clipboard {
        return Ok(state.clipboard_text.clone());
    }
    let (read_fd, write_fd) = rustix::pipe::pipe()
        .map_err(|err| Error::Protocol(format!("clipboard pipe failed: {err}")))?;
    let seat = state.seat.clone();
    let req_res = request_data_device_client_selection(
        &seat,
        "text/plain;charset=utf-8".to_string(),
        write_fd,
    );
    if req_res.is_err() {
        return Ok(state.clipboard_text.clone());
    }

    const MAX_CLIP: usize = 1024 * 1024;
    let mut reader = fs::File::from(read_fd);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_millis(500);

    loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(16));
        let ts = poll_timeout(rem);
        let _ = display.flush_clients();
        let backend_fd = display.backend().poll_fd();
        let pipe_ready = {
            let mut fds = [
                PollFd::new(&reader, PollFlags::IN),
                PollFd::new(wl_listener, PollFlags::IN),
                PollFd::new(&backend_fd, PollFlags::IN),
            ];
            let _ = poll(&mut fds, Some(&ts));
            fds[0].revents()
        };
        if pipe_ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    state.clipboard_text = text.clone();
                    return Ok(text);
                }
                Ok(n) => {
                    let take = n.min(MAX_CLIP.saturating_sub(buf.len()));
                    buf.extend_from_slice(&chunk[..take]);
                    if buf.len() >= MAX_CLIP {
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        state.clipboard_text = text.clone();
                        return Ok(text);
                    }
                }
                Err(_) => break,
            }
        }
    }
    Ok(state.clipboard_text.clone())
}

#[allow(clippy::too_many_arguments)]
fn handle_exec(
    command: String,
    background: bool,
    timeout_ms: u64,
    cwd: Option<String>,
    wait_window_ms: u64,
    config: &DaemonConfig,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => return err_resp(Error::Protocol(format!("current_exe failed: {err}"))),
    };
    let spec = LaunchSpec {
        command,
        cwd,
        host_home: config.host_home.clone(),
        paths: config.paths.clone(),
        policy: config.policy.clone(),
    };
    let spec_json = match serde_json::to_string(&spec) {
        Ok(s) => s,
        Err(err) => return err_resp(Error::Protocol(format!("serialize spec failed: {err}"))),
    };

    let mut cmd = Command::new(exe);
    cmd.arg("internal-sandbox")
        .env(ENV_SPEC, spec_json)
        .stdin(Stdio::null());

    if background {
        let existing_ids: Vec<u64> = state.list_windows().into_iter().map(|w| w.id).collect();
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => return err_resp(Error::Sandbox(format!("spawn failed: {err}"))),
        };
        let pid = child.id();
        state.bg_children.push(child);

        if wait_window_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(wait_window_ms.min(15_000));
            while Instant::now() < deadline {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                let wins = state.list_windows();
                if let Some(new_win) = wins.into_iter().find(|w| !existing_ids.contains(&w.id)) {
                    // Wait within the remaining budget (up to 4s after window creation)
                    // until the window commits a non-zero, non-uniform painted frame so
                    // the caller's first screenshot is not an uninitialized blank surface.
                    let paint_deadline =
                        deadline.min(Instant::now() + Duration::from_millis(4_000));
                    let mut painted = false;
                    let mut last_checked_gen = 0u64;
                    while Instant::now() < paint_deadline {
                        pump_wayland(display, wl_listener, state, last_frame_tick);
                        if state.has_screen_changed_since(last_checked_gen) {
                            let cur_gen = state.frame_gen;
                            if let Ok(info) = state.resolve_window(Some(new_win.id), None)
                                && info.width > 0
                                && info.height > 0
                                && let Ok(frame) = state.render_rgba(Some(new_win.id))
                                && frame_has_content(&frame.rgba)
                            {
                                painted = true;
                                break;
                            }
                            last_checked_gen = cur_gen;
                        }
                        let rem = paint_deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(40));
                        wait_wayland_or_timeout(
                            display,
                            wl_listener,
                            None,
                            rem,
                            last_frame_tick,
                            !state.windows.is_empty(),
                        );
                    }
                    if painted {
                        pump_for(
                            Duration::from_millis(25),
                            display,
                            wl_listener,
                            state,
                            last_frame_tick,
                        );
                    }
                    let updated = state
                        .resolve_window(Some(new_win.id), None)
                        .unwrap_or(new_win);
                    return DaemonResponse::Ok {
                        data: json!({"ok": true, "pid": pid, "background": true, "window": updated}),
                    };
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    None,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
        }

        return DaemonResponse::Ok {
            data: json!({"ok": true, "pid": pid, "background": true}),
        };
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return err_resp(Error::Sandbox(format!("spawn failed: {err}"))),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || read_capped(stdout_pipe, 1024 * 1024));
    let err_handle = thread::spawn(move || read_capped(stderr_pipe, 1024 * 1024));

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(100, 300_000));
    let mut timed_out = false;
    let exit_code = loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break 124;
                }
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    None,
                    Duration::from_millis(8),
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            Err(_) => break 1,
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    DaemonResponse::Ok {
        data: json!({
            "ok": !timed_out && exit_code == 0,
            "exit_code": exit_code,
            "timed_out": timed_out,
            "stdout": stdout,
            "stderr": stderr,
        }),
    }
}

fn move_pointer_with_hover(
    (cur_x, cur_y): (i32, i32),
    (sx, sy): (i32, i32),
    hover_ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    // Emit a subtle 1-pixel approach step when moving to a new coordinate so
    // hover-triggered popup submenus register an explicit motion delta inside
    // the target item before dwelling.
    if cur_x != sx || cur_y != sy {
        let ax = if cur_x < sx {
            sx - 1
        } else if cur_x > sx {
            sx + 1
        } else {
            sx
        };
        let ay = if ax == sx {
            if cur_y < sy { sy - 1 } else { sy + 1 }
        } else {
            sy
        };
        state.pointer_move(ax.max(0) as f64, ay.max(0) as f64);
        pump_for(
            Duration::from_millis(8),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }
    state.pointer_move(sx as f64, sy as f64);
    let dwell = hover_ms.min(500);
    if dwell > 0 {
        pump_for(
            Duration::from_millis(dwell),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    } else {
        pump_wayland(display, wl_listener, state, last_frame_tick);
    }
}

/// Returns `true` when the RGBA buffer is not a single uniform solid color.
fn frame_has_content(rgba: &[u8]) -> bool {
    if rgba.len() < 8 {
        return false;
    }
    let first = &rgba[0..3];
    // Sample up to ~1024 evenly spaced pixels across the frame.
    let pixels = rgba.len() / 4;
    let step = (pixels / 1024).max(1);
    for px in (1..pixels).step_by(step) {
        let off = px * 4;
        if rgba[off..off + 3] != *first {
            return true;
        }
    }
    false
}

fn read_capped<R: Read>(pipe: Option<R>, max_bytes: usize) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.take((max_bytes + 1) as u64).read_to_end(&mut buf);
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        s.push_str("\n... [truncated at 1 MiB]");
    }
    s
}

#[allow(clippy::too_many_arguments)]
fn handle_wait(
    kind: WaitKind,
    window_id: Option<u64>,
    window_query: Option<&str>,
    timeout_ms: u64,
    quiet_ms: u64,
    ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    let timeout = Duration::from_millis(timeout_ms.clamp(50, 120_000));
    let start = Instant::now();
    match kind {
        WaitKind::Time => {
            let wait = Duration::from_millis(ms.min(60_000));
            pump_for(wait, display, wl_listener, state, last_frame_tick);
            DaemonResponse::Ok {
                data: json!({"ok": true, "elapsed_ms": start.elapsed().as_millis() as u64}),
            }
        }
        WaitKind::Window => {
            let deadline = start + timeout;
            while Instant::now() < deadline {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                let found = if window_id.is_some() || window_query.is_some() {
                    state.resolve_window(window_id, window_query).ok()
                } else {
                    state.list_windows().into_iter().last()
                };
                if let Some(w) = found {
                    return DaemonResponse::Ok {
                        data: json!({"ok": true, "window": w, "elapsed_ms": start.elapsed().as_millis() as u64}),
                    };
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    None,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            err_resp(Error::Timeout("timed out waiting for window".into()))
        }
        WaitKind::WindowGone => {
            let deadline = start + timeout;
            while Instant::now() < deadline {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                let still_there = if window_id.is_some() || window_query.is_some() {
                    state.resolve_window(window_id, window_query).is_ok()
                } else {
                    !state.list_windows().is_empty()
                };
                if !still_there {
                    return DaemonResponse::Ok {
                        data: json!({"ok": true, "gone": true, "elapsed_ms": start.elapsed().as_millis() as u64}),
                    };
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    None,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            err_resp(Error::Timeout(
                "timed out waiting for window to close".into(),
            ))
        }
        WaitKind::Stable => {
            let quiet = Duration::from_millis(quiet_ms.clamp(50, 10_000));
            let deadline = start + timeout;
            let mut prev_rgba: Vec<u8> = Vec::new();
            let mut have_prev = false;
            let mut last_checked_gen = 0u64;
            let mut stable_since = Instant::now();
            while Instant::now() < deadline {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                if !have_prev || state.has_screen_changed_since(last_checked_gen) {
                    let cur_gen = state.frame_gen;
                    if let Ok(cur_rgba) = state.render_screen_cached() {
                        if have_prev && prev_rgba.as_slice() == cur_rgba {
                            last_checked_gen = cur_gen;
                        } else {
                            prev_rgba.clear();
                            prev_rgba.extend_from_slice(cur_rgba);
                            have_prev = true;
                            last_checked_gen = cur_gen;
                            stable_since = Instant::now();
                        }
                    }
                }
                if have_prev && stable_since.elapsed() >= quiet {
                    return DaemonResponse::Ok {
                        data: json!({"ok": true, "stable": true, "elapsed_ms": start.elapsed().as_millis() as u64}),
                    };
                }
                let now = Instant::now();
                let rem = deadline.saturating_duration_since(now);
                let quiet_rem = quiet.saturating_sub(stable_since.elapsed());
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    None,
                    rem.min(quiet_rem).min(Duration::from_millis(50)),
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            err_resp(Error::Timeout(
                "timed out waiting for screen to stabilize".into(),
            ))
        }
        WaitKind::Change => {
            let base = match state.render_rgba(None) {
                Ok(frame) => frame,
                Err(err) => return err_resp(err),
            };
            let mut last_checked_gen = state.frame_gen;
            let deadline = start + timeout;
            while Instant::now() < deadline {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                if state.has_screen_changed_since(last_checked_gen) {
                    let cur_gen = state.frame_gen;
                    if let Ok(after) = state.render_screen_cached()
                        && let Some(bbox) =
                            capture::diff_rgba_bbox(&base.rgba, after, base.width, base.height)
                    {
                        return DaemonResponse::Ok {
                            data: json!({
                                "ok": true,
                                "changed": true,
                                "changed_box": bbox,
                                "elapsed_ms": start.elapsed().as_millis() as u64,
                            }),
                        };
                    }
                    last_checked_gen = cur_gen;
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    None,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            err_resp(Error::Timeout(
                "timed out waiting for screen to change".into(),
            ))
        }
    }
}
