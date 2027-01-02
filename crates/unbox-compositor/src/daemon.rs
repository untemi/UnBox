//! Embedded compositor daemon loop and host-only Unix RPC server.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open, openat};
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde_json::json;
use sha2::{Digest, Sha256};
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::selection::data_device::request_data_device_client_selection;
use unbox_core::{
    AccessPromptDecision, AccessPromptSpec, AfterAction, AgentEventKind, AssertSpec, BatchStep,
    DaemonRequest, DaemonResponse, ENV_PROMPT_SPEC, Error, ImageFormat, InputPace, KeyOp, MarkSpec,
    MountSpec, PointerOp, Rect, Resolution, Result, SandboxPolicy, ScreenshotMeta, SessionPaths,
    WaitKind, WindowOp,
};
use unbox_sandbox::{ENV_SPEC, LaunchSpec};
use unbox_sys::SigtermFd;

use crate::access;
use crate::capture;
use crate::keys;
use crate::state::{ShotCacheKey, UnboxCompositor, new_client_data};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DaemonConfig {
    pub session_id: String,
    pub host_home: PathBuf,
    pub resolution: Resolution,
    pub policy: SandboxPolicy,
    pub paths: SessionPaths,
}

const MAX_RPC_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_WATCH_SUBSCRIBERS: usize = 16;
const MAX_PENDING_ACCEPTS: usize = 32;
const MAX_QUEUED_RPCS: usize = 32;

struct PendingAccept {
    stream: UnixStream,
    buf: Vec<u8>,
    accepted_at: Instant,
}

struct QueuedRpc {
    stream: UnixStream,
    request: DaemonRequest,
    leftover: Vec<u8>,
}

struct DaemonControl<'a> {
    ctl_listener: Option<&'a UnixListener>,
    sigterm: Option<SigtermFd>,
    shutdown_requested: bool,
    pending_accepts: Vec<PendingAccept>,
    queued_rpcs: VecDeque<QueuedRpc>,
}

impl<'a> DaemonControl<'a> {
    fn none() -> Self {
        Self {
            ctl_listener: None,
            sigterm: None,
            shutdown_requested: false,
            pending_accepts: Vec::new(),
            queued_rpcs: VecDeque::new(),
        }
    }

    fn new(ctl_listener: &'a UnixListener, sigterm: Option<SigtermFd>) -> Self {
        Self {
            ctl_listener: Some(ctl_listener),
            sigterm,
            shutdown_requested: false,
            pending_accepts: Vec::new(),
            queued_rpcs: VecDeque::new(),
        }
    }

    fn poll_signals(&mut self) {
        if self.sigterm.as_ref().is_some_and(SigtermFd::drain) {
            self.shutdown_requested = true;
        }
    }
}

fn set_fd_nonblocking(fd: &impl AsFd) {
    if let Ok(flags) = fcntl_getfl(fd) {
        let _ = fcntl_setfl(fd, flags | OFlags::NONBLOCK);
    }
}

fn kill_child_process_group(pid: u32, sig: Signal) {
    if let Some(p) = Pid::from_raw(pid as i32) {
        let _ = kill_process_group(p, sig);
        let _ = kill_process(p, sig);
    }
}

fn build_status_response(state: &mut UnboxCompositor, config: &DaemonConfig) -> DaemonResponse {
    let windows = state.list_windows();
    let popups = state.list_popups();
    let pointer_constraint = state.pointer_constraint_kind();
    let mut data = json!({
        "running": true,
        "session_id": config.session_id,
        "resolution": state.resolution.to_string(),
        "width": state.resolution.width,
        "height": state.resolution.height,
        "windows": windows.len(),
        "focused_window_id": state.focused_window_id,
        "renderer": state.renderer.kind_name(),
        "shots_dir": config.paths.shots.display().to_string(),
        "out_dir": config.paths.out.display().to_string(),
        "in_dir": config.paths.input.display().to_string(),
        "policy": config.policy,
    });
    if let Some(obj) = data.as_object_mut() {
        if state.watch.has_active_controller() {
            obj.insert("human_control".into(), json!(true));
        }
        if pointer_constraint != Some("locked") {
            obj.insert(
                "pointer".into(),
                json!([
                    state.pointer_pos.x.round() as i32,
                    state.pointer_pos.y.round() as i32
                ]),
            );
        }
        if !popups.is_empty() {
            obj.insert("popup_count".into(), json!(popups.len()));
        }
        if let Some(constraint) = pointer_constraint {
            obj.insert("pointer_constraint".into(), json!(constraint));
        }
        if let Some(d) = state.xwayland_display {
            obj.insert("xwayland".into(), json!(format!(":{d}")));
        }
    }
    DaemonResponse::Ok { data }
}

fn build_window_list_response(state: &mut UnboxCompositor) -> DaemonResponse {
    let windows = state.list_windows();
    let popups = state.list_popups();
    DaemonResponse::Ok {
        data: json!({"windows": windows, "popups": popups}),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_subscribe_request(
    mut stream: UnixStream,
    leftover: Vec<u8>,
    max_fps: u32,
    max_width: u32,
    max_height: u32,
    quality: u8,
    shm: bool,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
) {
    if state.watch.subscriber_count() >= MAX_WATCH_SUBSCRIBERS {
        let _ = write_resp(
            &mut stream,
            &err_resp(Error::Protocol(format!(
                "too many concurrent watchers (max {MAX_WATCH_SUBSCRIBERS})"
            ))),
        );
        return;
    }
    let ack = DaemonResponse::Ok {
        data: json!({
            "subscribed": true,
            "session_id": config.session_id,
            "width": state.resolution.width,
            "height": state.resolution.height,
            "renderer": state.renderer.kind_name(),
            "shm": shm,
        }),
    };
    if !write_resp(&mut stream, &ack) {
        return;
    }
    let popups = state.list_popups();
    let win_count = state.windows.len();
    let pointer = state.pointer_xy();
    let pointer_constraint = state.pointer_constraint_kind().map(str::to_string);
    let human_request = state.active_human_request.as_ref().map(|r| r.to_info());
    let _ = state.watch.add_subscriber(
        stream,
        leftover,
        max_fps,
        max_width,
        max_height,
        quality,
        shm,
        config.session_id.clone(),
        state.resolution.width,
        state.resolution.height,
        state.renderer.kind_name().to_string(),
        win_count,
        pointer,
        state.frame_gen,
        popups,
        pointer_constraint,
        human_request,
    );
    state.last_watch_pointer_constraint = state.pointer_constraint_kind();
    let _ = state.flush_watchers();
}

/// Service incoming connections on `ctl_listener` and `SIGTERM` while a
/// long-running RPC (`request_human`, `wait`, `exec`, `run_host_prompt`,
/// `wait_until_human_releases_control`) is waiting. Handles `Subscribe`,
/// `Ping`, `Status`, and `Shutdown` immediately without blocking, and queues
/// any other RPCs for execution as soon as the current RPC finishes.
fn service_ctl_during_wait(
    ctrl: &mut DaemonControl<'_>,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
) {
    ctrl.poll_signals();
    if let Some(ctl_listener) = ctrl.ctl_listener {
        while ctrl.pending_accepts.len() < MAX_PENDING_ACCEPTS {
            match ctl_listener.accept() {
                Ok((stream, _)) => {
                    if stream.set_nonblocking(true).is_ok() {
                        ctrl.pending_accepts.push(PendingAccept {
                            stream,
                            buf: Vec::new(),
                            accepted_at: Instant::now(),
                        });
                    }
                }
                Err(_) => break,
            }
        }
    }

    if ctrl.pending_accepts.is_empty() {
        return;
    }

    let pending = std::mem::take(&mut ctrl.pending_accepts);
    let mut chunk = [0u8; 8192];
    for mut entry in pending {
        let mut eof = false;
        let mut io_failed = false;
        let mut too_large = false;

        loop {
            match entry.stream.read(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if entry.buf.len().saturating_add(n) > MAX_RPC_LINE_BYTES + 1 {
                        too_large = true;
                        break;
                    }
                    entry.buf.extend_from_slice(&chunk[..n]);
                    if entry.buf.contains(&b'\n') {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    io_failed = true;
                    break;
                }
            }
        }

        if too_large {
            let _ = entry.stream.set_nonblocking(false);
            let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = write_resp(
                &mut entry.stream,
                &err_resp(Error::InvalidArgument(format!(
                    "rpc request exceeds {MAX_RPC_LINE_BYTES} byte limit"
                ))),
            );
            continue;
        }
        if io_failed {
            continue;
        }

        let Some(nl_pos) = entry.buf.iter().position(|&b| b == b'\n') else {
            if !eof && entry.accepted_at.elapsed() < Duration::from_secs(10) {
                ctrl.pending_accepts.push(entry);
            }
            continue;
        };

        let line_bytes: Vec<u8> = entry.buf.drain(..=nl_pos).collect();
        let leftover = entry.buf;
        if line_bytes.len() > MAX_RPC_LINE_BYTES {
            let _ = entry.stream.set_nonblocking(false);
            let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = write_resp(
                &mut entry.stream,
                &err_resp(Error::InvalidArgument(format!(
                    "rpc request exceeds {MAX_RPC_LINE_BYTES} byte limit"
                ))),
            );
            continue;
        }
        let line_str = match std::str::from_utf8(&line_bytes) {
            Ok(s) => s,
            Err(err) => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = write_resp(
                    &mut entry.stream,
                    &err_resp(Error::InvalidArgument(format!(
                        "malformed rpc utf-8: {err}"
                    ))),
                );
                continue;
            }
        };
        if line_str.trim().is_empty() {
            if !eof {
                ctrl.pending_accepts.push(PendingAccept {
                    stream: entry.stream,
                    buf: leftover,
                    accepted_at: Instant::now(),
                });
            }
            continue;
        }
        let req: DaemonRequest = match serde_json::from_str(line_str) {
            Ok(r) => r,
            Err(err) => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = write_resp(
                    &mut entry.stream,
                    &err_resp(Error::InvalidArgument(format!(
                        "malformed rpc request: {err}"
                    ))),
                );
                continue;
            }
        };

        match req {
            DaemonRequest::Subscribe {
                max_fps,
                max_width,
                max_height,
                quality,
                shm,
            } => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(5)));
                handle_subscribe_request(
                    entry.stream,
                    leftover,
                    max_fps,
                    max_width,
                    max_height,
                    quality,
                    shm,
                    state,
                    config,
                );
            }
            DaemonRequest::Ping => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                if write_resp(
                    &mut entry.stream,
                    &DaemonResponse::Ok {
                        data: json!({"ok": true}),
                    },
                ) && !leftover.is_empty()
                    && entry.stream.set_nonblocking(true).is_ok()
                {
                    ctrl.pending_accepts.push(PendingAccept {
                        stream: entry.stream,
                        buf: leftover,
                        accepted_at: Instant::now(),
                    });
                }
            }
            DaemonRequest::Status => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                let resp = build_status_response(state, config);
                if write_resp(&mut entry.stream, &resp)
                    && !leftover.is_empty()
                    && entry.stream.set_nonblocking(true).is_ok()
                {
                    ctrl.pending_accepts.push(PendingAccept {
                        stream: entry.stream,
                        buf: leftover,
                        accepted_at: Instant::now(),
                    });
                }
            }
            DaemonRequest::WindowAction {
                action: WindowOp::List,
                ..
            } => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                let resp = build_window_list_response(state);
                if write_resp(&mut entry.stream, &resp)
                    && !leftover.is_empty()
                    && entry.stream.set_nonblocking(true).is_ok()
                {
                    ctrl.pending_accepts.push(PendingAccept {
                        stream: entry.stream,
                        buf: leftover,
                        accepted_at: Instant::now(),
                    });
                }
            }
            DaemonRequest::Shutdown => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = write_resp(
                    &mut entry.stream,
                    &DaemonResponse::Ok {
                        data: json!({"ok": true, "stopping": true}),
                    },
                );
                ctrl.shutdown_requested = true;
            }
            other => {
                let _ = entry.stream.set_nonblocking(false);
                let _ = entry.stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = entry
                    .stream
                    .set_write_timeout(Some(Duration::from_secs(30)));
                if ctrl.queued_rpcs.len() < MAX_QUEUED_RPCS {
                    ctrl.queued_rpcs.push_back(QueuedRpc {
                        stream: entry.stream,
                        request: other,
                        leftover,
                    });
                } else {
                    let _ = entry.stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let _ = write_resp(
                        &mut entry.stream,
                        &err_resp(Error::Protocol("daemon busy; retry request".into())),
                    );
                }
            }
        }
    }
}

pub fn run(mut config: DaemonConfig) -> Result<()> {
    let mut display: Display<UnboxCompositor> = Display::new()
        .map_err(|err| Error::Protocol(format!("failed to create Wayland display: {err}")))?;
    let dh = display.handle();

    if config.paths.wayland_sock.exists() {
        let _ = fs::remove_file(&config.paths.wayland_sock);
    }
    let wl_listener =
        ListeningSocket::bind_absolute(config.paths.wayland_sock.clone()).map_err(|err| {
            Error::Protocol(format!(
                "failed to bind Wayland socket {}: {err}",
                config.paths.wayland_sock.display()
            ))
        })?;
    let _ = fs::set_permissions(
        &config.paths.wayland_sock,
        fs::Permissions::from_mode(0o600),
    );

    let mut state = match UnboxCompositor::new(dh, config.resolution, config.policy.gpu) {
        Ok(s) => s,
        Err(err) => {
            let _ = fs::remove_file(&config.paths.wayland_sock);
            return Err(err);
        }
    };
    state.watch.set_shm_dir(config.paths.work.clone());
    state.shot_seq = highest_existing_auto_shot_seq(&config.paths.shots);
    // Propagate effective GPU state so sandboxed apps never receive /dev/dri
    // when GLES failed and the compositor fell back to Pixman software rendering.
    if config.policy.gpu && !state.effective_gpu {
        config.policy.gpu = false;
    }
    let mut last_frame_tick = Instant::now();

    if config.policy.xwayland {
        if let Err(err) = state.start_xwayland(&config.paths.work) {
            let _ = fs::remove_file(&config.paths.wayland_sock);
            return Err(err);
        }
        let xwl_deadline = Instant::now() + Duration::from_secs(3);
        let init_ctrl = DaemonControl::none();
        while Instant::now() < xwl_deadline && !state.xwayland_ready && !state.xwayland_failed {
            pump_wayland(&mut display, &wl_listener, &mut state, &mut last_frame_tick);
            if state.xwayland_ready || state.xwayland_failed {
                break;
            }
            let rem = xwl_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(25));
            wait_wayland_or_timeout(
                &mut display,
                &wl_listener,
                &init_ctrl,
                &state,
                rem,
                &last_frame_tick,
                false,
            );
        }
        if !state.xwayland_ready {
            state.shutdown_xwayland();
            let _ = fs::remove_file(&config.paths.wayland_sock);
            return Err(Error::Protocol(
                "Xwayland did not become ready within 3s (is Xwayland installed and working?)"
                    .into(),
            ));
        }
    }

    // Bind `ctl_sock` only after compositor and optional Xwayland initialization
    // succeed so `session::start_named` never connects early to an unready socket.
    if config.paths.ctl_sock.exists() {
        let _ = fs::remove_file(&config.paths.ctl_sock);
    }
    let ctl_listener = match UnixListener::bind(&config.paths.ctl_sock) {
        Ok(l) => l,
        Err(source) => {
            state.shutdown_xwayland();
            let _ = fs::remove_file(&config.paths.wayland_sock);
            return Err(Error::Io {
                path: config.paths.ctl_sock.clone(),
                source,
            });
        }
    };
    if let Err(source) =
        fs::set_permissions(&config.paths.ctl_sock, fs::Permissions::from_mode(0o600))
    {
        state.shutdown_xwayland();
        let _ = fs::remove_file(&config.paths.ctl_sock);
        let _ = fs::remove_file(&config.paths.wayland_sock);
        return Err(Error::Io {
            path: config.paths.ctl_sock.clone(),
            source,
        });
    }
    if let Err(source) = ctl_listener.set_nonblocking(true) {
        state.shutdown_xwayland();
        let _ = fs::remove_file(&config.paths.ctl_sock);
        let _ = fs::remove_file(&config.paths.wayland_sock);
        return Err(Error::Io {
            path: config.paths.ctl_sock.clone(),
            source,
        });
    }

    let sigterm = SigtermFd::new().ok();
    let mut ctrl = DaemonControl::new(&ctl_listener, sigterm);
    let mut running = true;

    while running && !ctrl.shutdown_requested {
        pump_wayland(&mut display, &wl_listener, &mut state, &mut last_frame_tick);
        state.reap_children();
        ctrl.poll_signals();
        if ctrl.shutdown_requested {
            break;
        }

        if let Some(queued) = ctrl.queued_rpcs.pop_front() {
            if handle_rpc_connection(
                queued.stream,
                Some(queued.request),
                queued.leftover,
                &mut ctrl,
                &mut display,
                &wl_listener,
                &mut state,
                &mut config,
                &mut last_frame_tick,
            ) || ctrl.shutdown_requested
            {
                running = false;
            }
            continue;
        }

        if let Some(pending) = ctrl.pending_accepts.pop() {
            let _ = pending.stream.set_nonblocking(false);
            let _ = pending
                .stream
                .set_read_timeout(Some(Duration::from_secs(10)));
            let _ = pending
                .stream
                .set_write_timeout(Some(Duration::from_secs(30)));
            if handle_rpc_connection(
                pending.stream,
                None,
                pending.buf,
                &mut ctrl,
                &mut display,
                &wl_listener,
                &mut state,
                &mut config,
                &mut last_frame_tick,
            ) || ctrl.shutdown_requested
            {
                running = false;
            }
            continue;
        }

        match ctl_listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                if handle_rpc_connection(
                    stream,
                    None,
                    Vec::new(),
                    &mut ctrl,
                    &mut display,
                    &wl_listener,
                    &mut state,
                    &mut config,
                    &mut last_frame_tick,
                ) || ctrl.shutdown_requested
                {
                    running = false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let idle_wait = if state.watch.has_pending_writes() {
                    Duration::from_millis(16)
                } else if !state.windows.is_empty() || state.watch.has_subscribers() {
                    Duration::from_millis(50)
                } else {
                    Duration::from_millis(250)
                };
                wait_wayland_or_timeout(
                    &mut display,
                    &wl_listener,
                    &ctrl,
                    &state,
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

    state.watch.broadcast_shutdown();
    for child in &state.bg_children {
        kill_child_process_group(child.id(), Signal::KILL);
    }
    state.kill_all_children();
    state.shutdown_xwayland();
    crate::session::unregister_session(&config.session_id);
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
    ctrl: &DaemonControl<'_>,
    state: &UnboxCompositor,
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
    let xwayland_fd = state.xwayland_poll_fd();
    let watch_fds = state.watch.subscriber_fds();
    let mut fds = Vec::with_capacity(5 + watch_fds.len() + ctrl.pending_accepts.len());
    if let Some(ctl) = ctrl.ctl_listener {
        fds.push(PollFd::new(ctl, PollFlags::IN));
    }
    if let Some(ref sig) = ctrl.sigterm {
        fds.push(PollFd::new(sig, PollFlags::IN));
    }
    for pending in &ctrl.pending_accepts {
        fds.push(PollFd::new(&pending.stream, PollFlags::IN));
    }
    fds.push(PollFd::new(wl_listener, PollFlags::IN));
    fds.push(PollFd::new(&backend_fd, PollFlags::IN));
    if let Some(ref xwl) = xwayland_fd {
        fds.push(PollFd::new(xwl, PollFlags::IN));
    }
    for wfd in &watch_fds {
        fds.push(PollFd::new(wfd, PollFlags::IN));
    }
    let _ = poll(&mut fds, Some(&ts));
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
    state.dispatch_xwayland();
    let _ = display.dispatch_clients(state);
    if state.flush_watchers() {
        // Immediately deliver newly applied watch [CONTROL] inputs to clients
        // on the same tick instead of waiting for the next poll cycle.
        let _ = display.dispatch_clients(state);
        state.dispatch_xwayland();
    }
    if state.pointer_lock_hint_sent && state.pointer_constraint_kind() != Some("locked") {
        state.pointer_lock_hint_sent = false;
    }
    if last_frame_tick.elapsed() >= Duration::from_millis(16) {
        state.send_frames();
        *last_frame_tick = Instant::now();
    }
    let _ = display.flush_clients();
}

fn flush_frame_callbacks_now(
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    while let Ok(Some(stream)) = wl_listener.accept() {
        let _ = display.handle().insert_client(stream, new_client_data());
    }
    let _ = display.dispatch_clients(state);
    state.dispatch_xwayland();
    let _ = display.dispatch_clients(state);
    if state.flush_watchers() {
        let _ = display.dispatch_clients(state);
        state.dispatch_xwayland();
    }
    state.send_frames();
    *last_frame_tick = Instant::now();
    let _ = display.flush_clients();
}

/// Wake clients waiting on `wl_surface.frame` and settle any pending post-input
/// redraw before capturing a framebuffer, while staying near-instant when idle.
fn flush_and_settle_frame(
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    if state.windows.is_empty() {
        pump_for(
            Duration::from_millis(4),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
        return;
    }

    flush_frame_callbacks_now(display, wl_listener, state, last_frame_tick);
    let awaiting_post_input = state
        .last_input_at
        .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
        && state.frame_gen == state.last_input_frame_gen;
    let pending_cb = state.has_pending_frame_callbacks();

    if !awaiting_post_input && !pending_cb {
        pump_for(
            Duration::from_millis(16),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
        return;
    }

    let no_ctrl = DaemonControl::none();
    let start_gen = state.frame_gen;
    let deadline = Instant::now() + Duration::from_millis(120);
    let mut saw_commit = false;
    while Instant::now() < deadline {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        if state.frame_gen != start_gen {
            saw_commit = true;
            break;
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(16));
        wait_wayland_or_timeout(
            display,
            wl_listener,
            &no_ctrl,
            state,
            rem,
            last_frame_tick,
            true,
        );
    }

    if saw_commit {
        flush_frame_callbacks_now(display, wl_listener, state, last_frame_tick);
        let quiet_target = Duration::from_millis(24);
        let grace_deadline = Instant::now() + Duration::from_millis(48);
        let mut quiet_since = Instant::now();
        let mut seen_gen = state.frame_gen;
        while Instant::now() < grace_deadline {
            pump_wayland(display, wl_listener, state, last_frame_tick);
            if state.frame_gen != seen_gen {
                seen_gen = state.frame_gen;
                quiet_since = Instant::now();
            }
            if quiet_since.elapsed() >= quiet_target {
                break;
            }
            let rem = grace_deadline
                .saturating_duration_since(Instant::now())
                .min(quiet_target.saturating_sub(quiet_since.elapsed()))
                .min(Duration::from_millis(16));
            wait_wayland_or_timeout(
                display,
                wl_listener,
                &no_ctrl,
                state,
                rem,
                last_frame_tick,
                true,
            );
        }
    }
}

fn pump_for(
    duration: Duration,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let no_ctrl = DaemonControl::none();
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
            &no_ctrl,
            state,
            deadline.saturating_duration_since(now),
            last_frame_tick,
            !state.windows.is_empty(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn pump_for_with_ctl(
    duration: Duration,
    ctrl: &mut DaemonControl<'_>,
    config: &DaemonConfig,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let deadline = Instant::now() + duration;
    loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        service_ctl_during_wait(ctrl, state, config);
        if ctrl.shutdown_requested {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        wait_wayland_or_timeout(
            display,
            wl_listener,
            ctrl,
            state,
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50)),
            last_frame_tick,
            !state.windows.is_empty(),
        );
    }
}

enum CappedLine {
    Eof,
    Line(String),
    TooLarge,
    InvalidUtf8(std::str::Utf8Error),
}

fn read_rpc_line_capped<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<CappedLine> {
    buf.clear();
    let n = reader
        .by_ref()
        .take((max_bytes + 1) as u64)
        .read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(CappedLine::Eof);
    }
    if buf.len() > max_bytes {
        return Ok(CappedLine::TooLarge);
    }
    match std::str::from_utf8(buf) {
        Ok(s) => Ok(CappedLine::Line(s.to_owned())),
        Err(err) => Ok(CappedLine::InvalidUtf8(err)),
    }
}

/// Serve one or more newline-delimited RPC requests over a keep-alive connection.
/// Yields cleanly if another client connects on `ctl_listener` while idle, and
/// returns `true` if shutdown was requested.
#[allow(clippy::too_many_arguments)]
fn handle_rpc_connection(
    mut stream: UnixStream,
    mut initial_request: Option<DaemonRequest>,
    mut pending_bytes: Vec<u8>,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &mut DaemonConfig,
    last_frame_tick: &mut Instant,
) -> bool {
    let Ok(read_stream) = stream.try_clone() else {
        return false;
    };
    let mut reader = BufReader::new(read_stream);
    let mut line_buf = Vec::new();
    let mut last_activity = Instant::now();

    loop {
        ctrl.poll_signals();
        if ctrl.shutdown_requested {
            return true;
        }

        let request: DaemonRequest = if let Some(req) = initial_request.take() {
            last_activity = Instant::now();
            req
        } else if let Some(nl_pos) = pending_bytes.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = pending_bytes.drain(..=nl_pos).collect();
            last_activity = Instant::now();
            if line_bytes.len() > MAX_RPC_LINE_BYTES {
                let _ = write_resp(
                    &mut stream,
                    &err_resp(Error::InvalidArgument(format!(
                        "rpc request exceeds {MAX_RPC_LINE_BYTES} byte limit"
                    ))),
                );
                return false;
            }
            let line_str = match std::str::from_utf8(&line_bytes) {
                Ok(s) => s,
                Err(err) => {
                    if !write_resp(
                        &mut stream,
                        &err_resp(Error::InvalidArgument(format!(
                            "malformed rpc utf-8: {err}"
                        ))),
                    ) {
                        return false;
                    }
                    continue;
                }
            };
            if line_str.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(line_str) {
                Ok(req) => req,
                Err(err) => {
                    if !write_resp(
                        &mut stream,
                        &DaemonResponse::Err {
                            code: "invalid_args".into(),
                            message: format!("malformed rpc request: {err}"),
                            image_base64: None,
                            mime: None,
                        },
                    ) {
                        return false;
                    }
                    continue;
                }
            }
        } else {
            // If neither pending_bytes nor BufReader has a complete line, poll
            // the client fd alongside Wayland, watch, signal, and ctl_listener
            // fds so Wayland and watchers keep ticking while an MCP client is
            // idle and competing CLI clients are never starved.
            if reader.buffer().is_empty() {
                loop {
                    pump_wayland(display, wl_listener, state, last_frame_tick);
                    state.reap_children();
                    ctrl.poll_signals();
                    if ctrl.shutdown_requested {
                        return true;
                    }
                    if !ctrl.queued_rpcs.is_empty() || !ctrl.pending_accepts.is_empty() {
                        return false;
                    }
                    let cap_frame = !state.windows.is_empty();
                    let base_wait = if state.watch.has_pending_writes() {
                        Duration::from_millis(16)
                    } else if cap_frame {
                        Duration::from_millis(16).saturating_sub(last_frame_tick.elapsed())
                    } else if state.watch.has_subscribers() {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_millis(250)
                    };
                    let ts = poll_timeout(base_wait);
                    let _ = display.flush_clients();
                    let backend_fd = display.backend().poll_fd();
                    let xwl_fd = state.xwayland_poll_fd();
                    let watch_fds = state.watch.subscriber_fds();
                    let mut fds = Vec::with_capacity(6 + watch_fds.len());
                    fds.push(PollFd::new(reader.get_ref(), PollFlags::IN));
                    let ctl_idx = if let Some(ctl) = ctrl.ctl_listener {
                        fds.push(PollFd::new(ctl, PollFlags::IN));
                        Some(fds.len() - 1)
                    } else {
                        None
                    };
                    if let Some(ref sig) = ctrl.sigterm {
                        fds.push(PollFd::new(sig, PollFlags::IN));
                    }
                    fds.push(PollFd::new(wl_listener, PollFlags::IN));
                    fds.push(PollFd::new(&backend_fd, PollFlags::IN));
                    if let Some(ref xwl) = xwl_fd {
                        fds.push(PollFd::new(xwl, PollFlags::IN));
                    }
                    for wfd in &watch_fds {
                        fds.push(PollFd::new(wfd, PollFlags::IN));
                    }
                    let _ = poll(&mut fds, Some(&ts));
                    let client_ready = !fds[0].revents().is_empty();
                    let other_ctl_ready =
                        ctl_idx.is_some_and(|i| fds[i].revents().contains(PollFlags::IN));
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

            let prefix_len = pending_bytes.len();
            let remaining_cap = MAX_RPC_LINE_BYTES.saturating_sub(prefix_len);
            let line = match read_rpc_line_capped(&mut reader, &mut line_buf, remaining_cap) {
                Ok(CappedLine::Eof) | Err(_) => return false,
                Ok(CappedLine::TooLarge) => {
                    let _ = write_resp(
                        &mut stream,
                        &err_resp(Error::InvalidArgument(format!(
                            "rpc request exceeds {MAX_RPC_LINE_BYTES} byte limit"
                        ))),
                    );
                    return false;
                }
                Ok(CappedLine::InvalidUtf8(err)) => {
                    pending_bytes.clear();
                    if !write_resp(
                        &mut stream,
                        &err_resp(Error::InvalidArgument(format!(
                            "malformed rpc utf-8: {err}"
                        ))),
                    ) {
                        return false;
                    }
                    continue;
                }
                Ok(CappedLine::Line(s)) => {
                    if pending_bytes.is_empty() {
                        s
                    } else {
                        let mut combined = std::mem::take(&mut pending_bytes);
                        combined.extend_from_slice(s.as_bytes());
                        match String::from_utf8(combined) {
                            Ok(full) => full,
                            Err(err) => {
                                if !write_resp(
                                    &mut stream,
                                    &err_resp(Error::InvalidArgument(format!(
                                        "malformed rpc utf-8: {err}"
                                    ))),
                                ) {
                                    return false;
                                }
                                continue;
                            }
                        }
                    }
                }
            };
            last_activity = Instant::now();
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(&line) {
                Ok(req) => req,
                Err(err) => {
                    if !write_resp(
                        &mut stream,
                        &DaemonResponse::Err {
                            code: "invalid_args".into(),
                            message: format!("malformed rpc request: {err}"),
                            image_base64: None,
                            mime: None,
                        },
                    ) {
                        return false;
                    }
                    continue;
                }
            }
        };

        if let DaemonRequest::Subscribe {
            max_fps,
            max_width,
            max_height,
            quality,
            shm,
        } = request
        {
            let mut leftover = std::mem::take(&mut pending_bytes);
            leftover.extend_from_slice(reader.buffer());
            drop(reader);
            handle_subscribe_request(
                stream, leftover, max_fps, max_width, max_height, quality, shm, state, config,
            );
            return false;
        }

        let shutdown = matches!(request, DaemonRequest::Shutdown);
        let response = dispatch_rpc(
            request,
            ctrl,
            display,
            wl_listener,
            state,
            config,
            last_frame_tick,
        );
        if !write_resp(&mut stream, &response) || shutdown || ctrl.shutdown_requested {
            return shutdown || ctrl.shutdown_requested;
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
        image_base64: None,
        mime: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn err_resp_with_after(
    err: Error,
    after: AfterAction,
    region: Option<Rect>,
    fallback_full_when_unchanged: bool,
    grid: u32,
    config: &DaemonConfig,
    state: &mut UnboxCompositor,
) -> DaemonResponse {
    if after == AfterAction::None
        || (after == AfterAction::ChangedCrop && !fallback_full_when_unchanged)
    {
        return err_resp(err);
    }
    match attach_after_capture(
        json!({}),
        after,
        None,
        region,
        fallback_full_when_unchanged,
        0,
        grid,
        config,
        state,
    ) {
        DaemonResponse::Batch {
            data,
            image_base64,
            mime,
        } => {
            let mut message = err.to_string();
            if let Some(path) = data.get("shot_path").and_then(serde_json::Value::as_str) {
                message.push_str(&format!(" (shot: {path})"));
            }
            DaemonResponse::Err {
                code: err.code().into(),
                message,
                image_base64,
                mime,
            }
        }
        _ => err_resp(err),
    }
}

fn clamp_rect_to_screen(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    screen_w: u32,
    screen_h: u32,
) -> Option<Rect> {
    let x0 = i64::from(x);
    let y0 = i64::from(y);
    let x1 = x0.saturating_add(i64::from(width));
    let y1 = y0.saturating_add(i64::from(height));
    let sw = i64::from(screen_w);
    let sh = i64::from(screen_h);
    let cx0 = x0.clamp(0, sw);
    let cy0 = y0.clamp(0, sh);
    let cx1 = x1.clamp(0, sw);
    let cy1 = y1.clamp(0, sh);
    if cx1 <= cx0 || cy1 <= cy0 {
        return None;
    }
    Some(Rect {
        x: cx0 as i32,
        y: cy0 as i32,
        width: (cx1 - cx0) as u32,
        height: (cy1 - cy0) as u32,
    })
}

fn compute_screen_changed_box(
    before: Option<&crate::state::RenderedFrame>,
    state: &mut UnboxCompositor,
) -> Option<[u32; 4]> {
    let base = before?;
    let cur_w = state.resolution.width;
    let cur_h = state.resolution.height;
    let cur_after = state.render_screen_cached().ok()?;
    if base.width != cur_w || base.height != cur_h {
        return Some([0, 0, cur_w, cur_h]);
    }
    capture::diff_rgba_stats(&base.rgba, cur_after, cur_w, cur_h, 4).map(|s| s.bbox)
}

fn resolve_wait_after_region(
    region: Option<Rect>,
    window_id: Option<u64>,
    window_query: Option<&str>,
    state: &mut UnboxCompositor,
) -> Option<Rect> {
    let sw = state.resolution.width;
    let sh = state.resolution.height;
    region.and_then(|r| {
        if (window_id.is_some() || window_query.is_some())
            && let Ok(w) = state.resolve_window(window_id, window_query)
        {
            clamp_rect_to_screen(
                r.x.saturating_add(w.x),
                r.y.saturating_add(w.y),
                r.width,
                r.height,
                sw,
                sh,
            )
        } else {
            clamp_rect_to_screen(r.x, r.y, r.width, r.height, sw, sh)
        }
    })
}

fn resolve_wait_after_changed_box(
    changed_box: Option<[u32; 4]>,
    window_id: Option<u64>,
    window_query: Option<&str>,
    state: &mut UnboxCompositor,
) -> Option<[u32; 4]> {
    let sw = state.resolution.width;
    let sh = state.resolution.height;
    changed_box.and_then(|[bx, by, bw, bh]| {
        if (window_id.is_some() || window_query.is_some())
            && let Ok(w) = state.resolve_window(window_id, window_query)
        {
            let sx = i64::from(bx).saturating_add(i64::from(w.x));
            let sy = i64::from(by).saturating_add(i64::from(w.y));
            let clamped = clamp_rect_to_screen(
                sx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                sy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                bw,
                bh,
                sw,
                sh,
            )?;
            Some([
                clamped.x as u32,
                clamped.y as u32,
                clamped.width,
                clamped.height,
            ])
        } else {
            let clamped = clamp_rect_to_screen(bx as i32, by as i32, bw, bh, sw, sh)?;
            Some([
                clamped.x as u32,
                clamped.y as u32,
                clamped.width,
                clamped.height,
            ])
        }
    })
}

fn is_mutating_agent_request(req: &DaemonRequest) -> bool {
    match req {
        DaemonRequest::Pointer { .. }
        | DaemonRequest::Keyboard { .. }
        | DaemonRequest::Batch { .. }
        | DaemonRequest::Exec { .. }
        | DaemonRequest::ClipboardWrite { .. }
        | DaemonRequest::ClipboardClear
        | DaemonRequest::Resize { .. } => true,
        DaemonRequest::WindowAction { action, .. } => !matches!(action, WindowOp::List),
        DaemonRequest::Ping
        | DaemonRequest::Status
        | DaemonRequest::Screenshot { .. }
        | DaemonRequest::ClipboardRead { .. }
        | DaemonRequest::ClipboardMimes
        | DaemonRequest::Wait { .. }
        | DaemonRequest::Assert(_)
        | DaemonRequest::Subscribe { .. }
        | DaemonRequest::RequestAccess { .. }
        | DaemonRequest::RequestHuman { .. }
        | DaemonRequest::Shutdown => false,
    }
}

/// While a human holds interactive `[CONTROL]` in `unbox watch`, pump Wayland
/// and watcher sockets smoothly until they release control (or `max_wait`
/// elapses) so agent RPCs never fight the human's cursor or keyboard.
#[allow(clippy::too_many_arguments)]
fn wait_until_human_releases_control(
    ctrl: &mut DaemonControl<'_>,
    config: &DaemonConfig,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
    max_wait: Duration,
) -> bool {
    let deadline = Instant::now() + max_wait;
    while state.watch.has_active_controller()
        && Instant::now() < deadline
        && !ctrl.shutdown_requested
    {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        service_ctl_during_wait(ctrl, state, config);
        if !state.watch.has_active_controller() || ctrl.shutdown_requested {
            return !state.watch.has_active_controller();
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        wait_wayland_or_timeout(
            display,
            wl_listener,
            ctrl,
            state,
            rem,
            last_frame_tick,
            !state.windows.is_empty() || state.watch.has_subscribers(),
        );
    }
    !state.watch.has_active_controller()
}

fn spawn_desktop_notification(session_id: &str, reason: &str) {
    if std::env::var_os("UNBOX_NO_NOTIFY").is_some() {
        return;
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        return;
    }
    let title = "UnBox needs your help".to_string();
    let body = format!("{reason}\nOpen: unbox watch --session {session_id}");
    let _ = thread::Builder::new()
        .name("unbox-notify".into())
        .spawn(move || {
            let _ = Command::new("notify-send")
                .args(["-u", "critical", "-a", "UnBox", &title, &body])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
}

#[allow(clippy::too_many_arguments)]
fn dispatch_rpc(
    req: DaemonRequest,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &mut DaemonConfig,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    pump_wayland(display, wl_listener, state, last_frame_tick);
    if is_mutating_agent_request(&req) && state.watch.has_active_controller() {
        let released = wait_until_human_releases_control(
            ctrl,
            config,
            display,
            wl_listener,
            state,
            last_frame_tick,
            Duration::from_secs(120),
        );
        flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
        let msg = if released {
            "user took manual [CONTROL] in unbox watch and released it; action was skipped so inspect the attached current screenshot before continuing".into()
        } else {
            "user still holds manual [CONTROL] in unbox watch; wait before sending mutating actions"
                .into()
        };
        return err_resp_with_after(
            Error::HumanInControl(msg),
            AfterAction::Thumbnail,
            None,
            true,
            100,
            config,
            state,
        );
    }
    dispatch_rpc_inner(
        req,
        ctrl,
        display,
        wl_listener,
        state,
        config,
        last_frame_tick,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch_rpc_inner(
    req: DaemonRequest,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &mut DaemonConfig,
    last_frame_tick: &mut Instant,
    skip_encode: bool,
) -> DaemonResponse {
    pump_wayland(display, wl_listener, state, last_frame_tick);

    match req {
        DaemonRequest::Ping => DaemonResponse::Ok {
            data: json!({"ok": true}),
        },
        DaemonRequest::Status => build_status_response(state, config),
        DaemonRequest::Resize { width, height } => match Resolution::new(width, height) {
            Ok(res) => {
                state.resize_output(res);
                state.emit_event(AgentEventKind::Resize { width, height });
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
        } => {
            if !regions.is_empty()
                && (region.is_some() || window_id.is_some() || window_query.is_some())
            {
                return err_resp(Error::InvalidArgument(
                    "regions is mutually exclusive with region and window".into(),
                ));
            }
            let target_id = match (window_id, window_query.as_deref()) {
                (Some(id), _) => Some(id),
                (None, Some(q)) => match state.resolve_window(None, Some(q)) {
                    Ok(info) => Some(info.id),
                    Err(err) => return err_resp(err),
                },
                (None, None) => None,
            };
            flush_and_settle_frame(display, wl_listener, state, last_frame_tick);

            let pointer_xy = [
                state.pointer_pos.x.round() as i32,
                state.pointer_pos.y.round() as i32,
            ];
            let pointer_constraint = state.pointer_constraint_kind();
            let pointer_locked = pointer_constraint == Some("locked");
            let reported_pointer = (!pointer_locked).then_some(pointer_xy);
            let draw_cursor_overlay = cursor && !pointer_locked;
            let cache_key = ShotCacheKey {
                frame_gen: state.frame_gen,
                window_id: target_id,
                region,
                format,
                quality,
                scale_bits: scale.to_bits(),
                grid,
                mark: mark.clone(),
                cursor: if draw_cursor_overlay {
                    Some(pointer_xy)
                } else {
                    None
                },
                has_save_path: save_path.is_some(),
            };

            if if_changed
                && sample.is_empty()
                && regions.is_empty()
                && find_color.is_none()
                && save_path.is_none()
                && state.last_shot_key.as_ref() == Some(&cache_key)
                && let Some(prev_hash) = state.last_frame_hash.as_deref()
            {
                let mut skipped = json!({
                    "width": state.last_shot_dims.0,
                    "height": state.last_shot_dims.1,
                    "origin": state.last_shot_origin,
                    "frame": if target_id.is_some() { "window" } else { "screen" },
                    "format": format,
                    "bytes": state.last_shot_bytes,
                    "sha256": prev_hash,
                    "frame_age_ms": state.frame_age_ms(),
                    "unchanged": true,
                    "skipped": true,
                });
                if let Some(obj) = skipped.as_object_mut() {
                    if let Some(ptr) = reported_pointer {
                        obj.insert("pointer".into(), json!(ptr));
                    }
                    if let Some(c) = pointer_constraint {
                        obj.insert("pointer_constraint".into(), json!(c));
                    }
                }
                return DaemonResponse::Ok { data: skipped };
            }

            let rendered = match state.render_rgba(target_id) {
                Ok(v) => v,
                Err(err) => return err_resp(err),
            };
            let resolved_origin = region
                .map(|r| [rendered.origin[0] + r.x, rendered.origin[1] + r.y])
                .unwrap_or(rendered.origin);

            // Sample RGB hex colors BEFORE drawing grid/mark overlays so colors are exact.
            // Coordinates are screen-absolute when `window` is unset (matching `grid`
            // and `cursor`) and window-relative when `window` is set.
            let samples = if sample.is_empty() {
                None
            } else {
                match capture::sample_rgba(&rendered.rgba, rendered.width, rendered.height, &sample)
                {
                    Ok(colors) => Some(colors),
                    Err(err) => return err_resp(err),
                }
            };

            // Optional pure-Rust O(1)-memory color search BEFORE drawing overlays.
            let color_match = if let Some(ref query) = find_color {
                let res = if let Some(r) = region {
                    crop_rgba_region(&rendered.rgba, rendered.width, rendered.height, r).and_then(
                        |buf| {
                            capture::find_color_rgba(
                                &buf,
                                r.width,
                                r.height,
                                resolved_origin,
                                &query.hex,
                                query.tolerance,
                            )
                        },
                    )
                } else {
                    capture::find_color_rgba(
                        &rendered.rgba,
                        rendered.width,
                        rendered.height,
                        resolved_origin,
                        &query.hex,
                        query.tolerance,
                    )
                };
                match res {
                    Ok(cm) => Some(cm),
                    Err(err) => return err_resp(err),
                }
            } else {
                None
            };

            // Multi-region contact-sheet capture path (1..=8 screen crops in one turn).
            if !regions.is_empty() {
                state.record_observed_frame(
                    target_id,
                    rendered.width,
                    rendered.height,
                    &rendered.rgba,
                );
                let (encoded, region_metas) = match capture::process_regions_rgba(
                    &rendered.rgba,
                    rendered.width,
                    rendered.height,
                    &regions,
                    scale,
                    format,
                    quality,
                    grid,
                ) {
                    Ok(v) => v,
                    Err(err) => return err_resp(err),
                };
                let is_auto_save = save_path.is_none() && !no_image;
                let auto_save_name = if is_auto_save {
                    Some(next_auto_shot_name(state, config, format))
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
                    if custom_save {
                        if let Some(parent) = out_path.parent()
                            && let Err(source) = fs::create_dir_all(parent)
                        {
                            return err_resp(Error::Io {
                                path: parent.to_path_buf(),
                                source,
                            });
                        }
                        if let Err(source) = fs::write(&out_path, &encoded.bytes) {
                            return err_resp(Error::Io {
                                path: out_path,
                                source,
                            });
                        }
                        Some(out_path.display().to_string())
                    } else if fs::write(&out_path, &encoded.bytes).is_ok() {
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
                    origin: [0, 0],
                    frame: "regions".to_string(),
                    format,
                    bytes: encoded.bytes.len(),
                    sha256: encoded.sha256,
                    unchanged: false,
                    pointer: reported_pointer,
                    pointer_constraint: pointer_constraint.map(str::to_string),
                    pointer_lock_hint: state
                        .take_pointer_lock_hint(pointer_constraint)
                        .map(str::to_string),
                    frame_age_ms: Some(state.frame_age_ms()),
                    path: saved,
                    samples,
                    regions: Some(region_metas),
                    color_match,
                };
                state.emit_event(AgentEventKind::Screenshot {
                    frame: "regions".to_string(),
                    width: encoded.width,
                    height: encoded.height,
                });
                return if no_image || skip_encode {
                    DaemonResponse::Ok {
                        data: serde_json::to_value(meta).unwrap_or_else(|_| json!({"ok": true})),
                    }
                } else {
                    let data_base64 =
                        base64::engine::general_purpose::STANDARD.encode(&encoded.bytes);
                    DaemonResponse::Image {
                        meta: Box::new(meta),
                        data_base64,
                        mime: format.mime().to_string(),
                    }
                };
            }

            // Bypass PNG/JPEG encoding completely for pure metadata/sample probes
            // and intermediate batch screenshots that are neither saved nor returned.
            let bypass_encode =
                (no_image && save_path.is_none()) || (skip_encode && save_path.is_none());
            if bypass_encode {
                let (out_w, out_h) = match region {
                    Some(r) => {
                        if r.x < 0
                            || r.y < 0
                            || r.width == 0
                            || r.height == 0
                            || (r.x as u32)
                                .checked_add(r.width)
                                .is_none_or(|end| end > rendered.width)
                            || (r.y as u32)
                                .checked_add(r.height)
                                .is_none_or(|end| end > rendered.height)
                        {
                            return err_resp(Error::InvalidArgument(format!(
                                "region [{}, {}, {}, {}] outside image {}x{}",
                                r.x, r.y, r.width, r.height, rendered.width, rendered.height
                            )));
                        }
                        (r.width, r.height)
                    }
                    None => (rendered.width, rendered.height),
                };
                state.record_observed_frame(
                    target_id,
                    rendered.width,
                    rendered.height,
                    &rendered.rgba,
                );
                let unchanged = state
                    .last_shot_key
                    .as_ref()
                    .is_some_and(|k| k.frame_gen == state.frame_gen && k.window_id == target_id);
                let sha256 = if unchanged {
                    state
                        .last_frame_hash
                        .clone()
                        .unwrap_or_else(|| format!("gen-{:016x}", state.frame_gen))
                } else {
                    format!("gen-{:016x}", state.frame_gen)
                };
                let meta = ScreenshotMeta {
                    width: out_w,
                    height: out_h,
                    origin: resolved_origin,
                    frame: rendered.frame.to_string(),
                    format,
                    bytes: 0,
                    sha256,
                    unchanged,
                    pointer: reported_pointer,
                    pointer_constraint: pointer_constraint.map(str::to_string),
                    pointer_lock_hint: state
                        .take_pointer_lock_hint(pointer_constraint)
                        .map(str::to_string),
                    frame_age_ms: Some(state.frame_age_ms()),
                    path: None,
                    samples,
                    regions: None,
                    color_match,
                };
                return DaemonResponse::Ok {
                    data: serde_json::to_value(meta).unwrap_or_else(|_| json!({"ok": true})),
                };
            }

            let resolved_mark = match mark {
                None => None,
                Some(MarkSpec::Point(pt)) => Some(pt),
                Some(MarkSpec::Last(tag)) => {
                    if !tag.eq_ignore_ascii_case("last") {
                        return err_resp(Error::InvalidArgument(format!(
                            "mark string must be 'last', got '{tag}'"
                        )));
                    }
                    state.last_click_pos.and_then(|[lx, ly]| {
                        let mx = lx - rendered.origin[0];
                        let my = ly - rendered.origin[1];
                        (mx >= 0
                            && my >= 0
                            && mx < rendered.width as i32
                            && my < rendered.height as i32)
                            .then_some([mx, my])
                    })
                }
            };

            // Suppress the compositor cursor overlay when a Wayland client holds
            // an active pointer lock so callers are not misled by the frozen
            // pre-lock logical coordinate instead of the client's own cursor.
            let cursor_overlay = if draw_cursor_overlay {
                Some(capture::CursorOverlay {
                    x: pointer_xy[0] - resolved_origin[0],
                    y: pointer_xy[1] - resolved_origin[1],
                    label_x: pointer_xy[0],
                    label_y: pointer_xy[1],
                })
            } else {
                None
            };

            // Record the raw pre-overlay framebuffer so `wait {kind: "change",
            // since_last_shot: true}` can detect transitions that completed
            // between this capture and the follow-up wait call.
            state.record_observed_frame(target_id, rendered.width, rendered.height, &rendered.rgba);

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
                cursor_overlay,
            ) {
                Ok(enc) => enc,
                Err(err) => return err_resp(err),
            };
            let unchanged = state
                .last_frame_hash
                .as_deref()
                .is_some_and(|prev| prev == encoded.sha256)
                && state.last_shot_key.as_ref().is_some_and(|k| {
                    k.window_id == cache_key.window_id
                        && k.region == cache_key.region
                        && k.format == cache_key.format
                        && k.quality == cache_key.quality
                        && k.scale_bits == cache_key.scale_bits
                        && k.grid == cache_key.grid
                        && k.mark == cache_key.mark
                        && k.cursor == cache_key.cursor
                });
            state.last_frame_hash = Some(encoded.sha256.clone());
            state.last_shot_key = Some(cache_key);
            state.last_shot_bytes = encoded.bytes.len();
            state.last_shot_dims = (encoded.width, encoded.height);
            state.last_shot_origin = resolved_origin;

            if if_changed && unchanged && save_path.is_none() {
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
                Some(next_auto_shot_name(state, config, format))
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
                if custom_save {
                    if let Some(parent) = out_path.parent()
                        && let Err(source) = fs::create_dir_all(parent)
                    {
                        return err_resp(Error::Io {
                            path: parent.to_path_buf(),
                            source,
                        });
                    }
                    if let Err(source) = fs::write(&out_path, &encoded.bytes) {
                        return err_resp(Error::Io {
                            path: out_path,
                            source,
                        });
                    }
                    Some(out_path.display().to_string())
                } else if fs::write(&out_path, &encoded.bytes).is_ok() {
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
                pointer: reported_pointer,
                pointer_constraint: pointer_constraint.map(str::to_string),
                pointer_lock_hint: state
                    .take_pointer_lock_hint(pointer_constraint)
                    .map(str::to_string),
                frame_age_ms: Some(state.frame_age_ms()),
                path: saved,
                samples,
                regions: None,
                color_match,
            };
            state.emit_event(AgentEventKind::Screenshot {
                frame: rendered.frame.to_string(),
                width: encoded.width,
                height: encoded.height,
            });

            if no_image || skip_encode {
                DaemonResponse::Ok {
                    data: serde_json::to_value(meta).unwrap_or_else(|_| json!({"ok": true})),
                }
            } else {
                let data_base64 = base64::engine::general_purpose::STANDARD.encode(&encoded.bytes);
                DaemonResponse::Image {
                    meta: Box::new(meta),
                    data_base64,
                    mime: format.mime().to_string(),
                }
            }
        }
        DaemonRequest::Pointer {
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
            button,
            count,
            hover_ms,
            hold_ms,
            duration_ms,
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
        } => handle_pointer(
            action,
            x,
            y,
            dx,
            dy,
            steps,
            to_x,
            to_y,
            &points,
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
            config,
            ctrl,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Keyboard {
            action,
            text,
            text_file,
            key,
            combo,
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
        } => handle_keyboard(
            action,
            text.as_deref(),
            text_file.as_deref(),
            key.as_deref(),
            combo.as_deref(),
            x,
            y,
            window_id,
            window_query.as_deref(),
            delay_ms,
            hold_ms,
            method.as_deref(),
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
            config,
            ctrl,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::ClipboardWrite { text, entries } => {
            let mut decoded: Vec<(String, Vec<u8>)> = Vec::new();
            let mut total_bytes = 0usize;
            for entry in entries {
                let raw = match base64::engine::general_purpose::STANDARD
                    .decode(entry.data_base64.trim())
                {
                    Ok(b) => b,
                    Err(err) => {
                        return err_resp(Error::InvalidArgument(format!(
                            "invalid clipboard base64 for '{}': {err}",
                            entry.mime
                        )));
                    }
                };
                total_bytes = total_bytes.saturating_add(raw.len());
                if total_bytes > crate::state::MAX_CLIPBOARD_BYTES {
                    return err_resp(Error::InvalidArgument(format!(
                        "clipboard payload exceeds {} byte limit",
                        crate::state::MAX_CLIPBOARD_BYTES
                    )));
                }
                decoded.push((entry.mime, raw));
            }
            if let Some(t) = text {
                let bytes = t.into_bytes();
                total_bytes = total_bytes.saturating_add(bytes.len());
                if total_bytes > crate::state::MAX_CLIPBOARD_BYTES {
                    return err_resp(Error::InvalidArgument(format!(
                        "clipboard payload exceeds {} byte limit",
                        crate::state::MAX_CLIPBOARD_BYTES
                    )));
                }
                decoded.push(("text/plain;charset=utf-8".to_string(), bytes));
            }
            match state.set_clipboard_entries(decoded) {
                Ok(mimes) => {
                    state.emit_event(AgentEventKind::Clipboard {
                        action: "write".into(),
                        bytes: total_bytes,
                    });
                    pump_wayland(display, wl_listener, state, last_frame_tick);
                    DaemonResponse::Ok {
                        data: json!({"ok": true, "bytes": total_bytes, "mimes": mimes}),
                    }
                }
                Err(err) => err_resp(err),
            }
        }
        DaemonRequest::ClipboardRead {
            mime,
            save_name,
            encoding,
        } => handle_clipboard_read(
            mime.as_deref(),
            save_name.as_deref(),
            encoding.as_deref(),
            config,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::ClipboardMimes => {
            let (mimes, owner) = state.clipboard_mimes();
            DaemonResponse::Ok {
                data: json!({"ok": true, "mimes": mimes, "owner": owner}),
            }
        }
        DaemonRequest::ClipboardClear => {
            state.clear_clipboard();
            state.emit_event(AgentEventKind::Clipboard {
                action: "clear".into(),
                bytes: 0,
            });
            pump_wayland(display, wl_listener, state, last_frame_tick);
            DaemonResponse::Ok {
                data: json!({"ok": true, "cleared": true}),
            }
        }
        DaemonRequest::Exec {
            command,
            background,
            timeout_ms,
            cwd,
            wait_window_ms,
            maximize,
            after,
            grid,
        } => handle_exec(
            command,
            background,
            timeout_ms,
            cwd,
            wait_window_ms,
            maximize,
            after,
            grid,
            config,
            ctrl,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Wait {
            kind,
            window_id,
            window_query,
            region,
            timeout_ms,
            quiet_ms,
            ms,
            min_change_pct,
            max_change_pct,
            since_last_shot,
            wait_ms,
            after,
            crop_pad,
            grid,
        } => handle_wait(
            kind,
            window_id,
            window_query.as_deref(),
            region,
            timeout_ms,
            quiet_ms,
            ms,
            min_change_pct,
            max_change_pct,
            since_last_shot,
            wait_ms,
            after,
            crop_pad,
            grid,
            config,
            ctrl,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Assert(spec) => handle_assert(&spec, state, config),
        DaemonRequest::Batch {
            steps,
            step_delay_ms,
            compact,
            continue_on_error,
            after,
            grid,
        } => handle_batch(
            steps,
            step_delay_ms,
            compact,
            continue_on_error,
            after,
            grid,
            ctrl,
            display,
            wl_listener,
            state,
            config,
            last_frame_tick,
        ),
        DaemonRequest::RequestHuman {
            reason,
            timeout_ms,
            after,
            grid,
        } => handle_request_human(
            reason,
            timeout_ms,
            after,
            grid,
            config,
            ctrl,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Subscribe { .. } => err_resp(Error::InvalidArgument(
            "subscribe cannot be nested inside another request".into(),
        )),
        DaemonRequest::RequestAccess {
            reason,
            net,
            mounts,
        } => handle_request_access(
            reason,
            net,
            mounts,
            config,
            ctrl,
            display,
            wl_listener,
            state,
            last_frame_tick,
        ),
        DaemonRequest::Shutdown => DaemonResponse::Ok {
            data: json!({"ok": true, "stopping": true}),
        },
    }
}

fn release_batch_held_inputs(
    held_keys: bool,
    held_buttons: bool,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let mut released = false;
    if held_keys && !state.pressed_evdev.is_empty() {
        state.release_all_keys();
        released = true;
    }
    if held_buttons && !state.pressed_buttons.is_empty() {
        state.release_all_pointer_buttons();
        released = true;
    }
    if released {
        pump_wayland(display, wl_listener, state, last_frame_tick);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_batch(
    steps: Vec<BatchStep>,
    step_delay_ms: u64,
    compact: bool,
    continue_on_error: bool,
    batch_after: AfterAction,
    batch_grid: u32,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    config: &mut DaemonConfig,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if steps.is_empty() || steps.len() > 500 {
        return err_resp(Error::InvalidArgument(
            "batch requires 1 to 500 steps".into(),
        ));
    }
    if batch_after == AfterAction::RegionCrop {
        return err_resp(Error::InvalidArgument(
            "batch does not support after='region_crop' (use 'thumbnail', 'full', or 'changed_crop')"
                .into(),
        ));
    }
    let delay = step_delay_ms.min(2000);
    let total_steps = steps.len();
    let batch_before_frame = (batch_after == AfterAction::ChangedCrop)
        .then(|| state.render_rgba(None).ok())
        .flatten();

    // Only skip encoding an intermediate unsaved Screenshot when a later step
    // (or batch_after) is guaranteed to produce an image on success. Do not
    // count conditional `ChangedCrop` steps (which return no image when
    // unchanged) or skip under `continue_on_error` when `batch_after == None`.
    let last_guaranteed_image_idx = steps.iter().rposition(|s| {
        matches!(
            s.request,
            DaemonRequest::Screenshot {
                no_image: false,
                ..
            } | DaemonRequest::Pointer {
                after: AfterAction::RegionCrop | AfterAction::Full | AfterAction::Thumbnail,
                ..
            } | DaemonRequest::Keyboard {
                after: AfterAction::RegionCrop | AfterAction::Full | AfterAction::Thumbnail,
                ..
            } | DaemonRequest::Wait {
                after: AfterAction::RegionCrop | AfterAction::Full | AfterAction::Thumbnail,
                ..
            } | DaemonRequest::Exec {
                after: AfterAction::Full | AfterAction::Thumbnail,
                ..
            }
        )
    });

    let mut results = Vec::new();
    let mut trace: Vec<String> = Vec::with_capacity(total_steps);
    let mut failed_steps = 0usize;
    let mut last_screenshot_meta: Option<serde_json::Value> = None;
    let mut last_image: Option<(String, String)> = None;
    let mut batch_held_keys = false;
    let mut batch_held_buttons = false;

    for (idx, step) in steps.into_iter().enumerate() {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        service_ctl_during_wait(ctrl, state, config);
        if ctrl.shutdown_requested {
            release_batch_held_inputs(
                batch_held_keys,
                batch_held_buttons,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            return err_resp(Error::Protocol("daemon shutting down during batch".into()));
        }
        if state.watch.has_active_controller() {
            release_batch_held_inputs(
                batch_held_keys,
                batch_held_buttons,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            let released = wait_until_human_releases_control(
                ctrl,
                config,
                display,
                wl_listener,
                state,
                last_frame_tick,
                Duration::from_secs(120),
            );
            flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
            let reason = if released {
                "human_in_control: user took manual [CONTROL] in unbox watch and released it; remaining batch steps were skipped so inspect the attached current screenshot before continuing"
            } else {
                "human_in_control: user still holds manual [CONTROL] in unbox watch"
            };
            let mut report = json!({
                "ok": false,
                "interrupted_before_step": idx,
                "completed_steps": idx,
                "error": reason,
                "trace": trace,
            });
            let mut final_img = None;
            let mut final_mime = None;
            let cap_mode = if batch_after != AfterAction::None {
                batch_after
            } else {
                AfterAction::Thumbnail
            };
            let cap_grid = if batch_grid > 0 { batch_grid } else { 100 };
            let cbox = if cap_mode == AfterAction::ChangedCrop {
                compute_screen_changed_box(batch_before_frame.as_ref(), state)
            } else {
                None
            };
            if let DaemonResponse::Batch {
                data: cap_meta,
                image_base64: cap_b64,
                mime: cap_mime,
            } = attach_after_capture(
                json!({}),
                cap_mode,
                cbox,
                None,
                true,
                24,
                cap_grid,
                config,
                state,
            ) {
                if let Some(path) = cap_meta.get("shot_path")
                    && let Some(obj) = report.as_object_mut()
                {
                    obj.insert("shot_path".into(), path.clone());
                }
                final_img = cap_b64;
                final_mime = cap_mime;
            }
            return DaemonResponse::Err {
                code: "human_in_control".into(),
                message: serde_json::to_string(&report).unwrap_or_else(|_| reason.into()),
                image_base64: final_img,
                mime: final_mime,
            };
        }

        let BatchStep {
            label,
            tool,
            request,
        } = step;
        if matches!(
            request,
            DaemonRequest::Batch { .. }
                | DaemonRequest::Shutdown
                | DaemonRequest::Subscribe { .. }
                | DaemonRequest::RequestAccess { .. }
                | DaemonRequest::RequestHuman { .. }
        ) {
            release_batch_held_inputs(
                batch_held_keys,
                batch_held_buttons,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            return err_resp(Error::InvalidArgument(format!(
                "step {idx} unsupported request in batch"
            )));
        }
        match &request {
            DaemonRequest::Keyboard {
                action: KeyOp::Down,
                ..
            } => {
                batch_held_keys = true;
            }
            DaemonRequest::Keyboard {
                action: KeyOp::ReleaseAll,
                ..
            } => {
                batch_held_keys = false;
            }
            DaemonRequest::Pointer {
                action: PointerOp::Down,
                ..
            } => {
                batch_held_buttons = true;
            }
            _ => {}
        }
        state.emit_event(AgentEventKind::BatchStep {
            step: idx + 1,
            total: total_steps,
            tool: tool.clone(),
            label: label.clone(),
        });
        let will_have_later_image = batch_after != AfterAction::None
            || (!continue_on_error && last_guaranteed_image_idx.is_some_and(|last| idx < last));
        let skip_encode = matches!(
            request,
            DaemonRequest::Screenshot {
                save_path: None,
                ..
            }
        ) && will_have_later_image;

        let resp = dispatch_rpc_inner(
            request,
            ctrl,
            display,
            wl_listener,
            state,
            config,
            last_frame_tick,
            skip_encode,
        );
        match resp {
            DaemonResponse::Ok { data } => {
                if tool == "screenshot" {
                    last_screenshot_meta = Some(data.clone());
                }
                trace.push(format_batch_trace(idx, &tool, label.as_deref(), &data));
                let keep = !compact
                    || matches!(tool.as_str(), "exec" | "clipboard" | "windows")
                    || data.get("samples").is_some()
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
                trace.push(format_batch_trace(idx, &tool, label.as_deref(), &data));
                last_image = Some((data_base64, mime));
                let keep = !compact || data.get("samples").is_some();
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
            DaemonResponse::Batch {
                data,
                image_base64,
                mime,
            } => {
                if let (Some(b64), Some(m)) = (image_base64, mime) {
                    last_image = Some((b64, m));
                }
                if data.get("shot_path").is_some() || data.get("crop_rect").is_some() {
                    last_screenshot_meta = Some(data.clone());
                }
                trace.push(format_batch_trace(idx, &tool, label.as_deref(), &data));
                let keep = !compact
                    || matches!(tool.as_str(), "exec" | "clipboard" | "windows")
                    || (data.get("changed").is_some() && data.get("shot_path").is_none());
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
            DaemonResponse::Err {
                code,
                message,
                image_base64,
                mime,
            } => {
                let err_text = if message.starts_with(&format!("{code}:")) {
                    message
                } else {
                    format!("{code}: {message}")
                };
                if continue_on_error {
                    if let (Some(b64), Some(m)) = (image_base64, mime) {
                        last_image = Some((b64, m));
                    }
                    failed_steps += 1;
                    let lbl_tag = label
                        .as_deref()
                        .map(|l| format!("[{l}]"))
                        .unwrap_or_default();
                    trace.push(format!("{idx}:{tool}{lbl_tag}(err:{code})"));
                    let mut entry = json!({
                        "step": idx,
                        "tool": tool,
                        "ok": false,
                        "error": err_text,
                    });
                    if let Some(lbl) = label
                        && let Some(obj) = entry.as_object_mut()
                    {
                        obj.insert("label".into(), json!(lbl));
                    }
                    results.push(entry);
                } else {
                    release_batch_held_inputs(
                        batch_held_keys,
                        batch_held_buttons,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                    let mut report = json!({
                        "ok": false,
                        "failed_step": idx,
                        "completed_steps": idx,
                        "tool": tool,
                        "error": err_text,
                        "trace": trace,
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
                    let mut final_img = image_base64;
                    let mut final_mime = mime;
                    if final_img.is_none() && batch_after != AfterAction::None {
                        flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
                        let cbox = if batch_after == AfterAction::ChangedCrop {
                            compute_screen_changed_box(batch_before_frame.as_ref(), state)
                        } else {
                            None
                        };
                        if let DaemonResponse::Batch {
                            data: cap_meta,
                            image_base64: cap_b64,
                            mime: cap_mime,
                        } = attach_after_capture(
                            json!({}),
                            batch_after,
                            cbox,
                            None,
                            true,
                            24,
                            batch_grid,
                            config,
                            state,
                        ) {
                            if let Some(path) = cap_meta.get("shot_path")
                                && let Some(obj) = report.as_object_mut()
                            {
                                obj.insert("shot_path".into(), path.clone());
                            }
                            final_img = cap_b64;
                            final_mime = cap_mime;
                        }
                    }
                    return DaemonResponse::Err {
                        code,
                        message: serde_json::to_string(&report).unwrap_or(err_text),
                        image_base64: final_img,
                        mime: final_mime,
                    };
                }
            }
        }

        if delay > 0 && idx + 1 < total_steps {
            pump_for_with_ctl(
                Duration::from_millis(delay),
                ctrl,
                config,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        }
    }

    let ok = failed_steps == 0;
    let summary = if compact {
        let mut obj = json!({
            "ok": ok,
            "completed_steps": total_steps - failed_steps,
            "total_steps": total_steps,
            "trace": trace,
            "steps": results,
        });
        if failed_steps > 0 {
            obj["failed_steps"] = json!(failed_steps);
        }
        if let Some(meta) = last_screenshot_meta {
            obj["last_screenshot"] = meta;
        }
        obj
    } else {
        let mut obj = json!({
            "ok": ok,
            "completed_steps": total_steps - failed_steps,
            "total_steps": total_steps,
            "steps": results,
        });
        if failed_steps > 0 {
            obj["failed_steps"] = json!(failed_steps);
        }
        obj
    };

    if batch_after != AfterAction::None {
        flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
        let cbox = if batch_after == AfterAction::ChangedCrop {
            compute_screen_changed_box(batch_before_frame.as_ref(), state)
        } else {
            None
        };
        return attach_after_capture(
            summary,
            batch_after,
            cbox,
            None,
            true,
            24,
            batch_grid,
            config,
            state,
        );
    }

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

fn format_batch_trace(
    idx: usize,
    tool: &str,
    label: Option<&str>,
    data: &serde_json::Value,
) -> String {
    let mut s = if let Some(lbl) = label {
        format!("{idx}:{tool}[{lbl}]")
    } else {
        format!("{idx}:{tool}")
    };
    let mut tags = Vec::new();
    if let Some(ch) = data.get("changed").and_then(serde_json::Value::as_bool) {
        if let Some(pct) = data.get("changed_pct").and_then(serde_json::Value::as_f64) {
            tags.push(format!("changed={ch}:{pct:.1}%"));
        } else {
            tags.push(format!("changed={ch}"));
        }
    }
    if let Some(pd) = data.get("popup_delta").and_then(serde_json::Value::as_i64)
        && pd != 0
    {
        tags.push(format!("popup={pd:+}"));
    }
    if !tags.is_empty() {
        s.push('(');
        s.push_str(&tags.join(","));
        s.push(')');
    }
    s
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
        return build_window_list_response(state);
    }
    let resolved = match state.resolve_window(window_id, query) {
        Ok(w) => w,
        Err(err) => return err_resp(err),
    };
    let op_res = match action {
        WindowOp::Focus => state.focus_window_by_id(resolved.id).map(Some),
        WindowOp::Close => state.close_window_by_id(resolved.id).map(|()| None),
        WindowOp::Resize => {
            let (Some(w), Some(h)) = (width, height) else {
                return err_resp(Error::InvalidArgument(
                    "resize requires width and height".into(),
                ));
            };
            state.resize_window_by_id(resolved.id, w, h).map(Some)
        }
        WindowOp::Move => {
            let (Some(nx), Some(ny)) = (x, y) else {
                return err_resp(Error::InvalidArgument("move requires x and y".into()));
            };
            state.move_window_by_id(resolved.id, nx, ny).map(Some)
        }
        WindowOp::Maximize => state.maximize_window_by_id(resolved.id).map(Some),
        WindowOp::List => unreachable!(),
    };
    let fallback_win = match op_res {
        Ok(win) => win,
        Err(err) => return err_resp(err),
    };
    let action_name = match action {
        WindowOp::Focus => "focus",
        WindowOp::Close => "close",
        WindowOp::Resize => "resize",
        WindowOp::Move => "move",
        WindowOp::Maximize => "maximize",
        WindowOp::List => "list",
    };
    let win_label = if !resolved.title.is_empty() {
        preview_text(&resolved.title, 28)
    } else if !resolved.app_id.is_empty() {
        resolved.app_id.clone()
    } else {
        format!("#{}", resolved.id)
    };
    state.emit_event(AgentEventKind::Window {
        action: action_name.into(),
        detail: win_label,
    });
    pump_for(
        Duration::from_millis(12),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    match fallback_win {
        Some(win) => {
            let updated = state.resolve_window(Some(resolved.id), None).unwrap_or(win);
            DaemonResponse::Ok {
                data: json!({"ok": true, "window": updated}),
            }
        }
        None => DaemonResponse::Ok {
            data: json!({"ok": true, "closed": resolved.id}),
        },
    }
}

fn resolve_relative_move_plan(
    total_dx: i32,
    total_dy: i32,
    steps: Option<u32>,
    duration_ms: Option<u64>,
    pace: InputPace,
    pointer_locked: bool,
) -> (u32, u64) {
    const AUTO_STEP_MIN_DIST: f64 = 24.0;
    const AUTO_STEP_PX: f64 = 16.0;
    const AUTO_STEP_MAX: f64 = 100.0;

    let step_count = match (steps, duration_ms) {
        (Some(s), _) => s.clamp(1, 200),
        (None, Some(dur)) => (dur / 10).clamp(2, 100) as u32,
        (None, None) => {
            let dist = (total_dx as f64).hypot(total_dy as f64);
            if dist > AUTO_STEP_MIN_DIST && (pointer_locked || pace != InputPace::Fast) {
                (dist / AUTO_STEP_PX).ceil().clamp(2.0, AUTO_STEP_MAX) as u32
            } else {
                1
            }
        }
    };
    let move_dur_ms = match duration_ms {
        Some(dur) => dur.clamp(10, 5000),
        None if step_count > 1 => match pace {
            InputPace::Fast if pointer_locked => (step_count as u64 * 4).min(400),
            InputPace::Fast => 0,
            InputPace::Compat => (step_count as u64 * 8).min(800),
            InputPace::Slow => (step_count as u64 * 16).min(1600),
        },
        None => 0,
    };
    (step_count, move_dur_ms)
}

#[allow(clippy::too_many_arguments)]
fn apply_relative_move(
    total_dx: i32,
    total_dy: i32,
    steps: Option<u32>,
    duration_ms: Option<u64>,
    pace: InputPace,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> u32 {
    let pointer_locked = state.pointer_constraint_kind() == Some("locked");
    let (step_count, move_dur_ms) =
        resolve_relative_move_plan(total_dx, total_dy, steps, duration_ms, pace, pointer_locked);
    let step_delay = if move_dur_ms > 0 && step_count > 1 {
        Some(Duration::from_millis(
            (move_dur_ms / step_count as u64).max(1),
        ))
    } else {
        None
    };

    let mut prev_x = 0.0_f64;
    let mut prev_y = 0.0_f64;
    let mut completed = 0u32;
    for i in 1..=step_count {
        if ctrl.shutdown_requested {
            break;
        }
        let (cum_x, cum_y) = if i == step_count {
            (total_dx as f64, total_dy as f64)
        } else {
            let t = i as f64 / step_count as f64;
            (total_dx as f64 * t, total_dy as f64 * t)
        };
        let step_dx = cum_x - prev_x;
        let step_dy = cum_y - prev_y;
        prev_x = cum_x;
        prev_y = cum_y;
        state.pointer_move_relative(step_dx, step_dy);
        completed = i;
        if let Some(delay) = step_delay {
            pump_for_with_ctl(
                delay,
                ctrl,
                config,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        } else {
            pump_wayland(display, wl_listener, state, last_frame_tick);
            service_ctl_during_wait(ctrl, state, config);
        }
        if ctrl.shutdown_requested {
            break;
        }
    }
    completed
}

#[allow(clippy::too_many_arguments)]
fn handle_pointer(
    action: PointerOp,
    x: Option<i32>,
    y: Option<i32>,
    dx: Option<i32>,
    dy: Option<i32>,
    steps: Option<u32>,
    to_x: Option<i32>,
    to_y: Option<i32>,
    points: &[[i32; 2]],
    window_id: Option<u64>,
    window_query: Option<&str>,
    button: u8,
    count: u32,
    hover_ms: Option<u64>,
    hold_ms: Option<u64>,
    duration_ms: Option<u64>,
    scroll_dx: i32,
    scroll_dy: i32,
    modifiers: &[String],
    pace: InputPace,
    region: Option<Rect>,
    check_change: bool,
    expect_change: bool,
    min_change_pct: Option<f64>,
    settle_ms: u64,
    wait_ms: u64,
    after: AfterAction,
    crop_pad: u32,
    grid: u32,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if after == AfterAction::RegionCrop && region.is_none() {
        return err_resp(Error::InvalidArgument(
            "after='region_crop' requires region [x, y, width, height]".into(),
        ));
    }
    if let Some(pct) = min_change_pct
        && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
    {
        return err_resp(Error::InvalidArgument(
            "min_change_pct must be between 0 and 100".into(),
        ));
    }
    let fast = pace == InputPace::Fast;
    let default_hover = match pace {
        InputPace::Fast => 0,
        InputPace::Compat => 40,
        InputPace::Slow => 80,
    };
    let default_hold = match pace {
        InputPace::Fast => 8,
        InputPace::Compat => 50,
        InputPace::Slow => 110,
    };
    let resolved_hover = hover_ms.unwrap_or(default_hover).min(500);
    let resolved_hold = hold_ms.unwrap_or(default_hold).clamp(5, 500);
    let end_dwell_ms = match pace {
        InputPace::Fast => 0,
        InputPace::Compat => 16,
        InputPace::Slow => 24,
    };
    let focus_pump_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 15,
        InputPace::Slow => 30,
    };
    let mod_pump_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 12,
        InputPace::Slow => 25,
    };
    let release_pump_ms = match pace {
        InputPace::Fast => 2,
        InputPace::Compat => 8,
        InputPace::Slow => 20,
    };
    let multi_click_gap_ms = match pace {
        InputPace::Fast => 20,
        InputPace::Compat => 50,
        InputPace::Slow => 80,
    };
    let scroll_pump_ms = match pace {
        InputPace::Fast => 8,
        InputPace::Compat => 20,
        InputPace::Slow => 40,
    };

    if let Some(r) = region
        && let Err(err) = validate_screen_region(r, state)
    {
        return err_resp(err);
    }

    let origin = if window_id.is_some() || window_query.is_some() {
        match state.resolve_window(window_id, window_query) {
            Ok(w) => {
                if state.focused_window_id != Some(w.id) {
                    let _ = state.focus_window_by_id(w.id);
                    pump_for(
                        Duration::from_millis(focus_pump_ms),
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

    let mod_codes = match keys::parse_modifiers(modifiers) {
        Ok(codes) => codes,
        Err(err) => return err_resp(err),
    };

    let locked = state.pointer_constraint_kind() == Some("locked");
    // Validate action arguments up front before pressing modifiers or mutating input state.
    match action {
        PointerOp::Move => {
            if dx.is_some() || dy.is_some() {
                if x.is_some() || y.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "specify either absolute x/y or relative dx/dy, not both".into(),
                    ));
                }
            } else if locked {
                return err_resp(Error::InvalidArgument(
                    "pointer is locked by the focused client; use relative dx/dy instead of absolute x/y".into(),
                ));
            } else if steps.is_some() {
                return err_resp(Error::InvalidArgument(
                    "steps requires relative dx or dy".into(),
                ));
            }
        }
        PointerOp::Click => {
            if let Err(err) = keys::mouse_button_code(button) {
                return err_resp(err);
            }
            if dx.is_some() || dy.is_some() {
                if x.is_some() || y.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "specify either absolute x/y or relative dx/dy, not both".into(),
                    ));
                }
            } else {
                if steps.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "steps requires relative dx or dy".into(),
                    ));
                }
                if locked && (x.is_some() || y.is_some()) {
                    return err_resp(Error::InvalidArgument(
                        "pointer is locked by the focused client; omit absolute x/y or use relative dx/dy".into(),
                    ));
                }
            }
        }
        PointerOp::Drag => {
            if let Err(err) = keys::mouse_button_code(button) {
                return err_resp(err);
            }
            if dx.is_some() || dy.is_some() {
                if x.is_some() || y.is_some() || to_x.is_some() || to_y.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "specify either absolute x/y/to_x/to_y or relative dx/dy on drag, not both"
                            .into(),
                    ));
                }
            } else {
                if locked {
                    return err_resp(Error::InvalidArgument(
                        "pointer is locked by the focused client; use relative dx/dy instead of absolute x/y/to_x/to_y on drag".into(),
                    ));
                }
                if steps.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "steps requires relative dx or dy".into(),
                    ));
                }
                if to_x.is_none() || to_y.is_none() {
                    return err_resp(Error::InvalidArgument(
                        "drag requires to_x and to_y (or relative dx/dy)".into(),
                    ));
                }
            }
        }
        PointerOp::DragPath => {
            if locked {
                return err_resp(Error::InvalidArgument(
                    "pointer is locked by the focused client; drag_path requires absolute coordinates".into(),
                ));
            }
            if points.is_empty() || points.len() > 200 {
                return err_resp(Error::InvalidArgument(
                    "drag_path requires between 1 and 200 [x, y] points".into(),
                ));
            }
            if x.is_some()
                || y.is_some()
                || to_x.is_some()
                || to_y.is_some()
                || dx.is_some()
                || dy.is_some()
                || steps.is_some()
            {
                return err_resp(Error::InvalidArgument(
                    "drag_path points are mutually exclusive with x/y/to_x/to_y/dx/dy/steps".into(),
                ));
            }
            if let Err(err) = keys::mouse_button_code(button) {
                return err_resp(err);
            }
        }
        PointerOp::Down | PointerOp::Up => {
            if let Err(err) = keys::mouse_button_code(button) {
                return err_resp(err);
            }
            if dx.is_some() || dy.is_some() {
                if x.is_some() || y.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "specify either absolute x/y or relative dx/dy, not both".into(),
                    ));
                }
            } else {
                if steps.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "steps requires relative dx or dy".into(),
                    ));
                }
                if locked && (x.is_some() || y.is_some()) {
                    return err_resp(Error::InvalidArgument(
                        "pointer is locked by the focused client; omit absolute x/y or use relative dx/dy".into(),
                    ));
                }
            }
        }
        PointerOp::Scroll => {
            if locked && (x.is_some() || y.is_some()) {
                return err_resp(Error::InvalidArgument(
                    "pointer is locked by the focused client; omit absolute x/y on scroll".into(),
                ));
            }
        }
    }

    let want_diff = check_change || expect_change || after != AfterAction::None;
    let cur_x = state.pointer_pos.x.round() as i32;
    let cur_y = state.pointer_pos.y.round() as i32;
    let sx = x.map(|v| v + origin.0).unwrap_or(cur_x);
    let sy = y.map(|v| v + origin.1).unwrap_or(cur_y);

    let mut newly_pressed_mods = Vec::new();
    if !mod_codes.is_empty() {
        for &mc in &mod_codes {
            if !state.pressed_evdev.contains(&mc) {
                state.send_evdev(mc, true);
                newly_pressed_mods.push(mc);
            }
        }
        if !newly_pressed_mods.is_empty() {
            pump_for(
                Duration::from_millis(mod_pump_ms),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        }
    }

    // For Move and Scroll, capture baseline before moving/scrolling.
    // For Click and Drag, capture baseline AFTER hover settles so hover
    // highlights do not falsely trigger expect_change or bloat changed_box.
    let popups_before = state.list_popups().len();
    let mut before: Option<crate::state::RenderedFrame> = None;
    let mut before_gen = state.frame_gen;

    let outcome: Result<serde_json::Value> = (|| match action {
        PointerOp::Move => {
            if dx.is_some() || dy.is_some() {
                if x.is_some() || y.is_some() {
                    return Err(Error::InvalidArgument(
                        "specify either absolute x/y or relative dx/dy, not both".into(),
                    ));
                }
                let total_dx = dx.unwrap_or(0);
                let total_dy = dy.unwrap_or(0);
                if want_diff {
                    before = state.render_rgba(None).ok();
                    before_gen = state.frame_gen;
                }
                let step_count = apply_relative_move(
                    total_dx,
                    total_dy,
                    steps,
                    duration_ms,
                    pace,
                    config,
                    ctrl,
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                let [fx, fy] = state.pointer_xy();
                let constraint = state.pointer_constraint_kind();
                let mut res = json!({
                    "ok": true,
                    "dx": total_dx,
                    "dy": total_dy,
                    "steps": step_count,
                    "relative": true,
                });
                if let Some(obj) = res.as_object_mut() {
                    if constraint != Some("locked") {
                        obj.insert("x".into(), json!(fx));
                        obj.insert("y".into(), json!(fy));
                    }
                    if let Some(kind) = constraint {
                        obj.insert("constraint".into(), json!(kind));
                        obj.insert("pointer_constraint".into(), json!(kind));
                    }
                }
                return Ok(res);
            }
            if locked {
                return Err(Error::InvalidArgument(
                    "pointer is locked by the focused client; use relative dx/dy instead of absolute x/y".into(),
                ));
            }
            if steps.is_some() {
                return Err(Error::InvalidArgument(
                    "steps requires relative dx or dy".into(),
                ));
            }
            if want_diff {
                before = state.render_rgba(None).ok();
                before_gen = state.frame_gen;
            }
            move_pointer_with_hover(
                (cur_x, cur_y),
                (sx, sy),
                resolved_hover,
                fast,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            let [fx, fy] = state.pointer_xy();
            let constraint = state.pointer_constraint_kind();
            let mut res = json!({"ok": true});
            if let Some(obj) = res.as_object_mut() {
                if constraint != Some("locked") {
                    obj.insert("x".into(), json!(fx));
                    obj.insert("y".into(), json!(fy));
                }
                if let Some(kind) = constraint {
                    obj.insert("pointer_constraint".into(), json!(kind));
                }
            }
            Ok(res)
        }
        PointerOp::Click => {
            let btn = keys::mouse_button_code(button)?;
            let is_relative = dx.is_some() || dy.is_some();
            let mut step_count = 0u32;
            if is_relative {
                if x.is_some() || y.is_some() {
                    return Err(Error::InvalidArgument(
                        "specify either absolute x/y or relative dx/dy, not both".into(),
                    ));
                }
                step_count = apply_relative_move(
                    dx.unwrap_or(0),
                    dy.unwrap_or(0),
                    steps,
                    duration_ms,
                    pace,
                    config,
                    ctrl,
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if resolved_hover > 0 {
                    pump_for(
                        Duration::from_millis(resolved_hover),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            } else {
                if steps.is_some() {
                    return Err(Error::InvalidArgument(
                        "steps requires relative dx or dy".into(),
                    ));
                }
                if locked {
                    if x.is_some() || y.is_some() {
                        return Err(Error::InvalidArgument(
                            "pointer is locked by the focused client; omit absolute x/y or use relative dx/dy".into(),
                        ));
                    }
                } else {
                    move_pointer_with_hover(
                        (cur_x, cur_y),
                        (sx, sy),
                        resolved_hover,
                        fast,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            if want_diff {
                before = state.render_rgba(None).ok();
                before_gen = state.frame_gen;
            }
            let [fx, fy] = state.pointer_xy();
            if !locked {
                state.last_click_pos = Some([fx, fy]);
            }
            let clicks = count.clamp(1, 5);
            state.emit_event(AgentEventKind::Click {
                x: fx,
                y: fy,
                button,
                count: clicks,
            });
            for i in 0..clicks {
                state.pointer_button(btn, true);
                pump_for(
                    Duration::from_millis(resolved_hold),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.pointer_button(btn, false);
                pump_for(
                    Duration::from_millis(release_pump_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if i + 1 < clicks {
                    pump_for(
                        Duration::from_millis(multi_click_gap_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            let constraint = state.pointer_constraint_kind();
            let mut res = if is_relative {
                json!({
                    "ok": true,
                    "dx": dx.unwrap_or(0),
                    "dy": dy.unwrap_or(0),
                    "steps": step_count,
                    "relative": true,
                    "button": button,
                    "count": clicks,
                })
            } else {
                json!({"ok": true, "button": button, "count": clicks})
            };
            if let Some(obj) = res.as_object_mut() {
                if constraint != Some("locked") {
                    obj.insert("x".into(), json!(fx));
                    obj.insert("y".into(), json!(fy));
                }
                if let Some(kind) = constraint {
                    if is_relative {
                        obj.insert("constraint".into(), json!(kind));
                    }
                    obj.insert("pointer_constraint".into(), json!(kind));
                }
            }
            Ok(res)
        }
        PointerOp::Drag => {
            let btn = keys::mouse_button_code(button)?;
            let is_relative = dx.is_some() || dy.is_some();
            if is_relative {
                if x.is_some() || y.is_some() || to_x.is_some() || to_y.is_some() {
                    return Err(Error::InvalidArgument(
                        "specify either absolute x/y/to_x/to_y or relative dx/dy on drag, not both"
                            .into(),
                    ));
                }
                let total_dx = dx.unwrap_or(0);
                let total_dy = dy.unwrap_or(0);
                let [start_x, start_y] = state.pointer_xy();
                if want_diff {
                    before = state.render_rgba(None).ok();
                    before_gen = state.frame_gen;
                }
                state.pointer_button(btn, true);
                state.emit_event(AgentEventKind::DragStart {
                    x: start_x,
                    y: start_y,
                    to_x: start_x.saturating_add(total_dx),
                    to_y: start_y.saturating_add(total_dy),
                    button,
                });
                pump_for(
                    Duration::from_millis(resolved_hold.min(25)),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                let drag_steps = Some(steps.unwrap_or_else(|| {
                    let dur = duration_ms.unwrap_or(150);
                    (dur / 10).clamp(4, 100) as u32
                }));
                let drag_dur = Some(duration_ms.unwrap_or(150));
                let step_count = apply_relative_move(
                    total_dx,
                    total_dy,
                    drag_steps,
                    drag_dur,
                    pace,
                    config,
                    ctrl,
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if !ctrl.shutdown_requested && end_dwell_ms > 0 {
                    pump_for_with_ctl(
                        Duration::from_millis(end_dwell_ms),
                        ctrl,
                        config,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                state.pointer_button(btn, false);
                let [end_x, end_y] = state.pointer_xy();
                state.emit_event(AgentEventKind::DragEnd {
                    from: [start_x, start_y],
                    to: [end_x, end_y],
                    button,
                });
                pump_for(
                    Duration::from_millis(release_pump_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if ctrl.shutdown_requested {
                    return Err(Error::Protocol("daemon shutting down during drag".into()));
                }
                let constraint = state.pointer_constraint_kind();
                let mut res = json!({
                    "ok": true,
                    "dx": total_dx,
                    "dy": total_dy,
                    "steps": step_count,
                    "relative": true,
                    "button": button,
                });
                if let Some(obj) = res.as_object_mut() {
                    if constraint != Some("locked") {
                        obj.insert("from".into(), json!([start_x, start_y]));
                        obj.insert("to".into(), json!([end_x, end_y]));
                    }
                    if let Some(kind) = constraint {
                        obj.insert("constraint".into(), json!(kind));
                        obj.insert("pointer_constraint".into(), json!(kind));
                    }
                }
                return Ok(res);
            }
            if locked {
                return Err(Error::InvalidArgument(
                    "pointer is locked by the focused client; use relative dx/dy instead of absolute x/y/to_x/to_y on drag".into(),
                ));
            }
            if steps.is_some() {
                return Err(Error::InvalidArgument(
                    "steps requires relative dx or dy".into(),
                ));
            }
            let (Some(tx), Some(ty)) = (to_x, to_y) else {
                return Err(Error::InvalidArgument(
                    "drag requires to_x and to_y (or relative dx/dy)".into(),
                ));
            };
            let ex = tx + origin.0;
            let ey = ty + origin.1;
            state.pointer_move(sx as f64, sy as f64);
            if resolved_hover > 0 {
                pump_for(
                    Duration::from_millis(resolved_hover),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            } else {
                pump_wayland(display, wl_listener, state, last_frame_tick);
            }
            if want_diff {
                before = state.render_rgba(None).ok();
                before_gen = state.frame_gen;
            }
            state.pointer_button(btn, true);
            state.emit_event(AgentEventKind::DragStart {
                x: sx,
                y: sy,
                to_x: ex,
                to_y: ey,
                button,
            });
            pump_wayland(display, wl_listener, state, last_frame_tick);

            let drag_dur_ms = duration_ms.unwrap_or(150).clamp(10, 5000);
            let drag_steps = (drag_dur_ms / 10).clamp(4, 100) as usize;
            let step_delay = Duration::from_millis((drag_dur_ms / drag_steps as u64).max(2));
            for step in 1..=drag_steps {
                if ctrl.shutdown_requested {
                    break;
                }
                let t = step as f64 / drag_steps as f64;
                let px = sx as f64 + (ex - sx) as f64 * t;
                let py = sy as f64 + (ey - sy) as f64 * t;
                state.pointer_move(px, py);
                pump_for_with_ctl(
                    step_delay,
                    ctrl,
                    config,
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if ctrl.shutdown_requested {
                    break;
                }
            }
            if !ctrl.shutdown_requested && end_dwell_ms > 0 {
                pump_for_with_ctl(
                    Duration::from_millis(end_dwell_ms),
                    ctrl,
                    config,
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            }
            state.pointer_button(btn, false);
            state.emit_event(AgentEventKind::DragEnd {
                from: [sx, sy],
                to: [ex, ey],
                button,
            });
            pump_for(
                Duration::from_millis(release_pump_ms),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            if ctrl.shutdown_requested {
                return Err(Error::Protocol("daemon shutting down during drag".into()));
            }
            Ok(json!({"ok": true, "from": [sx, sy], "to": [ex, ey], "button": button}))
        }
        PointerOp::DragPath => {
            if locked {
                return Err(Error::InvalidArgument(
                    "pointer is locked by the focused client; drag_path requires absolute coordinates".into(),
                ));
            }
            if points.is_empty() || points.len() > 200 {
                return Err(Error::InvalidArgument(
                    "drag_path requires between 1 and 200 [x, y] points".into(),
                ));
            }
            if x.is_some()
                || y.is_some()
                || to_x.is_some()
                || to_y.is_some()
                || dx.is_some()
                || dy.is_some()
                || steps.is_some()
            {
                return Err(Error::InvalidArgument(
                    "drag_path points are mutually exclusive with x/y/to_x/to_y/dx/dy/steps".into(),
                ));
            }
            let btn = keys::mouse_button_code(button)?;
            let pts: Vec<[i32; 2]> = points
                .iter()
                .map(|&[px, py]| [px + origin.0, py + origin.1])
                .collect();
            let first = pts[0];
            let last = pts[pts.len() - 1];
            state.pointer_move(first[0] as f64, first[1] as f64);
            if resolved_hover > 0 {
                pump_for(
                    Duration::from_millis(resolved_hover),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            } else {
                pump_wayland(display, wl_listener, state, last_frame_tick);
            }
            if want_diff {
                before = state.render_rgba(None).ok();
                before_gen = state.frame_gen;
            }
            state.pointer_button(btn, true);
            state.emit_event(AgentEventKind::DragStart {
                x: first[0],
                y: first[1],
                to_x: last[0],
                to_y: last[1],
                button,
            });
            pump_wayland(display, wl_listener, state, last_frame_tick);

            if pts.len() == 1 {
                pump_for(
                    Duration::from_millis(resolved_hold),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            } else {
                let seg_count = pts.len() - 1;
                let lengths: Vec<f64> = pts
                    .windows(2)
                    .map(|w| ((w[1][0] - w[0][0]) as f64).hypot((w[1][1] - w[0][1]) as f64))
                    .collect();
                let total_len: f64 = lengths.iter().sum();
                let drag_dur_ms = duration_ms
                    .unwrap_or_else(|| ((seg_count as u64) * 40).clamp(150, 2000))
                    .clamp(10, 5000);
                let total_steps = (drag_dur_ms / 8).clamp(seg_count as u64, 300) as usize;
                let extra = total_steps.saturating_sub(seg_count);
                let seg_steps: Vec<usize> = lengths
                    .iter()
                    .map(|&len| {
                        if extra == 0 || total_len <= f64::EPSILON {
                            1
                        } else {
                            1 + ((extra as f64) * (len / total_len)).round() as usize
                        }
                    })
                    .collect();
                let actual_steps: usize = seg_steps.iter().sum();
                let step_delay =
                    Duration::from_millis((drag_dur_ms / actual_steps.max(1) as u64).max(2));

                'drag_path: for (seg_idx, w) in pts.windows(2).enumerate() {
                    let a = w[0];
                    let b = w[1];
                    let n = seg_steps[seg_idx];
                    for s in 1..=n {
                        if ctrl.shutdown_requested {
                            break 'drag_path;
                        }
                        let t = s as f64 / n as f64;
                        let px = a[0] as f64 + (b[0] - a[0]) as f64 * t;
                        let py = a[1] as f64 + (b[1] - a[1]) as f64 * t;
                        state.pointer_move(px, py);
                        pump_for_with_ctl(
                            step_delay,
                            ctrl,
                            config,
                            display,
                            wl_listener,
                            state,
                            last_frame_tick,
                        );
                        if ctrl.shutdown_requested {
                            break 'drag_path;
                        }
                    }
                }
                if !ctrl.shutdown_requested && end_dwell_ms > 0 {
                    pump_for_with_ctl(
                        Duration::from_millis(end_dwell_ms),
                        ctrl,
                        config,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            state.pointer_button(btn, false);
            state.emit_event(AgentEventKind::DragEnd {
                from: first,
                to: last,
                button,
            });
            pump_for(
                Duration::from_millis(release_pump_ms),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            if ctrl.shutdown_requested {
                return Err(Error::Protocol(
                    "daemon shutting down during drag_path".into(),
                ));
            }
            Ok(
                json!({"ok": true, "from": first, "to": last, "points": pts.len(), "button": button}),
            )
        }
        PointerOp::Down | PointerOp::Up => {
            let pressed = action == PointerOp::Down;
            let btn = keys::mouse_button_code(button)?;
            let is_relative = dx.is_some() || dy.is_some();
            let mut step_count = 0u32;
            if is_relative {
                if x.is_some() || y.is_some() {
                    return Err(Error::InvalidArgument(
                        "specify either absolute x/y or relative dx/dy, not both".into(),
                    ));
                }
                step_count = apply_relative_move(
                    dx.unwrap_or(0),
                    dy.unwrap_or(0),
                    steps,
                    duration_ms,
                    pace,
                    config,
                    ctrl,
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
            } else {
                if steps.is_some() {
                    return Err(Error::InvalidArgument(
                        "steps requires relative dx or dy".into(),
                    ));
                }
                if x.is_some() || y.is_some() {
                    if locked {
                        return Err(Error::InvalidArgument(
                            "pointer is locked by the focused client; omit absolute x/y or use relative dx/dy".into(),
                        ));
                    }
                    move_pointer_with_hover(
                        (cur_x, cur_y),
                        (sx, sy),
                        resolved_hover,
                        fast,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            if want_diff {
                before = state.render_rgba(None).ok();
                before_gen = state.frame_gen;
            }
            let [fx, fy] = state.pointer_xy();
            state.pointer_button(btn, pressed);
            pump_for(
                Duration::from_millis(if pressed {
                    resolved_hold.min(20)
                } else {
                    release_pump_ms
                }),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            let constraint = state.pointer_constraint_kind();
            let state_label = if pressed { "down" } else { "up" };
            let mut res = json!({
                "ok": true,
                "button": button,
                "state": state_label,
            });
            if let Some(obj) = res.as_object_mut() {
                if is_relative {
                    obj.insert("dx".into(), json!(dx.unwrap_or(0)));
                    obj.insert("dy".into(), json!(dy.unwrap_or(0)));
                    obj.insert("steps".into(), json!(step_count));
                    obj.insert("relative".into(), json!(true));
                }
                if constraint != Some("locked") {
                    obj.insert("x".into(), json!(fx));
                    obj.insert("y".into(), json!(fy));
                }
                if let Some(kind) = constraint {
                    if is_relative {
                        obj.insert("constraint".into(), json!(kind));
                    }
                    obj.insert("pointer_constraint".into(), json!(kind));
                }
            }
            Ok(res)
        }
        PointerOp::Scroll => {
            if locked && (x.is_some() || y.is_some()) {
                return Err(Error::InvalidArgument(
                    "pointer is locked by the focused client; omit absolute x/y on scroll".into(),
                ));
            }
            if want_diff {
                before = state.render_rgba(None).ok();
                before_gen = state.frame_gen;
            }
            if !locked {
                state.pointer_move(sx as f64, sy as f64);
                pump_wayland(display, wl_listener, state, last_frame_tick);
            }
            state.pointer_scroll(scroll_dx, scroll_dy);
            state.emit_event(AgentEventKind::Scroll {
                x: sx,
                y: sy,
                dx: scroll_dx,
                dy: scroll_dy,
            });
            pump_for(
                Duration::from_millis(scroll_pump_ms),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            let constraint = state.pointer_constraint_kind();
            let mut res = json!({
                "ok": true,
                "scroll_dx": scroll_dx,
                "scroll_dy": scroll_dy,
            });
            if let Some(obj) = res.as_object_mut() {
                if constraint != Some("locked") {
                    obj.insert("x".into(), json!(sx));
                    obj.insert("y".into(), json!(sy));
                }
                if let Some(kind) = constraint {
                    obj.insert("pointer_constraint".into(), json!(kind));
                }
            }
            Ok(res)
        }
    })();

    if !newly_pressed_mods.is_empty() {
        for &mc in newly_pressed_mods.iter().rev() {
            state.send_evdev(mc, false);
        }
        pump_for(
            Duration::from_millis(mod_pump_ms),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    } else {
        pump_wayland(display, wl_listener, state, last_frame_tick);
    }

    finish_with_change_check(
        outcome,
        before,
        before_gen,
        popups_before,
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
        config,
        ctrl,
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
    before_gen: u64,
    popups_before: usize,
    pace: InputPace,
    region: Option<Rect>,
    check_change: bool,
    expect_change: bool,
    min_change_pct: Option<f64>,
    settle_ms: u64,
    wait_ms: u64,
    after: AfterAction,
    crop_pad: u32,
    grid: u32,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    const DIFF_CHANNEL_TOL: u8 = 4;

    let mut data = match outcome {
        Ok(d) => d,
        Err(err) => return err_resp(err),
    };
    if wait_ms > 0 {
        pump_for_with_ctl(
            Duration::from_millis(wait_ms.min(15_000)),
            ctrl,
            config,
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }
    let want_diff = check_change || expect_change || after != AfterAction::None;
    let threshold = min_change_pct.unwrap_or(0.0);
    let mut changed_stats: Option<capture::DiffStats> = None;

    // Immediately deliver pending wl_surface.frame callbacks so clients start
    // painting their post-action frame at t=0ms instead of waiting for a 16ms tick.
    if want_diff {
        flush_frame_callbacks_now(display, wl_listener, state, last_frame_tick);
    }

    if want_diff && let Some(base) = before {
        let base_cropped = match region {
            Some(r) => match crop_rgba_region(&base.rgba, base.width, base.height, r) {
                Ok(buf) => Some((buf, r)),
                Err(err) => return err_resp(err),
            },
            None => None,
        };
        let compute_diff = |cur_after: &[u8]| -> Option<capture::DiffStats> {
            if let Some((ref base_crop, r)) = base_cropped {
                crop_rgba_region(cur_after, base.width, base.height, r)
                    .ok()
                    .and_then(|after_crop| {
                        capture::diff_rgba_stats(
                            base_crop,
                            &after_crop,
                            r.width,
                            r.height,
                            DIFF_CHANNEL_TOL,
                        )
                    })
                    .map(|mut s| {
                        s.bbox[0] += r.x as u32;
                        s.bbox[1] += r.y as u32;
                        s
                    })
            } else {
                capture::diff_rgba_stats(
                    &base.rgba,
                    cur_after,
                    base.width,
                    base.height,
                    DIFF_CHANNEL_TOL,
                )
            }
        };

        let effective_settle = if check_change || expect_change || after == AfterAction::ChangedCrop
        {
            settle_ms.clamp(20, 3000)
        } else {
            settle_ms.clamp(20, 450)
        };
        let deadline = Instant::now() + Duration::from_millis(effective_settle);
        let mut last_checked_gen = if state.frame_gen == before_gen {
            before_gen
        } else {
            0
        };
        let mut last_observed_pct = 0.0f64;
        let mut peak_observed_pct = 0.0f64;
        loop {
            pump_wayland(display, wl_listener, state, last_frame_tick);
            if state.has_screen_changed_since(last_checked_gen) {
                let cur_gen = state.frame_gen;
                if let Ok(cur_after) = state.render_screen_cached()
                    && let Some(stats) = compute_diff(cur_after)
                {
                    last_observed_pct = stats.changed_pct;
                    peak_observed_pct = peak_observed_pct.max(last_observed_pct);
                    if stats.changed_pct >= threshold {
                        changed_stats = Some(stats);
                        last_checked_gen = cur_gen;
                        break;
                    }
                } else {
                    last_observed_pct = 0.0;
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
                ctrl,
                state,
                deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(16)),
                last_frame_tick,
                !state.windows.is_empty(),
            );
            service_ctl_during_wait(ctrl, state, config);
            if ctrl.shutdown_requested {
                break;
            }
        }

        // When capturing an `after` image, wait one brief quiet window after the
        // first frame commit so multi-frame popups and dialogs finish animating
        // open instead of capturing an intermediate highlight frame.
        if after != AfterAction::None && changed_stats.is_some() {
            flush_frame_callbacks_now(display, wl_listener, state, last_frame_tick);
            let quiet_target = Duration::from_millis(if pace == InputPace::Fast { 32 } else { 40 });
            let grace_cap = Duration::from_millis(if pace == InputPace::Fast { 64 } else { 160 });
            let grace_deadline = Instant::now() + grace_cap;
            let mut quiet_since = Instant::now();
            let mut seen_gen = last_checked_gen;
            let mut seen_popups = state.list_popups().len();
            while Instant::now() < grace_deadline && !ctrl.shutdown_requested {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                service_ctl_during_wait(ctrl, state, config);
                if ctrl.shutdown_requested {
                    break;
                }
                let cur_popups = state.list_popups().len();
                if state.has_screen_changed_since(seen_gen) || cur_popups != seen_popups {
                    seen_gen = state.frame_gen;
                    seen_popups = cur_popups;
                    quiet_since = Instant::now();
                }
                if quiet_since.elapsed() >= quiet_target {
                    break;
                }
                let rem = grace_deadline
                    .saturating_duration_since(Instant::now())
                    .min(quiet_target.saturating_sub(quiet_since.elapsed()))
                    .min(Duration::from_millis(16));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
                service_ctl_during_wait(ctrl, state, config);
            }
            if let Ok(settled_after) = state.render_screen_cached()
                && let Some(settled_stats) = compute_diff(settled_after)
                && settled_stats.changed_pct >= threshold
            {
                changed_stats = Some(settled_stats);
            }
        }

        if expect_change && changed_stats.is_none() {
            flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
            if let Ok(final_after) = state.render_screen_cached()
                && let Some(stats) = compute_diff(final_after)
            {
                last_observed_pct = stats.changed_pct;
                peak_observed_pct = peak_observed_pct.max(last_observed_pct);
                if stats.changed_pct >= threshold {
                    changed_stats = Some(stats);
                }
            }
        }

        if expect_change && changed_stats.is_none() {
            let msg = if threshold > 0.0 {
                if (peak_observed_pct - last_observed_pct).abs() >= 0.01 {
                    format!(
                        "action produced screen change below {threshold:.2}% (last observed: {last_observed_pct:.2}%, peak: {peak_observed_pct:.2}%)"
                    )
                } else {
                    format!(
                        "action produced screen change below {threshold:.2}% (last observed: {last_observed_pct:.2}%)"
                    )
                }
            } else {
                "action produced no visible screen change".into()
            };
            return err_resp_with_after(
                Error::NoChange(msg),
                after,
                region,
                false,
                grid,
                config,
                state,
            );
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("changed".into(), json!(changed_stats.is_some()));
            if let Some(stats) = changed_stats {
                obj.insert("changed_box".into(), json!(stats.bbox));
                obj.insert("changed_pct".into(), json!(stats.changed_pct));
                state.emit_event(AgentEventKind::ScreenChange {
                    changed_box: stats.bbox,
                    changed_pct: stats.changed_pct,
                });
            }
        }
    } else if after != AfterAction::None {
        // Give the client a brief frame to paint before capturing full/thumbnail.
        pump_for(
            Duration::from_millis(20),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }

    let popups_after = state.list_popups();
    let popup_delta = popups_after.len() as i64 - popups_before as i64;
    if popup_delta != 0 {
        let latest_rect = popups_after.last().map(|p| Rect {
            x: p.x,
            y: p.y,
            width: p.width,
            height: p.height,
        });
        state.emit_event(AgentEventKind::Popup {
            delta: popup_delta,
            rect: latest_rect,
        });
        if let Some(obj) = data.as_object_mut() {
            obj.insert("popup_delta".into(), json!(popup_delta));
        }
    }
    if !popups_after.is_empty()
        && let Some(obj) = data.as_object_mut()
    {
        obj.insert("popup_count".into(), json!(popups_after.len()));
        obj.insert("popups".into(), json!(popups_after));
    }

    if after == AfterAction::None {
        return DaemonResponse::Ok { data };
    }

    attach_after_capture(
        data,
        after,
        changed_stats.map(|s| s.bbox),
        region,
        false,
        crop_pad,
        grid,
        config,
        state,
    )
}

#[allow(clippy::too_many_arguments)]
fn attach_after_capture(
    mut data: serde_json::Value,
    after: AfterAction,
    changed_box: Option<[u32; 4]>,
    region: Option<Rect>,
    fallback_full_when_unchanged: bool,
    crop_pad: u32,
    grid: u32,
    config: &DaemonConfig,
    state: &mut UnboxCompositor,
) -> DaemonResponse {
    if after == AfterAction::None {
        return DaemonResponse::Ok { data };
    }

    let rendered = match state.render_rgba(None) {
        Ok(f) => f,
        Err(err) => return err_resp(err),
    };

    let (crop_rect, scale) = match after {
        AfterAction::None => unreachable!(),
        AfterAction::ChangedCrop => {
            if let Some([bx, by, bw, bh]) = changed_box {
                let pad = crop_pad.min(200);
                let x0 = bx.saturating_sub(pad);
                let y0 = by.saturating_sub(pad);
                let x1 = bx
                    .saturating_add(bw)
                    .saturating_add(pad)
                    .min(rendered.width);
                let y1 = by
                    .saturating_add(bh)
                    .saturating_add(pad)
                    .min(rendered.height);
                let rect = Rect {
                    x: x0 as i32,
                    y: y0 as i32,
                    width: x1.saturating_sub(x0).max(1),
                    height: y1.saturating_sub(y0).max(1),
                };
                (Some(rect), 1.0f32)
            } else if fallback_full_when_unchanged {
                (region, 1.0f32)
            } else {
                return DaemonResponse::Ok { data };
            }
        }
        AfterAction::RegionCrop => {
            let Some(rect) = region else {
                return err_resp(Error::InvalidArgument(
                    "after='region_crop' requires region [x, y, width, height]".into(),
                ));
            };
            (Some(rect), 1.0f32)
        }
        AfterAction::Full => (None, 1.0f32),
        AfterAction::Thumbnail => (None, 0.5f32),
    };

    let pointer_xy = [
        state.pointer_pos.x.round() as i32,
        state.pointer_pos.y.round() as i32,
    ];
    let pointer_constraint = state.pointer_constraint_kind();
    let crop_origin = crop_rect.map(|r| [r.x, r.y]).unwrap_or([0, 0]);
    let cursor_overlay = if pointer_constraint == Some("locked") {
        None
    } else {
        Some(capture::CursorOverlay {
            x: pointer_xy[0] - crop_origin[0],
            y: pointer_xy[1] - crop_origin[1],
            label_x: pointer_xy[0],
            label_y: pointer_xy[1],
        })
    };

    let after_quality = match after {
        AfterAction::Thumbnail => 70,
        AfterAction::RegionCrop => 80,
        AfterAction::Full | AfterAction::ChangedCrop | AfterAction::None => 75,
    };
    state.record_observed_frame(None, rendered.width, rendered.height, &rendered.rgba);
    let encoded = match capture::process_rgba(
        rendered.rgba,
        rendered.width,
        rendered.height,
        crop_rect,
        scale,
        ImageFormat::Jpeg,
        after_quality,
        grid,
        None,
        cursor_overlay,
    ) {
        Ok(enc) => enc,
        Err(err) => return err_resp(err),
    };

    let save_name = next_auto_shot_name(state, config, ImageFormat::Jpeg);
    let out_path = config.paths.shots.join(&save_name);
    let saved = if fs::write(&out_path, &encoded.bytes).is_ok() {
        Some(out_path.display().to_string())
    } else {
        None
    };

    if let Some(obj) = data.as_object_mut() {
        if pointer_constraint != Some("locked") {
            obj.insert("pointer".into(), json!(pointer_xy));
        }
        let lock_hint = state.take_pointer_lock_hint(pointer_constraint);
        if let Some(c) = pointer_constraint {
            obj.insert("pointer_constraint".into(), json!(c));
            if let Some(hint) = lock_hint {
                obj.insert("pointer_lock_hint".into(), json!(hint));
            }
        }
        obj.insert("frame_age_ms".into(), json!(state.frame_age_ms()));
        obj.insert("shot_width".into(), json!(encoded.width));
        obj.insert("shot_height".into(), json!(encoded.height));
        obj.insert("shot_bytes".into(), json!(encoded.bytes.len()));
        if let Some(r) = crop_rect {
            obj.insert("crop_rect".into(), json!([r.x, r.y, r.width, r.height]));
        }
        if let Some(p) = saved {
            obj.insert("shot_path".into(), json!(p));
        }
    }

    let b64 = base64::engine::general_purpose::STANDARD.encode(&encoded.bytes);
    DaemonResponse::Batch {
        data,
        image_base64: Some(b64),
        mime: Some(ImageFormat::Jpeg.mime().to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_keyboard(
    action: KeyOp,
    text: Option<&str>,
    text_file: Option<&str>,
    key: Option<&str>,
    combo: Option<&str>,
    x: Option<i32>,
    y: Option<i32>,
    window_id: Option<u64>,
    window_query: Option<&str>,
    delay_ms: u64,
    hold_ms: Option<u64>,
    method: Option<&str>,
    focus_click: u32,
    clear: bool,
    submit: bool,
    pace: InputPace,
    region: Option<Rect>,
    check_change: bool,
    expect_change: bool,
    min_change_pct: Option<f64>,
    settle_ms: u64,
    wait_ms: u64,
    after: AfterAction,
    crop_pad: u32,
    grid: u32,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if after == AfterAction::RegionCrop && region.is_none() {
        return err_resp(Error::InvalidArgument(
            "after='region_crop' requires region [x, y, width, height]".into(),
        ));
    }
    if let Some(m) = method
        && !matches!(m, "auto" | "keys" | "paste")
    {
        return err_resp(Error::InvalidArgument(format!(
            "unknown type method '{m}' (expected auto, keys, or paste)"
        )));
    }
    if focus_click > 3 {
        return err_resp(Error::InvalidArgument(
            "focus_click must be false, true, or an integer between 1 and 3".into(),
        ));
    }
    if focus_click > 0 && (x.is_none() || y.is_none()) {
        return err_resp(Error::InvalidArgument(
            "focus_click requires x and y".into(),
        ));
    }
    if (clear || submit) && action != KeyOp::Type {
        return err_resp(Error::InvalidArgument(
            "clear and submit are only supported with action='type'".into(),
        ));
    }
    if let Some(pct) = min_change_pct
        && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
    {
        return err_resp(Error::InvalidArgument(
            "min_change_pct must be between 0 and 100".into(),
        ));
    }
    if let Some(r) = region
        && let Err(err) = validate_screen_region(r, state)
    {
        return err_resp(err);
    }

    let fast = pace == InputPace::Fast;
    let focus_pump_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 15,
        InputPace::Slow => 30,
    };
    let shift_pump_ms = match pace {
        InputPace::Fast => 1,
        InputPace::Compat => 4,
        InputPace::Slow => 12,
    };
    let paste_clip_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 12,
        InputPace::Slow => 25,
    };
    let paste_mod_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 12,
        InputPace::Slow => 25,
    };
    let paste_hold_ms = match pace {
        InputPace::Fast => 8,
        InputPace::Compat => 20,
        InputPace::Slow => 80,
    };
    let paste_rel_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 8,
        InputPace::Slow => 20,
    };
    let paste_after_ms = match pace {
        InputPace::Fast => 8,
        InputPace::Compat => 20,
        InputPace::Slow => 40,
    };
    let tap_shift_ms = match pace {
        InputPace::Fast => 2,
        InputPace::Compat => 8,
        InputPace::Slow => 20,
    };
    let tap_after_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 12,
        InputPace::Slow => 30,
    };
    let hk_mod_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 20,
        InputPace::Slow => 40,
    };
    let hk_hold_ms = match pace {
        InputPace::Fast => 10,
        InputPace::Compat => 30,
        InputPace::Slow => 100,
    };
    let hk_rel_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 12,
        InputPace::Slow => 25,
    };
    let hk_after_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 12,
        InputPace::Slow => 30,
    };
    let click_hold_ms = match pace {
        InputPace::Fast => 8,
        InputPace::Compat => 50,
        InputPace::Slow => 110,
    };
    let click_rel_ms = match pace {
        InputPace::Fast => 2,
        InputPace::Compat => 8,
        InputPace::Slow => 20,
    };
    let click_gap_ms = match pace {
        InputPace::Fast => 20,
        InputPace::Compat => 50,
        InputPace::Slow => 80,
    };
    let aux_tap_ms = match pace {
        InputPace::Fast => 4,
        InputPace::Compat => 20,
        InputPace::Slow => 60,
    };

    // Reject absolute pointer targeting on locked pointers before any side
    // effects (even when focus_click == 0, since pointer_move would emit
    // unintended relative motion while locked).
    if (x.is_some() || y.is_some()) && state.pointer_constraint_kind() == Some("locked") {
        return err_resp(Error::InvalidArgument(
            "pointer is locked by the focused client; x/y targeting requires an unlocked pointer"
                .into(),
        ));
    }

    // Validate all action arguments and complete any host approval prompt for
    // `text_file` BEFORE focusing, moving the pointer, or sending `focus_click`.
    enum PreparedKeyAction<'a> {
        TypeFile(Vec<keys::KeyPress>),
        TypeKeys(&'a str, Vec<keys::KeyPress>),
        TypePaste(&'a str),
        Tap(&'a str, keys::KeyPress),
        Down(&'a str, keys::KeyPress),
        Up(&'a str, keys::KeyPress),
        Hotkey(&'a str, Vec<u32>, keys::KeyPress),
        ReleaseAll,
    }

    let prepared = match action {
        KeyOp::Type => {
            if let Some(raw_file) = text_file {
                if text.is_some() {
                    return err_resp(Error::InvalidArgument(
                        "specify either text or text_file, not both".into(),
                    ));
                }
                let canon = match access::validate_type_file_path(
                    raw_file,
                    &config.host_home,
                    &config.paths,
                ) {
                    Ok(c) => c,
                    Err(err) => return err_resp(err),
                };
                // Open with O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK BEFORE prompting
                // so the file cannot be swapped to a symlink/FIFO or grown during
                // the prompt.
                let fd = match open(
                    &canon,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(err) => {
                        return err_resp(Error::Io {
                            path: canon,
                            source: err.into(),
                        });
                    }
                };
                let file = fs::File::from(fd);
                let meta = match file.metadata() {
                    Ok(m) => m,
                    Err(source) => {
                        return err_resp(Error::Io {
                            path: canon,
                            source,
                        });
                    }
                };
                if !meta.is_file() {
                    return err_resp(Error::InvalidArgument(format!(
                        "text_file '{}' must be a regular file",
                        canon.display()
                    )));
                }
                if meta.len() > access::MAX_TYPE_FILE_BYTES {
                    return err_resp(Error::InvalidArgument(format!(
                        "text_file '{}' exceeds {} byte limit",
                        canon.display(),
                        access::MAX_TYPE_FILE_BYTES
                    )));
                }
                let preapproved = access::is_type_file_preapproved(
                    &canon,
                    &config.paths,
                    &config.policy.allow_type_file_dirs,
                );
                if !preapproved {
                    if let Some(last_denied) = state.last_access_denial {
                        let elapsed = last_denied.elapsed().as_secs();
                        if elapsed < access::DENIAL_COOLDOWN_SECS {
                            let wait = access::DENIAL_COOLDOWN_SECS - elapsed;
                            return err_resp(Error::InvalidArgument(format!(
                                "access request was recently denied; wait {wait}s before requesting again"
                            )));
                        }
                    }
                    if !access::has_host_display() {
                        return err_resp(Error::Protocol(
                            "cannot display interactive approval overlay for text_file because no host WAYLAND_DISPLAY or DISPLAY is available; start unbox with --allow-type-file <DIR> or stage the file into /sandbox/in".into(),
                        ));
                    }
                    let nonce = match access::generate_request_nonce() {
                        Ok(n) => n,
                        Err(err) => return err_resp(err),
                    };
                    let spec = AccessPromptSpec {
                        request_id: nonce,
                        session_id: config.session_id.clone(),
                        reason: format!(
                            "Type contents of host file '{}' into the focused window (contents are never shown to the agent)",
                            canon.display()
                        ),
                        net: false,
                        mounts: Vec::new(),
                        type_file: Some(canon.clone()),
                        timeout_secs: access::PROMPT_TIMEOUT_SECS,
                    };
                    let prompt_outcome = match run_host_prompt(
                        &spec,
                        config,
                        ctrl,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    ) {
                        Ok(o) => o,
                        Err(err) => return err_resp(err),
                    };
                    if !prompt_outcome.approved {
                        state.last_access_denial = Some(Instant::now());
                        return err_resp(Error::Protocol(format!(
                            "host user {} typing file '{}'",
                            prompt_outcome.status.as_str(),
                            canon.display()
                        )));
                    }
                }
                let mut bytes = Vec::new();
                if let Err(source) = file
                    .take(access::MAX_TYPE_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                {
                    return err_resp(Error::Io {
                        path: canon,
                        source,
                    });
                }
                if bytes.len() as u64 > access::MAX_TYPE_FILE_BYTES {
                    return err_resp(Error::InvalidArgument(format!(
                        "text_file '{}' exceeds {} byte limit",
                        canon.display(),
                        access::MAX_TYPE_FILE_BYTES
                    )));
                }
                let raw_text = match String::from_utf8(bytes) {
                    Ok(s) => s,
                    Err(_) => {
                        return err_resp(Error::InvalidArgument(
                            "text_file must contain valid UTF-8 text".into(),
                        ));
                    }
                };
                let secret_text = raw_text.trim_end_matches(['\r', '\n']);
                let presses: Vec<keys::KeyPress> = match secret_text
                    .chars()
                    .map(|ch| {
                        keys::lookup_char(ch).ok_or_else(|| {
                            Error::InvalidArgument(
                                "text_file contains a character unsupported by method='keys'"
                                    .into(),
                            )
                        })
                    })
                    .collect::<Result<_>>()
                {
                    Ok(p) => p,
                    Err(err) => return err_resp(err),
                };
                PreparedKeyAction::TypeFile(presses)
            } else {
                let Some(text) = text else {
                    return err_resp(Error::InvalidArgument("text is required".into()));
                };
                if text.len() > 65_536 {
                    return err_resp(Error::InvalidArgument("text exceeds 65536 bytes".into()));
                }
                let use_paste = match method.unwrap_or("auto") {
                    "paste" => true,
                    "keys" => false,
                    _ => !text.is_ascii() || text.len() > 128,
                };
                if use_paste {
                    PreparedKeyAction::TypePaste(text)
                } else {
                    let presses: Vec<keys::KeyPress> = match text
                        .chars()
                        .map(|ch| {
                            keys::lookup_char(ch).ok_or_else(|| {
                                Error::InvalidArgument(format!("unmapped char: {ch:?}"))
                            })
                        })
                        .collect::<Result<_>>()
                    {
                        Ok(p) => p,
                        Err(err) => return err_resp(err),
                    };
                    PreparedKeyAction::TypeKeys(text, presses)
                }
            }
        }
        KeyOp::Tap => {
            let Some(name) = key else {
                return err_resp(Error::InvalidArgument("key is required".into()));
            };
            match keys::lookup_key(name) {
                Ok(kp) => PreparedKeyAction::Tap(name, kp),
                Err(err) => return err_resp(err),
            }
        }
        KeyOp::Down => {
            let Some(name) = key else {
                return err_resp(Error::InvalidArgument("key is required".into()));
            };
            match keys::lookup_key(name) {
                Ok(kp) => PreparedKeyAction::Down(name, kp),
                Err(err) => return err_resp(err),
            }
        }
        KeyOp::Up => {
            let Some(name) = key else {
                return err_resp(Error::InvalidArgument("key is required".into()));
            };
            match keys::lookup_key(name) {
                Ok(kp) => PreparedKeyAction::Up(name, kp),
                Err(err) => return err_resp(err),
            }
        }
        KeyOp::Hotkey => {
            let Some(raw) = combo else {
                return err_resp(Error::InvalidArgument("combo is required".into()));
            };
            match keys::parse_combo(raw) {
                Ok((mods, kp)) => PreparedKeyAction::Hotkey(raw, mods, kp),
                Err(err) => return err_resp(err),
            }
        }
        KeyOp::ReleaseAll => PreparedKeyAction::ReleaseAll,
    };

    let origin = if window_id.is_some() || window_query.is_some() {
        match state.resolve_window(window_id, window_query) {
            Ok(w) => {
                if state.focused_window_id != Some(w.id) {
                    let _ = state.focus_window_by_id(w.id);
                    pump_for(
                        Duration::from_millis(focus_pump_ms),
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
        if state.focused_window_id.is_none()
            && let Some(first_id) = state.windows.last().map(|w| w.id)
        {
            let _ = state.focus_window_by_id(first_id);
            pump_for(
                Duration::from_millis(focus_pump_ms),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        }
        (0, 0)
    };

    // Optional pre-keyboard pointer targeting for pointer-routed apps.
    if let (Some(px), Some(py)) = (x, y) {
        if state.pointer_constraint_kind() == Some("locked") {
            return err_resp(Error::InvalidArgument(
                "pointer is locked by the focused client; x/y targeting requires an unlocked pointer"
                    .into(),
            ));
        }
        let cur_x = state.pointer_pos.x.round() as i32;
        let cur_y = state.pointer_pos.y.round() as i32;
        let hover_dwell = if fast { 0 } else { 25 };
        move_pointer_with_hover(
            (cur_x, cur_y),
            (px + origin.0, py + origin.1),
            hover_dwell,
            fast,
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }

    let popups_before = state.list_popups().len();
    let want_diff = check_change || expect_change || after != AfterAction::None;
    let before = if want_diff {
        state.render_rgba(None).ok()
    } else {
        None
    };
    let before_gen = state.frame_gen;

    let delay = Duration::from_millis(delay_ms.clamp(1, 250));
    let outcome: Result<serde_json::Value> = (|| {
        if focus_click > 0 {
            let btn = keys::mouse_button_code(1)?;
            let [fx, fy] = state.pointer_xy();
            state.last_click_pos = Some([fx, fy]);
            state.emit_event(AgentEventKind::Click {
                x: fx,
                y: fy,
                button: 1,
                count: focus_click,
            });
            for i in 0..focus_click {
                state.pointer_button(btn, true);
                pump_for(
                    Duration::from_millis(click_hold_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.pointer_button(btn, false);
                pump_for(
                    Duration::from_millis(click_rel_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if i + 1 < focus_click {
                    pump_for(
                        Duration::from_millis(click_gap_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
            }
            pump_for(
                Duration::from_millis(focus_pump_ms),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        }

        let mut res = match prepared {
            PreparedKeyAction::TypeFile(presses) => {
                if clear {
                    send_clear_field(
                        hk_mod_ms,
                        hk_hold_ms,
                        hk_rel_ms,
                        hk_after_ms,
                        aux_tap_ms,
                        tap_after_ms,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                let chars = presses.len();
                state.emit_event(AgentEventKind::Type {
                    summary: "<redacted file>".into(),
                    chars,
                    method: "keys".into(),
                });
                let shift_was_held = state.pressed_evdev.contains(&keys::EVDEV_LEFTSHIFT);
                let mut shift_held = shift_was_held;
                for kp in presses {
                    if kp.shift && !shift_held {
                        state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
                        shift_held = true;
                        pump_for(
                            Duration::from_millis(shift_pump_ms),
                            display,
                            wl_listener,
                            state,
                            last_frame_tick,
                        );
                    } else if !kp.shift && shift_held {
                        state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
                        shift_held = false;
                        pump_for(
                            Duration::from_millis(shift_pump_ms),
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
                if shift_held != shift_was_held {
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, shift_was_held);
                    pump_for(
                        Duration::from_millis(shift_pump_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                if submit {
                    send_submit_return(
                        aux_tap_ms,
                        tap_after_ms,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                json!({
                    "ok": true,
                    "typed_file": true,
                    "chars": chars,
                    "method": "keys",
                })
            }
            PreparedKeyAction::TypeKeys(text, presses) => {
                if clear {
                    send_clear_field(
                        hk_mod_ms,
                        hk_hold_ms,
                        hk_rel_ms,
                        hk_after_ms,
                        aux_tap_ms,
                        tap_after_ms,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                state.emit_event(AgentEventKind::Type {
                    summary: preview_text(text, 32),
                    chars: text.chars().count(),
                    method: "keys".into(),
                });
                let shift_was_held = state.pressed_evdev.contains(&keys::EVDEV_LEFTSHIFT);
                let mut shift_held = shift_was_held;
                for kp in presses {
                    if kp.shift && !shift_held {
                        state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
                        shift_held = true;
                        pump_for(
                            Duration::from_millis(shift_pump_ms),
                            display,
                            wl_listener,
                            state,
                            last_frame_tick,
                        );
                    } else if !kp.shift && shift_held {
                        state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
                        shift_held = false;
                        pump_for(
                            Duration::from_millis(shift_pump_ms),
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
                if shift_held != shift_was_held {
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, shift_was_held);
                    pump_for(
                        Duration::from_millis(shift_pump_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                if submit {
                    send_submit_return(
                        aux_tap_ms,
                        tap_after_ms,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                json!({"ok": true, "chars": text.chars().count(), "method": "keys"})
            }
            PreparedKeyAction::TypePaste(text) => {
                if clear {
                    send_clear_field(
                        hk_mod_ms,
                        hk_hold_ms,
                        hk_rel_ms,
                        hk_after_ms,
                        aux_tap_ms,
                        tap_after_ms,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                state.emit_event(AgentEventKind::Type {
                    summary: preview_text(text, 32),
                    chars: text.chars().count(),
                    method: "paste".into(),
                });
                let v_code = keys::lookup_char('v').map(|kp| kp.evdev).unwrap_or(47);
                state.set_clipboard(text.to_string());
                pump_for(
                    Duration::from_millis(paste_clip_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                let pressed_ctrl = !state.pressed_evdev.contains(&keys::EVDEV_LEFTCTRL);
                if pressed_ctrl {
                    state.send_evdev(keys::EVDEV_LEFTCTRL, true);
                    pump_for(
                        Duration::from_millis(paste_mod_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                state.send_evdev(v_code, true);
                pump_for(
                    Duration::from_millis(paste_hold_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(v_code, false);
                pump_for(
                    Duration::from_millis(paste_rel_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if pressed_ctrl {
                    state.send_evdev(keys::EVDEV_LEFTCTRL, false);
                }
                pump_for(
                    Duration::from_millis(paste_after_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                if submit {
                    send_submit_return(
                        aux_tap_ms,
                        tap_after_ms,
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                json!({"ok": true, "chars": text.chars().count(), "method": "paste"})
            }
            PreparedKeyAction::Tap(name, kp) => {
                let tap_hold = Duration::from_millis(hold_ms.unwrap_or(delay_ms).clamp(1, 10_000));
                state.emit_event(AgentEventKind::Key {
                    action: "key".into(),
                    label: name.to_string(),
                });
                let pressed_shift =
                    kp.shift && !state.pressed_evdev.contains(&keys::EVDEV_LEFTSHIFT);
                if pressed_shift {
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
                    pump_for(
                        Duration::from_millis(tap_shift_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                }
                state.send_evdev(kp.evdev, true);
                pump_for(tap_hold, display, wl_listener, state, last_frame_tick);
                state.send_evdev(kp.evdev, false);
                if pressed_shift {
                    pump_for(
                        Duration::from_millis(tap_shift_ms),
                        display,
                        wl_listener,
                        state,
                        last_frame_tick,
                    );
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, false);
                }
                pump_for(
                    Duration::from_millis(tap_after_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                json!({"ok": true, "key": name, "hold_ms": tap_hold.as_millis() as u64})
            }
            PreparedKeyAction::Down(name, kp) => {
                state.emit_event(AgentEventKind::Key {
                    action: "down".into(),
                    label: name.to_string(),
                });
                state.send_evdev(kp.evdev, true);
                pump_wayland(display, wl_listener, state, last_frame_tick);
                json!({"ok": true, "key": name, "state": "down"})
            }
            PreparedKeyAction::Up(name, kp) => {
                state.emit_event(AgentEventKind::Key {
                    action: "up".into(),
                    label: name.to_string(),
                });
                state.send_evdev(kp.evdev, false);
                pump_wayland(display, wl_listener, state, last_frame_tick);
                json!({"ok": true, "key": name, "state": "up"})
            }
            PreparedKeyAction::Hotkey(raw, mods, kp) => {
                let need_implicit_shift = kp.shift
                    && !mods.contains(&keys::EVDEV_LEFTSHIFT)
                    && !mods.contains(&keys::EVDEV_RIGHTSHIFT);
                state.emit_event(AgentEventKind::Hotkey {
                    combo: raw.to_string(),
                });
                let mut newly_pressed = Vec::new();
                for &m in &mods {
                    if !state.pressed_evdev.contains(&m) {
                        state.send_evdev(m, true);
                        newly_pressed.push(m);
                    }
                }
                if need_implicit_shift && !state.pressed_evdev.contains(&keys::EVDEV_LEFTSHIFT) {
                    state.send_evdev(keys::EVDEV_LEFTSHIFT, true);
                    newly_pressed.push(keys::EVDEV_LEFTSHIFT);
                }
                // Flush and wait briefly so Wayland clients apply wl_keyboard.modifiers
                // with an earlier timestamp before receiving the main key press.
                pump_for(
                    Duration::from_millis(hk_mod_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(kp.evdev, true);
                pump_for(
                    Duration::from_millis(hk_hold_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                state.send_evdev(kp.evdev, false);
                pump_for(
                    Duration::from_millis(hk_rel_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                for &m in newly_pressed.iter().rev() {
                    state.send_evdev(m, false);
                }
                pump_for(
                    Duration::from_millis(hk_after_ms),
                    display,
                    wl_listener,
                    state,
                    last_frame_tick,
                );
                json!({"ok": true, "combo": raw})
            }
            PreparedKeyAction::ReleaseAll => {
                let released = state.release_all_keys();
                state.emit_event(AgentEventKind::Key {
                    action: "release".into(),
                    label: format!("{released} keys"),
                });
                pump_wayland(display, wl_listener, state, last_frame_tick);
                json!({"ok": true, "released": released})
            }
        };

        if let Some(obj) = res.as_object_mut() {
            if focus_click > 0 {
                obj.insert("focus_clicked".into(), json!(focus_click));
            }
            if clear {
                obj.insert("cleared".into(), json!(true));
            }
            if submit {
                obj.insert("submitted".into(), json!(true));
            }
        }
        Ok(res)
    })();

    finish_with_change_check(
        outcome,
        before,
        before_gen,
        popups_before,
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
        config,
        ctrl,
        display,
        wl_listener,
        state,
        last_frame_tick,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_clear_field(
    hk_mod_ms: u64,
    hk_hold_ms: u64,
    hk_rel_ms: u64,
    hk_after_ms: u64,
    tap_hold_ms: u64,
    tap_after_ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let a_code = keys::lookup_char('a').map(|kp| kp.evdev).unwrap_or(30);
    let bs_code = keys::lookup_key("BackSpace")
        .map(|kp| kp.evdev)
        .unwrap_or(14);
    let pressed_ctrl = !state.pressed_evdev.contains(&keys::EVDEV_LEFTCTRL);
    if pressed_ctrl {
        state.send_evdev(keys::EVDEV_LEFTCTRL, true);
        pump_for(
            Duration::from_millis(hk_mod_ms),
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
    }
    state.send_evdev(a_code, true);
    pump_for(
        Duration::from_millis(hk_hold_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    state.send_evdev(a_code, false);
    pump_for(
        Duration::from_millis(hk_rel_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    if pressed_ctrl {
        state.send_evdev(keys::EVDEV_LEFTCTRL, false);
    }
    pump_for(
        Duration::from_millis(hk_after_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    state.send_evdev(bs_code, true);
    pump_for(
        Duration::from_millis(tap_hold_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    state.send_evdev(bs_code, false);
    pump_for(
        Duration::from_millis(tap_after_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
}

fn send_submit_return(
    tap_hold_ms: u64,
    tap_after_ms: u64,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let ret_code = keys::lookup_key("Return").map(|kp| kp.evdev).unwrap_or(28);
    state.send_evdev(ret_code, true);
    pump_for(
        Duration::from_millis(tap_hold_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
    state.send_evdev(ret_code, false);
    pump_for(
        Duration::from_millis(tap_after_ms),
        display,
        wl_listener,
        state,
        last_frame_tick,
    );
}

fn read_clipboard_bytes(
    requested_mime: Option<&str>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> Result<(String, Vec<u8>, bool)> {
    if !state.client_owns_clipboard && !state.x11_owns_clipboard {
        return match state.lookup_compositor_clipboard(requested_mime) {
            Some((mime, bytes)) => Ok((mime, bytes.to_vec(), false)),
            None => Ok((
                requested_mime
                    .unwrap_or("text/plain;charset=utf-8")
                    .to_string(),
                Vec::new(),
                false,
            )),
        };
    }

    let target_mime = if let Some(req) = requested_mime {
        req.to_string()
    } else {
        let (avail, _) = state.clipboard_mimes();
        let preferred_text = crate::state::TEXT_CLIPBOARD_MIMES
            .iter()
            .find(|&&m| avail.iter().any(|a| a == m))
            .copied();
        if let Some(t) = preferred_text {
            t.to_string()
        } else if let Some(first) = avail.into_iter().next() {
            first
        } else if state.x11_owns_clipboard {
            "UTF8_STRING".to_string()
        } else {
            "text/plain;charset=utf-8".to_string()
        }
    };

    let (read_fd, write_fd) = pipe_with(PipeFlags::CLOEXEC)
        .map_err(|err| Error::Protocol(format!("clipboard pipe failed: {err}")))?;
    if state.x11_owns_clipboard {
        let sent = if let (Some(wm), Some(xloop)) =
            (state.x11_wm.as_mut(), state.xwayland_loop.as_ref())
        {
            wm.send_selection(
                SelectionTarget::Clipboard,
                target_mime.clone(),
                write_fd,
                xloop.handle(),
            )
            .is_ok()
        } else {
            false
        };
        if !sent {
            return Ok((target_mime, Vec::new(), false));
        }
    } else {
        let seat = state.seat.clone();
        let req_res = request_data_device_client_selection(&seat, target_mime.clone(), write_fd);
        if req_res.is_err() {
            return Ok((target_mime, Vec::new(), false));
        }
    }

    let max_clip = crate::state::MAX_CLIPBOARD_BYTES;
    let mut reader = fs::File::from(read_fd);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_millis(500);

    let truncated = loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        let now = Instant::now();
        if now >= deadline {
            break true;
        }
        let rem = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(16));
        let ts = poll_timeout(rem);
        let _ = display.flush_clients();
        let backend_fd = display.backend().poll_fd();
        let pipe_ready = {
            let xwl_fd = state.xwayland_poll_fd();
            let mut fds = Vec::with_capacity(4);
            fds.push(PollFd::new(&reader, PollFlags::IN));
            fds.push(PollFd::new(wl_listener, PollFlags::IN));
            fds.push(PollFd::new(&backend_fd, PollFlags::IN));
            if let Some(ref xwl) = xwl_fd {
                fds.push(PollFd::new(xwl, PollFlags::IN));
            }
            let _ = poll(&mut fds, Some(&ts));
            fds[0].revents()
        };
        if pipe_ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            match reader.read(&mut chunk) {
                Ok(0) => return Ok((target_mime, buf, false)),
                Ok(n) => {
                    let room = max_clip.saturating_sub(buf.len());
                    if n > room {
                        buf.extend_from_slice(&chunk[..room]);
                        return Ok((target_mime, buf, true));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() >= max_clip {
                        return Ok((target_mime, buf, true));
                    }
                }
                Err(_) => break !buf.is_empty(),
            }
        }
    };
    Ok((target_mime, buf, truncated))
}

fn write_regular_file_nofollow(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let out_path = dir.join(name);
    let dir_fd = open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| Error::Io {
        path: dir.to_path_buf(),
        source: err.into(),
    })?;
    let fd = openat(
        &dir_fd,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|err| Error::Io {
        path: out_path.clone(),
        source: err.into(),
    })?;
    let mut file = fs::File::from(fd);
    let meta = file.metadata().map_err(|source| Error::Io {
        path: out_path.clone(),
        source,
    })?;
    if !meta.is_file() {
        return Err(Error::InvalidArgument(format!(
            "clipboard save target '{}' is not a regular file",
            out_path.display()
        )));
    }
    file.set_len(0).map_err(|source| Error::Io {
        path: out_path.clone(),
        source,
    })?;
    file.write_all(bytes).map_err(|source| Error::Io {
        path: out_path.clone(),
        source,
    })?;
    Ok(out_path)
}

#[allow(clippy::too_many_arguments)]
fn handle_clipboard_read(
    requested_mime: Option<&str>,
    save_name: Option<&str>,
    encoding: Option<&str>,
    config: &DaemonConfig,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if let Some(name) = save_name
        && (name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']))
    {
        return err_resp(Error::InvalidArgument(format!(
            "invalid clipboard save_name '{name}'; must be a single filename"
        )));
    }
    let (mimes, owner) = state.clipboard_mimes();
    let (mime, bytes, truncated) =
        match read_clipboard_bytes(requested_mime, display, wl_listener, state, last_frame_tick) {
            Ok(v) => v,
            Err(err) => return err_resp(err),
        };
    state.emit_event(AgentEventKind::Clipboard {
        action: "read".into(),
        bytes: bytes.len(),
    });

    let mut data = json!({
        "ok": true,
        "mime": mime,
        "mimes": mimes,
        "owner": owner,
        "bytes": bytes.len(),
    });
    if truncated && let Some(obj) = data.as_object_mut() {
        obj.insert("truncated".into(), json!(true));
    }

    if let Some(name) = save_name {
        let out_path = match write_regular_file_nofollow(&config.paths.out, name, &bytes) {
            Ok(p) => p,
            Err(err) => return err_resp(err),
        };
        let digest = format!("{:x}", Sha256::digest(&bytes));
        if let Some(obj) = data.as_object_mut() {
            obj.insert("path".into(), json!(out_path.display().to_string()));
            obj.insert("sha256".into(), json!(&digest[..16]));
        }
    }

    let enc = encoding.unwrap_or("auto");
    let is_image = matches!(
        mime.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/webp"
    );
    let is_text = crate::state::is_plain_text_mime(&mime)
        || mime.to_ascii_lowercase().starts_with("text/")
        || mime.eq_ignore_ascii_case("application/json");

    if enc == "base64" {
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "base64".into(),
                json!(base64::engine::general_purpose::STANDARD.encode(&bytes)),
            );
        }
        return DaemonResponse::Ok { data };
    }

    if is_image && !bytes.is_empty() && save_name.is_none() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return DaemonResponse::Batch {
            data,
            image_base64: Some(b64),
            mime: Some(mime),
        };
    }

    if enc == "utf8" || is_text || bytes.is_empty() {
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "text".into(),
                json!(String::from_utf8_lossy(&bytes).into_owned()),
            );
        }
        return DaemonResponse::Ok { data };
    }

    if let Ok(s) = std::str::from_utf8(&bytes) {
        if let Some(obj) = data.as_object_mut() {
            obj.insert("text".into(), json!(s));
        }
    } else if save_name.is_none()
        && let Some(obj) = data.as_object_mut()
    {
        obj.insert(
            "base64".into(),
            json!(base64::engine::general_purpose::STANDARD.encode(&bytes)),
        );
    }
    DaemonResponse::Ok { data }
}

#[allow(clippy::too_many_arguments)]
fn handle_request_human(
    reason: String,
    timeout_ms: u64,
    after: AfterAction,
    grid: u32,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    let clean_reason: String = reason
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect();
    if clean_reason.is_empty() {
        return err_resp(Error::InvalidArgument(
            "request_human requires a non-empty reason".into(),
        ));
    }
    if after == AfterAction::RegionCrop {
        return err_resp(Error::InvalidArgument(
            "request_human does not support after='region_crop'".into(),
        ));
    }
    let before_frame = (after == AfterAction::ChangedCrop)
        .then(|| state.render_rgba(None).ok())
        .flatten();
    let timeout_clamped = timeout_ms.clamp(5_000, 600_000);
    let started_at = Instant::now();
    let deadline = started_at + Duration::from_millis(timeout_clamped);

    state.pending_human_action = None;
    state.active_human_request = Some(crate::state::ActiveHumanRequest {
        reason: clean_reason.clone(),
        started_at,
        timeout_ms: timeout_clamped,
    });
    state
        .watch
        .broadcast_human_request(true, Some(clean_reason.clone()), Some(timeout_clamped));
    spawn_desktop_notification(&config.session_id, &clean_reason);
    state.emit_event(AgentEventKind::Wait {
        kind: "human".into(),
        detail: preview_text(&clean_reason, 36),
    });

    let mut outcome = "timed_out";
    while Instant::now() < deadline && !ctrl.shutdown_requested {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        service_ctl_during_wait(ctrl, state, config);
        if ctrl.shutdown_requested {
            outcome = "cancelled";
            break;
        }
        if let Some(action) = state.pending_human_action.take() {
            outcome = match action {
                unbox_core::HumanControlAction::Resume => "resumed",
                unbox_core::HumanControlAction::Cancel => "cancelled",
            };
            break;
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        wait_wayland_or_timeout(
            display,
            wl_listener,
            ctrl,
            state,
            rem,
            last_frame_tick,
            !state.windows.is_empty() || state.watch.has_subscribers(),
        );
    }

    // Always clean up active human request state and release any held human keys/buttons.
    state.active_human_request = None;
    state.pending_human_action = None;
    state.release_all_keys();
    state.release_all_pointer_buttons();
    state.watch.broadcast_human_request(false, None, None);

    let data = json!({
        "ok": outcome == "resumed",
        "status": outcome,
        "reason": clean_reason,
        "elapsed_ms": started_at.elapsed().as_millis() as u64,
    });
    if after != AfterAction::None {
        flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
        let cbox = if after == AfterAction::ChangedCrop {
            compute_screen_changed_box(before_frame.as_ref(), state)
        } else {
            None
        };
        return attach_after_capture(data, after, cbox, None, true, 24, grid, config, state);
    }
    DaemonResponse::Ok { data }
}

struct BgStderrCapture {
    buf: Arc<Mutex<VecDeque<u8>>>,
    capturing: Arc<AtomicBool>,
}

impl BgStderrCapture {
    fn spawn<R: Read + Send + 'static>(mut pipe: R, max_bytes: usize) -> Self {
        let buf = Arc::new(Mutex::new(VecDeque::with_capacity(max_bytes.min(4096))));
        let capturing = Arc::new(AtomicBool::new(true));
        let buf_bg = Arc::clone(&buf);
        let cap_bg = Arc::clone(&capturing);
        let _ = thread::Builder::new()
            .name("unbox-bg-stderr".into())
            .spawn(move || {
                let mut chunk = [0u8; 4096];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if cap_bg.load(Ordering::Relaxed)
                                && let Ok(mut guard) = buf_bg.lock()
                            {
                                let slice = if n >= max_bytes {
                                    guard.clear();
                                    &chunk[n - max_bytes..n]
                                } else {
                                    let overflow =
                                        guard.len().saturating_add(n).saturating_sub(max_bytes);
                                    if overflow > 0 {
                                        guard.drain(..overflow);
                                    }
                                    &chunk[..n]
                                };
                                guard.extend(slice.iter().copied());
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            });
        Self { buf, capturing }
    }

    fn take_tail_and_stop(&self) -> Option<String> {
        self.capturing.store(false, Ordering::Relaxed);
        let Ok(mut guard) = self.buf.lock() else {
            return None;
        };
        let bytes: Vec<u8> = guard.drain(..).collect();
        guard.shrink_to_fit();
        if bytes.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
    }

    fn stop_discarding(&self) {
        self.capturing.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.buf.lock() {
            guard.clear();
            guard.shrink_to_fit();
        }
    }
}

struct NonblockingPipeBuffer {
    pipe: Option<std::fs::File>,
    buf: Vec<u8>,
    max_bytes: usize,
    truncated: bool,
    eof: bool,
}

impl NonblockingPipeBuffer {
    fn new(file: Option<std::fs::File>, max_bytes: usize) -> Self {
        if let Some(ref f) = file {
            set_fd_nonblocking(f);
        }
        Self {
            eof: file.is_none(),
            pipe: file,
            buf: Vec::new(),
            max_bytes,
            truncated: false,
        }
    }

    fn drain_available(&mut self) -> bool {
        let Some(ref mut f) = self.pipe else {
            self.eof = true;
            return false;
        };
        let mut read_any = false;
        let mut chunk = [0u8; 8192];
        loop {
            match f.read(&mut chunk) {
                Ok(0) => {
                    self.eof = true;
                    self.pipe = None;
                    break;
                }
                Ok(n) => {
                    read_any = true;
                    let room = self.max_bytes.saturating_sub(self.buf.len());
                    if room > 0 {
                        let take = n.min(room);
                        self.buf.extend_from_slice(&chunk[..take]);
                        if n > take {
                            self.truncated = true;
                        }
                    } else {
                        self.truncated = true;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.eof = true;
                    self.pipe = None;
                    break;
                }
            }
        }
        read_any
    }

    fn into_string(self) -> String {
        let mut s = String::from_utf8_lossy(&self.buf).into_owned();
        if self.truncated {
            s.push_str("\n... [truncated at 1 MiB]");
        }
        s
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_exec(
    command: String,
    background: bool,
    timeout_ms: u64,
    cwd: Option<String>,
    wait_window_ms: u64,
    maximize: bool,
    after: AfterAction,
    grid: u32,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if after == AfterAction::RegionCrop {
        return err_resp(Error::InvalidArgument(
            "exec does not support after='region_crop' (use 'thumbnail', 'full', or 'changed_crop')"
                .into(),
        ));
    }
    let before_frame = (after == AfterAction::ChangedCrop)
        .then(|| state.render_rgba(None).ok())
        .flatten();
    let exe = match unbox_sandbox::ns::current_exe_path() {
        Ok(p) => p,
        Err(err) => return err_resp(Error::Protocol(format!("current_exe failed: {err}"))),
    };
    state.emit_event(AgentEventKind::Exec {
        command: preview_text(&command, 48),
        background,
    });
    let spec = LaunchSpec {
        command,
        cwd,
        host_home: config.host_home.clone(),
        paths: config.paths.clone(),
        policy: config.policy.clone(),
        x11_display: state.xwayland_display,
        x11_socket: state.xwayland_socket_path(),
    };
    let spec_json = match serde_json::to_string(&spec) {
        Ok(s) => s,
        Err(err) => return err_resp(Error::Protocol(format!("serialize spec failed: {err}"))),
    };

    let mut cmd = Command::new(exe);
    cmd.arg("internal-sandbox")
        .env(ENV_SPEC, spec_json)
        .stdin(Stdio::null())
        .process_group(0);

    if background {
        let existing_ids: Vec<u64> = state.list_windows().into_iter().map(|w| w.id).collect();
        cmd.stdout(Stdio::null());
        if wait_window_ms > 0 {
            cmd.stderr(Stdio::piped());
        } else {
            cmd.stderr(Stdio::null());
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => return err_resp(Error::Sandbox(format!("spawn failed: {err}"))),
        };
        let pid = child.id();
        let stderr_cap = child
            .stderr
            .take()
            .map(|pipe| BgStderrCapture::spawn(pipe, 4096));
        state.bg_children.push(child);

        if wait_window_ms > 0 {
            let mut deadline = Instant::now() + Duration::from_millis(wait_window_ms.min(15_000));
            let mut exited_zero = false;
            while Instant::now() < deadline && !ctrl.shutdown_requested {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                service_ctl_during_wait(ctrl, state, config);
                if ctrl.shutdown_requested {
                    break;
                }
                let wins = state.list_windows();
                if let Some(new_win) = wins.into_iter().find(|w| !existing_ids.contains(&w.id)) {
                    let maximized = maximize && state.maximize_window_by_id(new_win.id).is_ok();
                    if maximized {
                        pump_wayland(display, wl_listener, state, last_frame_tick);
                    }
                    // Wait within the remaining budget (up to 4s after window creation)
                    // until the window commits a non-zero, non-uniform painted frame so
                    // the caller's first screenshot is not an uninitialized blank surface.
                    let paint_deadline =
                        deadline.min(Instant::now() + Duration::from_millis(4_000));
                    let mut painted = false;
                    let mut last_checked_gen = 0u64;
                    while Instant::now() < paint_deadline && !ctrl.shutdown_requested {
                        pump_wayland(display, wl_listener, state, last_frame_tick);
                        service_ctl_during_wait(ctrl, state, config);
                        if ctrl.shutdown_requested {
                            break;
                        }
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
                            ctrl,
                            state,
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
                    if let Some(ref cap) = stderr_cap {
                        cap.stop_discarding();
                    }
                    let updated = state
                        .resolve_window(Some(new_win.id), None)
                        .unwrap_or(new_win);
                    let mut data = json!({
                        "ok": true,
                        "pid": pid,
                        "background": true,
                        "window": updated,
                    });
                    if maximized && let Some(obj) = data.as_object_mut() {
                        obj.insert("maximized".into(), json!(true));
                    }
                    if after != AfterAction::None {
                        flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
                        let cbox = if after == AfterAction::ChangedCrop {
                            compute_screen_changed_box(before_frame.as_ref(), state)
                        } else {
                            None
                        };
                        return attach_after_capture(
                            data, after, cbox, None, true, 24, grid, config, state,
                        );
                    }
                    return DaemonResponse::Ok { data };
                }
                // Check if the spawned process already terminated before opening a window.
                if !exited_zero
                    && let Some(child) = state.bg_children.last_mut()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    state.bg_children.pop();
                    if !status.success() {
                        // Brief pause so the stderr reader thread drains final buffered bytes.
                        thread::sleep(Duration::from_millis(10));
                        let stderr_tail = stderr_cap
                            .as_ref()
                            .and_then(BgStderrCapture::take_tail_and_stop)
                            .unwrap_or_default();
                        let code = status.code().unwrap_or(1);
                        let mut detail = if stderr_tail.trim().is_empty() {
                            format!("background command exited immediately with code {code}")
                        } else {
                            format!(
                                "background command exited with code {code}: {}",
                                stderr_tail.trim()
                            )
                        };
                        if let Some(hint) = nested_sandbox_hint(&stderr_tail) {
                            detail.push_str(hint);
                        }
                        return err_resp(Error::Sandbox(detail));
                    }
                    // Exit 0 could be a wrapper that daemonized a GUI child; give it a brief
                    // grace window instead of blocking for the full wait_window_ms.
                    exited_zero = true;
                    deadline = deadline.min(Instant::now() + Duration::from_millis(250));
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            let stderr_tail = stderr_cap
                .as_ref()
                .and_then(BgStderrCapture::take_tail_and_stop)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if exited_zero {
                let mut data = json!({
                    "ok": true,
                    "pid": pid,
                    "background": true,
                    "exited": true,
                    "exit_code": 0,
                });
                if let Some(ref tail) = stderr_tail
                    && let Some(obj) = data.as_object_mut()
                {
                    obj.insert("stderr".into(), json!(tail));
                    if let Some(hint) = nested_sandbox_hint(tail) {
                        obj.insert("hint".into(), json!(hint.trim()));
                    }
                }
                if after != AfterAction::None {
                    flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
                    let cbox = if after == AfterAction::ChangedCrop {
                        compute_screen_changed_box(before_frame.as_ref(), state)
                    } else {
                        None
                    };
                    return attach_after_capture(
                        data, after, cbox, None, true, 24, grid, config, state,
                    );
                }
                return DaemonResponse::Ok { data };
            }
            let mut data = json!({
                "ok": true,
                "pid": pid,
                "background": true,
                "window_timed_out": true,
            });
            if let Some(ref tail) = stderr_tail
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert("stderr".into(), json!(tail));
                if let Some(hint) = nested_sandbox_hint(tail) {
                    obj.insert("hint".into(), json!(hint.trim()));
                }
            }
            if after != AfterAction::None {
                flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
                let cbox = if after == AfterAction::ChangedCrop {
                    compute_screen_changed_box(before_frame.as_ref(), state)
                } else {
                    None
                };
                return attach_after_capture(
                    data, after, cbox, None, true, 24, grid, config, state,
                );
            }
            return DaemonResponse::Ok { data };
        }

        let data = json!({"ok": true, "pid": pid, "background": true});
        if after != AfterAction::None {
            flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
            let cbox = if after == AfterAction::ChangedCrop {
                compute_screen_changed_box(before_frame.as_ref(), state)
            } else {
                None
            };
            return attach_after_capture(data, after, cbox, None, true, 24, grid, config, state);
        }
        return DaemonResponse::Ok { data };
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return err_resp(Error::Sandbox(format!("spawn failed: {err}"))),
    };
    let child_pid = child.id();

    let stdout_file = child
        .stdout
        .take()
        .map(|s| fs::File::from(std::os::fd::OwnedFd::from(s)));
    let stderr_file = child
        .stderr
        .take()
        .map(|s| fs::File::from(std::os::fd::OwnedFd::from(s)));
    let mut out_buf = NonblockingPipeBuffer::new(stdout_file, 1024 * 1024);
    let mut err_buf = NonblockingPipeBuffer::new(stderr_file, 1024 * 1024);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(100, 300_000));
    let mut timed_out = false;
    let exit_code = loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        service_ctl_during_wait(ctrl, state, config);
        out_buf.drain_available();
        err_buf.drain_available();
        if ctrl.shutdown_requested {
            timed_out = true;
            kill_child_process_group(child_pid, Signal::KILL);
            let _ = child.wait();
            break 143;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_child_process_group(child_pid, Signal::KILL);
                    let _ = child.wait();
                    break 124;
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(8));
                let _ = display.flush_clients();
                let backend_fd = display.backend().poll_fd();
                let xwl_fd = state.xwayland_poll_fd();
                let watch_fds = state.watch.subscriber_fds();
                let mut fds = Vec::with_capacity(7 + watch_fds.len() + ctrl.pending_accepts.len());
                if let Some(ref f) = out_buf.pipe {
                    fds.push(PollFd::new(f, PollFlags::IN));
                }
                if let Some(ref f) = err_buf.pipe {
                    fds.push(PollFd::new(f, PollFlags::IN));
                }
                if let Some(ctl) = ctrl.ctl_listener {
                    fds.push(PollFd::new(ctl, PollFlags::IN));
                }
                if let Some(ref sig) = ctrl.sigterm {
                    fds.push(PollFd::new(sig, PollFlags::IN));
                }
                for pending in &ctrl.pending_accepts {
                    fds.push(PollFd::new(&pending.stream, PollFlags::IN));
                }
                fds.push(PollFd::new(wl_listener, PollFlags::IN));
                fds.push(PollFd::new(&backend_fd, PollFlags::IN));
                if let Some(ref xwl) = xwl_fd {
                    fds.push(PollFd::new(xwl, PollFlags::IN));
                }
                for wfd in &watch_fds {
                    fds.push(PollFd::new(wfd, PollFlags::IN));
                }
                let ts = poll_timeout(rem);
                let _ = poll(&mut fds, Some(&ts));
            }
            Err(_) => break 1,
        }
    };

    // Bounded post-exit pipe drain so any already-buffered output is collected,
    // while a grandchild holding stdout/stderr open (e.g. under --no-sandbox)
    // can never deadlock the compositor daemon.
    let drain_deadline = Instant::now() + Duration::from_millis(50);
    while (!out_buf.eof || !err_buf.eof) && Instant::now() < drain_deadline {
        let got_out = out_buf.drain_available();
        let got_err = err_buf.drain_available();
        if out_buf.eof && err_buf.eof {
            break;
        }
        if !got_out && !got_err {
            let mut fds = Vec::with_capacity(2);
            if let Some(ref f) = out_buf.pipe {
                fds.push(PollFd::new(f, PollFlags::IN));
            }
            if let Some(ref f) = err_buf.pipe {
                fds.push(PollFd::new(f, PollFlags::IN));
            }
            if fds.is_empty() {
                break;
            }
            let rem = drain_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            let ts = poll_timeout(rem);
            let _ = poll(&mut fds, Some(&ts));
        }
    }

    let stdout = out_buf.into_string();
    let stderr = err_buf.into_string();

    let data = json!({
        "ok": !timed_out && exit_code == 0,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "stdout": stdout,
        "stderr": stderr,
    });
    if after != AfterAction::None {
        flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
        let cbox = if after == AfterAction::ChangedCrop {
            compute_screen_changed_box(before_frame.as_ref(), state)
        } else {
            None
        };
        return attach_after_capture(data, after, cbox, None, true, 24, grid, config, state);
    }
    DaemonResponse::Ok { data }
}

#[allow(clippy::too_many_arguments)]
fn move_pointer_with_hover(
    (cur_x, cur_y): (i32, i32),
    (sx, sy): (i32, i32),
    hover_ms: u64,
    fast: bool,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) {
    let dwell = hover_ms.min(500);
    // Emit a subtle 1-pixel approach step when dwelling on a new coordinate so
    // hover-triggered popup submenus register an explicit motion delta inside
    // the target item. When hover_ms is 0, move directly without extra latency.
    if dwell > 0 && (cur_x != sx || cur_y != sy) {
        let dist = (sx - cur_x).abs() + (sy - cur_y).abs();
        let approach_point = |step: i32| -> (i32, i32) {
            let ax = if cur_x < sx {
                (sx - step).max(cur_x)
            } else if cur_x > sx {
                (sx + step).min(cur_x)
            } else {
                sx
            };
            let ay = if cur_y < sy {
                (sy - step).max(cur_y)
            } else if cur_y > sy {
                (sy + step).min(cur_y)
            } else {
                sy
            };
            if ax == sx && ay == sy {
                ((sx - 1).max(0), sy)
            } else {
                (ax.max(0), ay.max(0))
            }
        };

        // On cross-panel jumps in compat mode, emit two frame-synced approach
        // motions so hover-sensitive toolkits activate the target panel and
        // arm the hovered control before button_down arrives.
        if !fast && dist > 80 {
            let (ax1, ay1) = approach_point(8);
            state.pointer_move(ax1 as f64, ay1 as f64);
            pump_for(
                Duration::from_millis(12),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            let (ax2, ay2) = approach_point(2);
            state.pointer_move(ax2 as f64, ay2 as f64);
            pump_for(
                Duration::from_millis(16),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        } else {
            let (ax, ay) = approach_point(if fast { 1 } else { 4 });
            state.pointer_move(ax as f64, ay as f64);
            pump_for(
                Duration::from_millis(if fast { 2 } else { 16 }),
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
        }
    }
    state.pointer_move(sx as f64, sy as f64);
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

fn nested_sandbox_hint(stderr: &str) -> Option<&'static str> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("suid sandbox")
        || lower.contains("setuid_sandbox")
        || lower.contains("failed to move to new namespace")
        || lower.contains("clone_newuser")
    {
        Some(
            " (hint: UnBox already enforces kernel namespace, Landlock, and seccomp isolation; binaries with an internal SUID/userns sandbox must disable their inner sandbox via their standard CLI flag, e.g. --no-sandbox)",
        )
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_wait(
    kind: WaitKind,
    window_id: Option<u64>,
    window_query: Option<&str>,
    region: Option<Rect>,
    timeout_ms: u64,
    quiet_ms: u64,
    ms: u64,
    min_change_pct: Option<f64>,
    max_change_pct: Option<f64>,
    since_last_shot: Option<bool>,
    wait_ms: u64,
    after: AfterAction,
    crop_pad: u32,
    grid: u32,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if after == AfterAction::RegionCrop && region.is_none() {
        return err_resp(Error::InvalidArgument(
            "after='region_crop' requires region [x, y, width, height]".into(),
        ));
    }
    if let Some(r) = region
        && window_id.is_none()
        && window_query.is_none()
        && (after == AfterAction::RegionCrop || matches!(kind, WaitKind::Stable | WaitKind::Change))
        && let Err(err) = validate_screen_region(r, state)
    {
        return err_resp(err);
    }
    if let Some(pct) = min_change_pct {
        if kind != WaitKind::Change {
            return err_resp(Error::InvalidArgument(
                "min_change_pct is only supported with kind='change'".into(),
            ));
        }
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            return err_resp(Error::InvalidArgument(
                "min_change_pct must be between 0 and 100".into(),
            ));
        }
    }
    if let Some(pct) = max_change_pct {
        if kind != WaitKind::Stable {
            return err_resp(Error::InvalidArgument(
                "max_change_pct is only supported with kind='stable'".into(),
            ));
        }
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            return err_resp(Error::InvalidArgument(
                "max_change_pct must be between 0 and 100".into(),
            ));
        }
    }
    if since_last_shot.is_some() && kind != WaitKind::Change {
        return err_resp(Error::InvalidArgument(
            "since_last_shot is only supported with kind='change'".into(),
        ));
    }

    let timeout = Duration::from_millis(timeout_ms.clamp(50, 300_000));
    let start = Instant::now();
    let (wait_kind, wait_detail) = match kind {
        WaitKind::Time => ("time", format!("{ms}ms")),
        WaitKind::Window => (
            "window",
            window_query
                .map(|q| preview_text(q, 24))
                .or_else(|| window_id.map(|id| format!("#{id}")))
                .unwrap_or_else(|| "any".into()),
        ),
        WaitKind::WindowGone => (
            "window_gone",
            window_query
                .map(|q| preview_text(q, 24))
                .or_else(|| window_id.map(|id| format!("#{id}")))
                .unwrap_or_else(|| "any".into()),
        ),
        WaitKind::Stable => (
            "stable",
            if let Some(pct) = max_change_pct.filter(|&p| p > 0.0) {
                format!("quiet {quiet_ms}ms, max {pct:.1}%")
            } else {
                format!("quiet {quiet_ms}ms")
            },
        ),
        WaitKind::Change => (
            "change",
            if let Some(pct) = min_change_pct.filter(|&p| p > 0.0) {
                format!("min {pct:.1}%, timeout {timeout_ms}ms")
            } else {
                format!("timeout {timeout_ms}ms")
            },
        ),
    };
    state.emit_event(AgentEventKind::Wait {
        kind: wait_kind.into(),
        detail: wait_detail,
    });
    let mut changed_box: Option<[u32; 4]> = None;
    let wait_res: Result<serde_json::Value> = (|| match kind {
        WaitKind::Time => {
            let wait = Duration::from_millis(ms.min(180_000));
            pump_for_with_ctl(
                wait,
                ctrl,
                config,
                display,
                wl_listener,
                state,
                last_frame_tick,
            );
            Ok(json!({"ok": true, "elapsed_ms": start.elapsed().as_millis() as u64}))
        }
        WaitKind::Window => {
            let deadline = start + timeout;
            while Instant::now() < deadline && !ctrl.shutdown_requested {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                service_ctl_during_wait(ctrl, state, config);
                if ctrl.shutdown_requested {
                    return Err(Error::Protocol("daemon shutting down during wait".into()));
                }
                let found = if window_id.is_some() || window_query.is_some() {
                    state.resolve_window(window_id, window_query).ok()
                } else {
                    state.list_windows().into_iter().last()
                };
                if let Some(w) = found {
                    return Ok(
                        json!({"ok": true, "window": w, "elapsed_ms": start.elapsed().as_millis() as u64}),
                    );
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            Err(Error::Timeout("timed out waiting for window".into()))
        }
        WaitKind::WindowGone => {
            let deadline = start + timeout;
            while Instant::now() < deadline && !ctrl.shutdown_requested {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                service_ctl_during_wait(ctrl, state, config);
                if ctrl.shutdown_requested {
                    return Err(Error::Protocol("daemon shutting down during wait".into()));
                }
                let still_there = if window_id.is_some() || window_query.is_some() {
                    state.resolve_window(window_id, window_query).is_ok()
                } else {
                    !state.list_windows().is_empty()
                };
                if !still_there {
                    return Ok(
                        json!({"ok": true, "gone": true, "elapsed_ms": start.elapsed().as_millis() as u64}),
                    );
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            Err(Error::Timeout(
                "timed out waiting for window to close".into(),
            ))
        }
        WaitKind::Stable => {
            let target_id = if window_id.is_some() || window_query.is_some() {
                Some(state.resolve_window(window_id, window_query)?.id)
            } else {
                None
            };
            let quiet = Duration::from_millis(quiet_ms.clamp(50, 10_000));
            let deadline = start + timeout;
            flush_frame_callbacks_now(display, wl_listener, state, last_frame_tick);

            // If called right after an input event before the client has committed
            // any new frame, wait briefly for the post-input commit before starting
            // the quiet timer so we don't declare "stable" on the pre-action frame.
            let awaiting_post_input = !state.windows.is_empty()
                && state
                    .last_input_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
                && state.frame_gen == state.last_input_frame_gen;
            if awaiting_post_input {
                let post_input_gen = state.frame_gen;
                let first_commit_deadline =
                    deadline.min(Instant::now() + Duration::from_millis(500));
                while Instant::now() < first_commit_deadline && !ctrl.shutdown_requested {
                    pump_wayland(display, wl_listener, state, last_frame_tick);
                    service_ctl_during_wait(ctrl, state, config);
                    if ctrl.shutdown_requested {
                        return Err(Error::Protocol("daemon shutting down during wait".into()));
                    }
                    if state.frame_gen != post_input_gen {
                        break;
                    }
                    let rem = first_commit_deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(16));
                    wait_wayland_or_timeout(
                        display,
                        wl_listener,
                        ctrl,
                        state,
                        rem,
                        last_frame_tick,
                        true,
                    );
                }
            }

            const STABLE_NOISE_TOL: u8 = 4;
            let max_pct = max_change_pct.unwrap_or(0.0);
            let mut prev_rgba: Vec<u8> = Vec::new();
            let mut prev_dims: (u32, u32) = (0, 0);
            let mut have_prev = false;
            let mut commits_seen = 0u64;
            let mut last_checked_gen = 0u64;
            let mut last_diff_at: Option<Instant> = None;
            let mut last_observed_pct = 0.0f64;
            let mut stable_since = Instant::now();
            while Instant::now() < deadline && !ctrl.shutdown_requested {
                pump_wayland(display, wl_listener, state, last_frame_tick);
                service_ctl_during_wait(ctrl, state, config);
                if ctrl.shutdown_requested {
                    return Err(Error::Protocol("daemon shutting down during wait".into()));
                }
                let due_for_diff = !have_prev
                    || max_pct <= 0.0
                    || last_diff_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(100))
                    || stable_since.elapsed() >= quiet;
                if (!have_prev || state.has_screen_changed_since(last_checked_gen)) && due_for_diff
                {
                    let cur_gen = state.frame_gen;
                    if have_prev {
                        commits_seen += 1;
                    }
                    let (cur_rgba, cw, ch) = capture_scoped_rgba(state, target_id, region)?;
                    last_diff_at = Some(Instant::now());
                    if !have_prev {
                        prev_rgba = cur_rgba;
                        prev_dims = (cw, ch);
                        have_prev = true;
                        last_checked_gen = cur_gen;
                        stable_since = Instant::now();
                    } else if max_pct <= 0.0 {
                        if prev_rgba == cur_rgba {
                            last_checked_gen = cur_gen;
                        } else {
                            prev_rgba = cur_rgba;
                            prev_dims = (cw, ch);
                            last_checked_gen = cur_gen;
                            stable_since = Instant::now();
                        }
                    } else if (cw, ch) != prev_dims {
                        last_observed_pct = 100.0;
                        prev_rgba = cur_rgba;
                        prev_dims = (cw, ch);
                        last_checked_gen = cur_gen;
                        stable_since = Instant::now();
                    } else {
                        let stats = capture::diff_rgba_stats(
                            &prev_rgba,
                            &cur_rgba,
                            cw,
                            ch,
                            STABLE_NOISE_TOL,
                        );
                        let pct = stats.map(|s| s.changed_pct).unwrap_or(0.0);
                        last_observed_pct = pct;
                        last_checked_gen = cur_gen;
                        if pct > max_pct {
                            prev_rgba = cur_rgba;
                            stable_since = Instant::now();
                        }
                    }
                }
                if have_prev && stable_since.elapsed() >= quiet {
                    let mut resp = json!({
                        "ok": true,
                        "stable": true,
                        "commits_seen": commits_seen,
                        "frame_age_ms": state.frame_age_ms(),
                        "elapsed_ms": start.elapsed().as_millis() as u64,
                    });
                    if max_pct > 0.0
                        && let Some(obj) = resp.as_object_mut()
                    {
                        obj.insert("last_change_pct".into(), json!(last_observed_pct));
                    }
                    return Ok(resp);
                }
                let now = Instant::now();
                let rem = deadline.saturating_duration_since(now);
                let quiet_rem = quiet.saturating_sub(stable_since.elapsed());
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    rem.min(quiet_rem).min(Duration::from_millis(50)),
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            if max_pct > 0.0 {
                Err(Error::Timeout(format!(
                    "timed out waiting for screen to stabilize <= {max_pct:.2}% (last observed: {last_observed_pct:.2}%)"
                )))
            } else {
                Err(Error::Timeout(
                    "timed out waiting for screen to stabilize".into(),
                ))
            }
        }
        WaitKind::Change => {
            const CHANGE_NOISE_TOL: u8 = 4;
            let target_id = if window_id.is_some() || window_query.is_some() {
                Some(state.resolve_window(window_id, window_query)?.id)
            } else {
                None
            };
            let threshold = min_change_pct.unwrap_or(0.0);
            let channel_tol = if threshold > 0.0 { CHANGE_NOISE_TOL } else { 0 };
            let want_last_shot = since_last_shot.unwrap_or(!state.input_since_last_shot);
            let (base_rgba, base_w, base_h, used_last_shot) = if want_last_shot {
                let from_last = state
                    .last_observed_frame
                    .as_ref()
                    .filter(|obs| obs.window_id == target_id)
                    .and_then(|obs| match region {
                        Some(r) => crop_rgba_region(&obs.rgba, obs.width, obs.height, r)
                            .ok()
                            .map(|buf| (buf, r.width, r.height)),
                        None => Some((obs.rgba.clone(), obs.width, obs.height)),
                    });
                match from_last {
                    Some((rgba, w, h)) => (rgba, w, h, true),
                    None => {
                        let (rgba, w, h) = capture_scoped_rgba(state, target_id, region)?;
                        (rgba, w, h, false)
                    }
                }
            } else {
                let (rgba, w, h) = capture_scoped_rgba(state, target_id, region)?;
                (rgba, w, h, false)
            };
            if used_last_shot {
                flush_frame_callbacks_now(display, wl_listener, state, last_frame_tick);
            }
            let mut last_checked_gen = state.frame_gen;
            let mut force_initial_check = used_last_shot;
            let mut last_diff_at: Option<Instant> = None;
            let mut last_observed_pct = 0.0f64;
            let mut peak_observed_pct = 0.0f64;
            let deadline = start + timeout;
            let mut final_deadline_checked = false;
            loop {
                if ctrl.shutdown_requested {
                    return Err(Error::Protocol("daemon shutting down during wait".into()));
                }
                pump_wayland(display, wl_listener, state, last_frame_tick);
                service_ctl_during_wait(ctrl, state, config);
                if ctrl.shutdown_requested {
                    return Err(Error::Protocol("daemon shutting down during wait".into()));
                }
                let at_deadline = Instant::now() >= deadline;
                let initial_check = force_initial_check;
                let due_for_diff = initial_check
                    || threshold <= 0.0
                    || last_diff_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(100))
                    || (at_deadline && !final_deadline_checked);
                if (initial_check || state.has_screen_changed_since(last_checked_gen))
                    && due_for_diff
                {
                    force_initial_check = false;
                    if at_deadline {
                        final_deadline_checked = true;
                    }
                    let cur_gen = state.frame_gen;
                    last_diff_at = Some(Instant::now());
                    if let Ok((after_rgba, aw, ah)) = capture_scoped_rgba(state, target_id, region)
                    {
                        if aw != base_w || ah != base_h {
                            let bbox = [0, 0, aw, ah];
                            changed_box = Some(bbox);
                            let mut resp = json!({
                                "ok": true,
                                "changed": true,
                                "changed_box": bbox,
                                "changed_pct": 100.0,
                                "elapsed_ms": start.elapsed().as_millis() as u64,
                            });
                            if (since_last_shot.is_some() || used_last_shot)
                                && let Some(obj) = resp.as_object_mut()
                            {
                                obj.insert(
                                    "baseline".into(),
                                    json!(if used_last_shot { "last_shot" } else { "now" }),
                                );
                                if initial_check {
                                    obj.insert("already_changed".into(), json!(true));
                                }
                            }
                            return Ok(resp);
                        }
                        let stats = capture::diff_rgba_stats(
                            &base_rgba,
                            &after_rgba,
                            base_w,
                            base_h,
                            channel_tol,
                        );
                        last_observed_pct = stats.map(|s| s.changed_pct).unwrap_or(0.0);
                        peak_observed_pct = peak_observed_pct.max(last_observed_pct);
                        if let Some(stats) = stats
                            && stats.changed_pct >= threshold
                        {
                            let mut bbox = stats.bbox;
                            if let Some(r) = region {
                                bbox[0] += r.x as u32;
                                bbox[1] += r.y as u32;
                            }
                            changed_box = Some(bbox);
                            let mut resp = json!({
                                "ok": true,
                                "changed": true,
                                "changed_box": bbox,
                                "changed_pct": stats.changed_pct,
                                "elapsed_ms": start.elapsed().as_millis() as u64,
                            });
                            if (since_last_shot.is_some() || used_last_shot)
                                && let Some(obj) = resp.as_object_mut()
                            {
                                obj.insert(
                                    "baseline".into(),
                                    json!(if used_last_shot { "last_shot" } else { "now" }),
                                );
                                if initial_check {
                                    obj.insert("already_changed".into(), json!(true));
                                }
                            }
                            return Ok(resp);
                        }
                    }
                    last_checked_gen = cur_gen;
                }
                if at_deadline {
                    break;
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20));
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    rem,
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            if threshold > 0.0 {
                if (peak_observed_pct - last_observed_pct).abs() >= 0.01 {
                    Err(Error::Timeout(format!(
                        "timed out waiting for screen change >= {threshold:.2}% (last observed: {last_observed_pct:.2}%, peak: {peak_observed_pct:.2}%)"
                    )))
                } else {
                    Err(Error::Timeout(format!(
                        "timed out waiting for screen change >= {threshold:.2}% (last observed: {last_observed_pct:.2}%)"
                    )))
                }
            } else {
                Err(Error::Timeout(
                    "timed out waiting for screen to change".into(),
                ))
            }
        }
    })();

    let mut data = match wait_res {
        Ok(d) => d,
        Err(err @ Error::Timeout(_)) if after != AfterAction::None => {
            flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
            let after_region = resolve_wait_after_region(region, window_id, window_query, state);
            return err_resp_with_after(err, after, after_region, true, grid, config, state);
        }
        Err(err) => return err_resp(err),
    };
    if wait_ms > 0 {
        pump_for_with_ctl(
            Duration::from_millis(wait_ms.min(15_000)),
            ctrl,
            config,
            display,
            wl_listener,
            state,
            last_frame_tick,
        );
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "elapsed_ms".into(),
                json!(start.elapsed().as_millis() as u64),
            );
        }
    }
    if after == AfterAction::None {
        return DaemonResponse::Ok { data };
    }
    flush_and_settle_frame(display, wl_listener, state, last_frame_tick);
    let after_region = resolve_wait_after_region(region, window_id, window_query, state);
    let after_changed_box =
        resolve_wait_after_changed_box(changed_box, window_id, window_query, state);
    attach_after_capture(
        data,
        after,
        after_changed_box,
        after_region,
        true,
        crop_pad,
        grid,
        config,
        state,
    )
}

fn highest_existing_auto_shot_seq(shots_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(shots_dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("shot-") else {
            continue;
        };
        let Some((digits, ext)) = rest.split_once('.') else {
            continue;
        };
        if !matches!(ext, "jpg" | "png") || digits.is_empty() {
            continue;
        }
        if let Ok(seq) = digits.parse::<u64>() {
            max_seq = max_seq.max(seq);
        }
    }
    max_seq
}

fn next_auto_shot_name(
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
    format: ImageFormat,
) -> String {
    state.shot_seq += 1;
    let ext = match format {
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Png => "png",
    };
    let name = format!("shot-{:04}.{ext}", state.shot_seq);
    if state.shot_seq > 64 {
        let old = state.shot_seq - 64;
        let _ = fs::remove_file(config.paths.shots.join(format!("shot-{old:04}.jpg")));
        let _ = fs::remove_file(config.paths.shots.join(format!("shot-{old:04}.png")));
    }
    name
}

fn validate_screen_region(r: Rect, state: &UnboxCompositor) -> Result<()> {
    let sw = state.resolution.width;
    let sh = state.resolution.height;
    if r.x < 0
        || r.y < 0
        || r.width == 0
        || r.height == 0
        || (r.x as u32).checked_add(r.width).is_none_or(|end| end > sw)
        || (r.y as u32)
            .checked_add(r.height)
            .is_none_or(|end| end > sh)
    {
        return Err(Error::InvalidArgument(format!(
            "region [{}, {}, {}, {}] outside screen {}x{}",
            r.x, r.y, r.width, r.height, sw, sh
        )));
    }
    Ok(())
}

fn crop_rgba_region(rgba: &[u8], src_w: u32, src_h: u32, r: Rect) -> Result<Vec<u8>> {
    if r.x < 0
        || r.y < 0
        || r.width == 0
        || r.height == 0
        || (r.x as u32)
            .checked_add(r.width)
            .is_none_or(|end| end > src_w)
        || (r.y as u32)
            .checked_add(r.height)
            .is_none_or(|end| end > src_h)
    {
        return Err(Error::InvalidArgument(format!(
            "region [{}, {}, {}, {}] outside image {}x{}",
            r.x, r.y, r.width, r.height, src_w, src_h
        )));
    }
    let rx = r.x as usize;
    let ry = r.y as usize;
    let rw = r.width as usize;
    let rh = r.height as usize;
    let src_stride = src_w as usize * 4;
    let dst_stride = rw * 4;
    let mut out = Vec::with_capacity(dst_stride * rh);
    for row in ry..ry + rh {
        let start = row * src_stride + rx * 4;
        out.extend_from_slice(&rgba[start..start + dst_stride]);
    }
    Ok(out)
}

fn capture_scoped_rgba(
    state: &mut UnboxCompositor,
    target_id: Option<u64>,
    region: Option<Rect>,
) -> Result<(Vec<u8>, u32, u32)> {
    if target_id.is_none() && region.is_none() {
        let w = state.resolution.width;
        let h = state.resolution.height;
        let buf = state.render_screen_cached()?.to_vec();
        return Ok((buf, w, h));
    }
    let frame = state.render_rgba(target_id)?;
    if let Some(r) = region {
        let cropped = crop_rgba_region(&frame.rgba, frame.width, frame.height, r)?;
        Ok((cropped, r.width, r.height))
    } else {
        Ok((frame.rgba, frame.width, frame.height))
    }
}

#[allow(dead_code)]
fn read_file_tail(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn preview_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (count, ch) in raw.chars().enumerate() {
        let piece: Option<&str> = match ch {
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            c if c.is_control() => None,
            _ => None,
        };
        if count >= max_chars {
            out.push_str("...");
            break;
        }
        if let Some(esc) = piece {
            out.push_str(esc);
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn parse_hex_rgb(raw: &str) -> Result<[u8; 3]> {
    let s = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidArgument(format!(
            "invalid hex color '{raw}' (expected #RRGGBB)"
        )));
    }
    let r = u8::from_str_radix(&s[0..2], 16).map_err(|_| Error::InvalidArgument(raw.into()))?;
    let g = u8::from_str_radix(&s[2..4], 16).map_err(|_| Error::InvalidArgument(raw.into()))?;
    let b = u8::from_str_radix(&s[4..6], 16).map_err(|_| Error::InvalidArgument(raw.into()))?;
    Ok([r, g, b])
}

fn handle_assert(
    spec: &AssertSpec,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
) -> DaemonResponse {
    let assert_kind = match spec {
        AssertSpec::PixelEquals { .. } => "pixel_equals",
        AssertSpec::WindowExists { .. } => "window_exists",
        AssertSpec::FileExists { .. } => "file_exists",
    };
    let resp = handle_assert_inner(spec, state, config);
    state.emit_event(AgentEventKind::Assert {
        kind: assert_kind.into(),
        ok: !matches!(resp, DaemonResponse::Err { .. }),
    });
    resp
}

fn handle_assert_inner(
    spec: &AssertSpec,
    state: &mut UnboxCompositor,
    config: &DaemonConfig,
) -> DaemonResponse {
    match spec {
        AssertSpec::PixelEquals {
            x,
            y,
            hex,
            tolerance,
            negate,
        } => {
            let expected = match parse_hex_rgb(hex) {
                Ok(rgb) => rgb,
                Err(err) => return err_resp(err),
            };
            let frame = match state.render_rgba(None) {
                Ok(f) => f,
                Err(err) => return err_resp(err),
            };
            let samples =
                match capture::sample_rgba(&frame.rgba, frame.width, frame.height, &[[*x, *y]]) {
                    Ok(s) => s,
                    Err(err) => return err_resp(err),
                };
            let actual = &samples[0];
            let tol = *tolerance;
            let matches = actual.rgb[0].abs_diff(expected[0]) <= tol
                && actual.rgb[1].abs_diff(expected[1]) <= tol
                && actual.rgb[2].abs_diff(expected[2]) <= tol;
            let expected_hex =
                format!("#{:02X}{:02X}{:02X}", expected[0], expected[1], expected[2]);
            let passed = if *negate { !matches } else { matches };
            if !passed {
                let msg = if *negate {
                    format!(
                        "pixel at [{x}, {y}] matched {expected_hex} (expected != {expected_hex}, tolerance {tol})"
                    )
                } else {
                    format!(
                        "pixel at [{x}, {y}] was {} (expected {expected_hex}, tolerance {tol})",
                        actual.hex
                    )
                };
                return err_resp(Error::AssertionFailed(msg));
            }
            DaemonResponse::Ok {
                data: json!({
                    "ok": true,
                    "assert": "pixel_equals",
                    "x": x,
                    "y": y,
                    "actual": actual.hex,
                    "expected": expected_hex,
                    "negate": negate,
                }),
            }
        }
        AssertSpec::WindowExists {
            window_id,
            query,
            negate,
        } => {
            let found = if window_id.is_some() || query.is_some() {
                state.resolve_window(*window_id, query.as_deref()).ok()
            } else {
                state.list_windows().into_iter().last()
            };
            let exists = found.is_some();
            if exists == *negate {
                let msg = if *negate {
                    "expected no matching window, but one exists".to_string()
                } else {
                    "expected matching window to exist, but none was found".to_string()
                };
                return err_resp(Error::AssertionFailed(msg));
            }
            DaemonResponse::Ok {
                data: json!({
                    "ok": true,
                    "assert": "window_exists",
                    "exists": exists,
                    "window": found,
                }),
            }
        }
        AssertSpec::FileExists {
            name,
            dir,
            min_bytes,
            negate,
        } => {
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\\')
                || name.contains('\0')
            {
                return err_resp(Error::InvalidArgument(
                    "name must be a single filename with no path separators".into(),
                ));
            }
            let dir_name = dir.as_deref().unwrap_or("out");
            let base_dir = match dir_name {
                "out" => &config.paths.out,
                "in" => &config.paths.input,
                "shots" => &config.paths.shots,
                other => {
                    return err_resp(Error::InvalidArgument(format!(
                        "unknown file dir '{other}' (expected out, in, or shots)"
                    )));
                }
            };
            let path = base_dir.join(name);
            let file_bytes = match fs::symlink_metadata(&path) {
                Ok(m) if !m.file_type().is_symlink() && m.is_file() => Some(m.len()),
                _ => None,
            };
            let meets = file_bytes.is_some_and(|len| len >= *min_bytes);
            let passed = if *negate { !meets } else { meets };
            if !passed {
                let msg = if *negate {
                    format!("file '{name}' exists in {dir_name}/ (expected absent)")
                } else if let Some(len) = file_bytes {
                    format!("file '{name}' is {len} bytes (expected at least {min_bytes} bytes)")
                } else {
                    format!("file '{name}' does not exist in {dir_name}/")
                };
                return err_resp(Error::AssertionFailed(msg));
            }
            DaemonResponse::Ok {
                data: json!({
                    "ok": true,
                    "assert": "file_exists",
                    "name": name,
                    "dir": dir_name,
                    "exists": file_bytes.is_some(),
                    "bytes": file_bytes.unwrap_or(0),
                }),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_host_prompt(
    spec: &AccessPromptSpec,
    config: &DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> Result<access::AccessPromptOutcome> {
    let spec_json = serde_json::to_string(spec)
        .map_err(|err| Error::Protocol(format!("encode prompt spec: {err}")))?;
    let exe = unbox_sandbox::ns::current_exe_path()
        .map_err(|err| Error::Protocol(format!("current_exe failed: {err}")))?;

    let mut child = Command::new(exe)
        .arg("internal-prompt")
        .env(ENV_PROMPT_SPEC, spec_json)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|err| Error::Protocol(format!("failed to launch host approval overlay: {err}")))?;
    let child_pid = child.id();

    let stdout_pipe = child.stdout.take();
    let out_handle = thread::spawn(move || read_capped(stdout_pipe, 16 * 1024));

    let deadline = Instant::now() + Duration::from_secs(spec.timeout_secs + 5);
    let mut timed_out = false;
    let status = loop {
        pump_wayland(display, wl_listener, state, last_frame_tick);
        service_ctl_during_wait(ctrl, state, config);
        if ctrl.shutdown_requested {
            kill_child_process_group(child_pid, Signal::KILL);
            let _ = child.wait();
            break None;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_child_process_group(child_pid, Signal::KILL);
                    let _ = child.wait();
                    break None;
                }
                wait_wayland_or_timeout(
                    display,
                    wl_listener,
                    ctrl,
                    state,
                    Duration::from_millis(25),
                    last_frame_tick,
                    !state.windows.is_empty(),
                );
            }
            Err(_) => {
                kill_child_process_group(child_pid, Signal::KILL);
                let _ = child.wait();
                break None;
            }
        }
    };

    let raw_out = out_handle.join().unwrap_or_default();
    Ok(access::resolve_prompt_outcome(
        &spec.request_id,
        timed_out,
        status.is_some_and(|s| s.success()),
        &raw_out,
    ))
}

#[allow(clippy::too_many_arguments)]
fn handle_request_access(
    reason: String,
    net: bool,
    mounts: Vec<MountSpec>,
    config: &mut DaemonConfig,
    ctrl: &mut DaemonControl<'_>,
    display: &mut Display<UnboxCompositor>,
    wl_listener: &ListeningSocket,
    state: &mut UnboxCompositor,
    last_frame_tick: &mut Instant,
) -> DaemonResponse {
    if !net && mounts.is_empty() {
        return err_resp(Error::InvalidArgument(
            "request_access requires net=true and/or at least one mount".into(),
        ));
    }
    let clean_reason = match access::sanitize_reason(&reason) {
        Ok(r) => r,
        Err(err) => return err_resp(err),
    };
    let validated = match access::validate_requested_mounts_for_policy(
        &config.host_home,
        &config.paths,
        &config.policy,
        &mounts,
    ) {
        Ok(m) => m,
        Err(err) => return err_resp(err),
    };
    let (need_net, need_mounts) = access::filter_new_capabilities(&config.policy, net, validated);
    if !need_net && need_mounts.is_empty() {
        return DaemonResponse::Ok {
            data: json!({
                "ok": true,
                "approved": true,
                "status": access::AccessRequestStatus::Approved.as_str(),
                "already_granted": true,
                "decision": "already_granted",
                "policy": config.policy,
            }),
        };
    }

    if let Some(last_denied) = state.last_access_denial {
        let elapsed = last_denied.elapsed().as_secs();
        if elapsed < access::DENIAL_COOLDOWN_SECS {
            let wait = access::DENIAL_COOLDOWN_SECS - elapsed;
            return err_resp(Error::InvalidArgument(format!(
                "access request was recently denied; wait {wait}s before requesting again"
            )));
        }
    }

    if !access::has_host_display() {
        return err_resp(Error::Protocol(
            "cannot display interactive approval overlay because no host WAYLAND_DISPLAY or DISPLAY is available; start unbox with explicit --net/--ro/--cow/--rw flags instead".into(),
        ));
    }

    let nonce = match access::generate_request_nonce() {
        Ok(n) => n,
        Err(err) => return err_resp(err),
    };
    let spec = AccessPromptSpec {
        request_id: nonce,
        session_id: config.session_id.clone(),
        reason: clean_reason,
        net: need_net,
        mounts: need_mounts.clone(),
        type_file: None,
        timeout_secs: access::PROMPT_TIMEOUT_SECS,
    };

    state.emit_event(AgentEventKind::AccessRequest {
        net: need_net,
        mounts: need_mounts.len(),
        decision: "pending".into(),
    });

    let outcome = match run_host_prompt(
        &spec,
        config,
        ctrl,
        display,
        wl_listener,
        state,
        last_frame_tick,
    ) {
        Ok(o) => o,
        Err(err) => return err_resp(err),
    };

    state.emit_event(AgentEventKind::AccessRequest {
        net: need_net,
        mounts: need_mounts.len(),
        decision: outcome.decision.as_str().into(),
    });

    match outcome.decision {
        AccessPromptDecision::Allow | AccessPromptDecision::AllowCow => {
            let downgrade = outcome.decision == AccessPromptDecision::AllowCow;
            let effective_mounts = access::apply_approved_access(
                &mut config.policy,
                need_net,
                &need_mounts,
                downgrade,
            );
            if let Some(base_dir) = config.paths.work.parent() {
                let _ = crate::session::update_policy_for_session(
                    base_dir,
                    &config.session_id,
                    &config.policy,
                );
            }
            DaemonResponse::Ok {
                data: json!({
                    "ok": true,
                    "approved": outcome.approved,
                    "status": outcome.status.as_str(),
                    "decision": outcome.decision.as_str(),
                    "granted_net": need_net,
                    "granted_mounts": effective_mounts,
                    "applies_to": "next_exec",
                    "policy": config.policy,
                }),
            }
        }
        AccessPromptDecision::Deny
        | AccessPromptDecision::Cancel
        | AccessPromptDecision::Timeout => {
            state.last_access_denial = Some(Instant::now());
            DaemonResponse::Ok {
                data: json!({
                    "ok": true,
                    "approved": outcome.approved,
                    "status": outcome.status.as_str(),
                    "decision": outcome.decision.as_str(),
                    "policy": config.policy,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_sandbox_hint_matches_generic_suid_or_userns_errors() {
        assert!(
            nested_sandbox_hint("FATAL: The SUID sandbox helper binary was found")
                .is_some_and(|h| h.contains("--no-sandbox"))
        );
        assert!(
            nested_sandbox_hint("error: Failed to move to new namespace: Operation not permitted")
                .is_some()
        );
        assert!(nested_sandbox_hint("normal syntax error in script").is_none());
    }

    #[test]
    fn highest_existing_auto_shot_seq_preserves_counter_across_restarts() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "unbox-shot-seq-test-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(highest_existing_auto_shot_seq(&dir), 0);

        fs::write(dir.join("shot-0001.jpg"), b"a").unwrap();
        fs::write(dir.join("shot-0012.png"), b"b").unwrap();
        fs::write(dir.join("shot-custom.png"), b"c").unwrap();
        fs::write(dir.join("other-9999.jpg"), b"d").unwrap();
        assert_eq!(highest_existing_auto_shot_seq(&dir), 12);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_hotkey_and_modified_click_before_drag_leave_zero_modifiers_stuck() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("unbox-mod-test-{}-{nanos}", std::process::id()));
        let paths = SessionPaths::for_session(&base, "s1");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let res = Resolution::new(800, 600).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let mut config = DaemonConfig {
            session_id: "s1".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths: paths.clone(),
        };
        let mut last_frame_tick = Instant::now();

        let steps = vec![
            BatchStep {
                label: Some("hk-shift-u".into()),
                tool: "type".into(),
                request: DaemonRequest::Keyboard {
                    action: KeyOp::Hotkey,
                    text: None,
                    text_file: None,
                    key: None,
                    combo: Some("shift+u".into()),
                    x: None,
                    y: None,
                    window_id: None,
                    window_query: None,
                    delay_ms: 4,
                    hold_ms: None,
                    method: None,
                    focus_click: 0,
                    clear: false,
                    submit: false,
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 100,
                    wait_ms: 0,
                    after: AfterAction::None,
                    crop_pad: 24,
                    grid: 0,
                },
            },
            BatchStep {
                label: Some("hk-ctrl-shift-n".into()),
                tool: "type".into(),
                request: DaemonRequest::Keyboard {
                    action: KeyOp::Hotkey,
                    text: None,
                    text_file: None,
                    key: None,
                    combo: Some("ctrl+shift+shift+n".into()),
                    x: None,
                    y: None,
                    window_id: None,
                    window_query: None,
                    delay_ms: 4,
                    hold_ms: None,
                    method: None,
                    focus_click: 0,
                    clear: false,
                    submit: false,
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 100,
                    wait_ms: 0,
                    after: AfterAction::None,
                    crop_pad: 24,
                    grid: 0,
                },
            },
            BatchStep {
                label: Some("mod-click".into()),
                tool: "click".into(),
                request: DaemonRequest::Pointer {
                    action: PointerOp::Click,
                    x: Some(120),
                    y: Some(120),
                    dx: None,
                    dy: None,
                    steps: None,
                    to_x: None,
                    to_y: None,
                    points: Vec::new(),
                    window_id: None,
                    window_query: None,
                    button: 1,
                    count: 1,
                    hover_ms: Some(0),
                    hold_ms: Some(8),
                    duration_ms: None,
                    scroll_dx: 0,
                    scroll_dy: 0,
                    modifiers: vec!["shift".into(), "shift_l".into(), "ctrl".into()],
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 100,
                    wait_ms: 0,
                    after: AfterAction::None,
                    crop_pad: 24,
                    grid: 0,
                },
            },
            BatchStep {
                label: Some("drag-after".into()),
                tool: "click".into(),
                request: DaemonRequest::Pointer {
                    action: PointerOp::Drag,
                    x: Some(150),
                    y: Some(150),
                    dx: None,
                    dy: None,
                    steps: None,
                    to_x: Some(250),
                    to_y: Some(200),
                    points: Vec::new(),
                    window_id: None,
                    window_query: None,
                    button: 1,
                    count: 1,
                    hover_ms: Some(0),
                    hold_ms: Some(8),
                    duration_ms: Some(20),
                    scroll_dx: 0,
                    scroll_dy: 0,
                    modifiers: Vec::new(),
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 100,
                    wait_ms: 0,
                    after: AfterAction::None,
                    crop_pad: 24,
                    grid: 0,
                },
            },
        ];

        let mut ctrl = DaemonControl::none();
        let resp = handle_batch(
            steps,
            0,
            false,
            false,
            AfterAction::None,
            0,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut config,
            &mut last_frame_tick,
        );
        assert!(matches!(resp, DaemonResponse::Ok { .. }), "got: {resp:?}");
        assert!(
            state.pressed_evdev.is_empty(),
            "expected zero stuck keys, found: {:?}",
            state.pressed_evdev
        );
        let mods = state.seat.get_keyboard().unwrap().modifier_state();
        assert!(!mods.ctrl && !mods.shift && !mods.alt && !mods.logo);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wait_change_since_last_shot_detects_already_completed_transition() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-wait-last-shot-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "wait-last-shot-test");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let config = DaemonConfig {
            session_id: "wait-last-shot-test".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths,
        };
        let mut last_frame_tick = Instant::now();

        // Simulate a prior captured frame (solid bright white) before the
        // compositor transitioned to its current dark background.
        let prev_white = vec![255u8; (res.width * res.height * 4) as usize];
        state.record_observed_frame(None, res.width, res.height, &prev_white);

        let mut ctrl = DaemonControl::none();
        let resp = handle_wait(
            WaitKind::Change,
            None,
            None,
            Some(Rect {
                x: 20,
                y: 20,
                width: 100,
                height: 80,
            }),
            500,
            300,
            500,
            Some(15.0),
            None,
            None,
            0,
            AfterAction::Thumbnail,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        match resp {
            DaemonResponse::Batch {
                data,
                image_base64,
                mime,
            } => {
                assert_eq!(data["ok"], true);
                assert_eq!(data["changed"], true);
                assert_eq!(data["already_changed"], true);
                assert_eq!(data["baseline"], "last_shot");
                assert!(data["changed_pct"].as_f64().unwrap_or(0.0) >= 99.0);
                assert!(image_base64.is_some());
                assert_eq!(mime.as_deref(), Some("image/jpeg"));
            }
            other => panic!("expected immediate Batch response, got {other:?}"),
        }

        // Because the previous wait attached an `after` capture, `last_observed_frame`
        // now matches the current screen, so a second wait without new commits must
        // time out rather than false-positive.
        let resp2 = handle_wait(
            WaitKind::Change,
            None,
            None,
            None,
            80,
            300,
            500,
            Some(5.0),
            None,
            Some(true),
            0,
            AfterAction::None,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        assert!(
            matches!(resp2, DaemonResponse::Err { ref code, .. } if code == "timed_out"),
            "expected timed_out when screen matches updated last_observed_frame, got {resp2:?}"
        );

        // Once mutating input occurs after the last capture, omitted `since_last_shot`
        // automatically diffs against `now` rather than the stale pre-input capture.
        state.record_observed_frame(None, res.width, res.height, &prev_white);
        state.mark_input();
        let resp3 = handle_wait(
            WaitKind::Change,
            None,
            None,
            None,
            80,
            300,
            500,
            Some(15.0),
            None,
            None,
            0,
            AfterAction::None,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        assert!(
            matches!(resp3, DaemonResponse::Err { ref code, .. } if code == "timed_out"),
            "expected timed_out when input happened since last capture, got {resp3:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn relative_move_plan_auto_steps_large_deltas_and_respects_overrides() {
        // Small nudges remain single-step with zero delay.
        assert_eq!(
            resolve_relative_move_plan(12, -8, None, None, InputPace::Compat, true),
            (1, 0)
        );
        // Large moves auto-step in compat and slow pace (~16px per step).
        assert_eq!(
            resolve_relative_move_plan(280, 180, None, None, InputPace::Compat, true),
            (21, 168)
        );
        assert_eq!(
            resolve_relative_move_plan(280, 180, None, None, InputPace::Slow, false),
            (21, 336)
        );
        // Fast pace stays single-step when unlocked, but still auto-steps when pointer-locked.
        assert_eq!(
            resolve_relative_move_plan(280, 180, None, None, InputPace::Fast, false),
            (1, 0)
        );
        assert_eq!(
            resolve_relative_move_plan(280, 180, None, None, InputPace::Fast, true),
            (21, 84)
        );
        // Explicit steps: 1 is always honored.
        assert_eq!(
            resolve_relative_move_plan(280, 180, Some(1), None, InputPace::Compat, true),
            (1, 0)
        );
        // Full-screen moves keep uniform ~16px/step velocity instead of hitting a low 40-step cliff.
        assert_eq!(
            resolve_relative_move_plan(900, 0, None, None, InputPace::Compat, true),
            (57, 456)
        );
        // Very large deltas cap step count and duration cleanly.
        assert_eq!(
            resolve_relative_move_plan(2000, 0, None, None, InputPace::Compat, true),
            (100, 800)
        );
        assert_eq!(
            resolve_relative_move_plan(2000, 0, None, None, InputPace::Slow, true),
            (100, 1600)
        );
        assert_eq!(
            resolve_relative_move_plan(2000, 0, None, None, InputPace::Fast, true),
            (100, 400)
        );
    }

    #[test]
    fn pointer_lock_hint_emits_once_per_lock_transition() {
        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let mut state =
            UnboxCompositor::new(dh, Resolution::new(320, 240).unwrap(), false).unwrap();

        assert!(state.take_pointer_lock_hint(None).is_none());
        let first = state.take_pointer_lock_hint(Some("locked"));
        assert!(first.is_some());
        assert!(first.unwrap().contains("moves and clicks in one call"));
        // Subsequent locked captures suppress repeated boilerplate.
        assert!(state.take_pointer_lock_hint(Some("locked")).is_none());
        assert!(state.take_pointer_lock_hint(Some("locked")).is_none());
        // Unlocking resets so a later re-lock emits the hint once again.
        assert!(state.take_pointer_lock_hint(None).is_none());
        assert!(state.take_pointer_lock_hint(Some("locked")).is_some());
        assert!(state.take_pointer_lock_hint(Some("locked")).is_none());
        let _ = &mut display;
    }

    #[test]
    fn wait_change_wait_ms_and_stable_max_change_pct() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-wait-settle-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "wait-settle-test");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let config = DaemonConfig {
            session_id: "wait-settle-test".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths,
        };
        let mut last_frame_tick = Instant::now();

        // Trigger immediate change via last_observed_frame + post-change wait_ms.
        let prev_white = vec![255u8; (res.width * res.height * 4) as usize];
        state.record_observed_frame(None, res.width, res.height, &prev_white);
        let mut ctrl = DaemonControl::none();
        let resp = handle_wait(
            WaitKind::Change,
            None,
            None,
            None,
            500,
            300,
            500,
            Some(10.0),
            None,
            None,
            80,
            AfterAction::Thumbnail,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        match resp {
            DaemonResponse::Batch {
                data, image_base64, ..
            } => {
                assert_eq!(data["ok"], true);
                assert_eq!(data["changed"], true);
                assert!(
                    data["elapsed_ms"].as_u64().unwrap_or(0) >= 75,
                    "expected wait_ms settle delay in elapsed_ms, got: {data}"
                );
                assert!(image_base64.is_some());
            }
            other => panic!("expected Batch response, got {other:?}"),
        }

        // wait {kind: "stable", max_change_pct: 2.0} resolves cleanly on static/bounded screen.
        let stable_resp = handle_wait(
            WaitKind::Stable,
            None,
            None,
            None,
            500,
            80,
            500,
            None,
            Some(2.0),
            None,
            0,
            AfterAction::None,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        match stable_resp {
            DaemonResponse::Ok { data } => {
                assert_eq!(data["ok"], true);
                assert_eq!(data["stable"], true);
                assert_eq!(data["last_change_pct"], 0.0);
            }
            other => panic!("expected Ok stable response, got {other:?}"),
        }

        // max_change_pct on non-stable kind is rejected.
        let bad_resp = handle_wait(
            WaitKind::Change,
            None,
            None,
            None,
            500,
            80,
            500,
            None,
            Some(2.0),
            None,
            0,
            AfterAction::None,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        assert!(
            matches!(bad_resp, DaemonResponse::Err { ref code, .. } if code == "invalid_args"),
            "expected invalid_args, got {bad_resp:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn batch_abort_auto_releases_held_keys_and_buttons() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-batch-release-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "batch-release-test");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let mut config = DaemonConfig {
            session_id: "batch-release-test".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths,
        };
        let mut last_frame_tick = Instant::now();

        let steps = vec![
            BatchStep {
                label: Some("hold-w".into()),
                tool: "type".into(),
                request: DaemonRequest::Keyboard {
                    action: KeyOp::Down,
                    text: None,
                    text_file: None,
                    key: Some("w".into()),
                    combo: None,
                    x: None,
                    y: None,
                    window_id: None,
                    window_query: None,
                    delay_ms: 1,
                    hold_ms: None,
                    method: None,
                    focus_click: 0,
                    clear: false,
                    submit: false,
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 100,
                    wait_ms: 0,
                    after: AfterAction::None,
                    crop_pad: 24,
                    grid: 0,
                },
            },
            BatchStep {
                label: Some("hold-btn".into()),
                tool: "click".into(),
                request: DaemonRequest::Pointer {
                    action: PointerOp::Down,
                    x: Some(100),
                    y: Some(100),
                    dx: None,
                    dy: None,
                    steps: None,
                    to_x: None,
                    to_y: None,
                    points: Vec::new(),
                    window_id: None,
                    window_query: None,
                    button: 1,
                    count: 1,
                    hover_ms: Some(0),
                    hold_ms: Some(8),
                    duration_ms: None,
                    scroll_dx: 0,
                    scroll_dy: 0,
                    modifiers: Vec::new(),
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 100,
                    wait_ms: 0,
                    after: AfterAction::None,
                    crop_pad: 24,
                    grid: 0,
                },
            },
            BatchStep {
                label: Some("failing-assert".into()),
                tool: "assert".into(),
                request: DaemonRequest::Assert(AssertSpec::WindowExists {
                    window_id: None,
                    query: Some("nonexistent-window".into()),
                    negate: false,
                }),
            },
        ];

        let mut ctrl = DaemonControl::none();
        let resp = handle_batch(
            steps,
            0,
            true,
            false,
            AfterAction::None,
            0,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut config,
            &mut last_frame_tick,
        );
        assert!(
            matches!(resp, DaemonResponse::Err { ref code, .. } if code == "assertion_failed"),
            "expected assertion_failed, got {resp:?}"
        );
        assert!(
            state.pressed_evdev.is_empty(),
            "held keys must be released on batch abort, found: {:?}",
            state.pressed_evdev
        );
        assert!(
            state.pressed_buttons.is_empty(),
            "held pointer buttons must be released on batch abort, found: {:?}",
            state.pressed_buttons
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn clipboard_save_name_rejects_symlinks_and_writes_regular_file() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-clip-symlink-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "clip-symlink");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.out).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let host_target = base.join("host-secret.txt");
        fs::write(&host_target, b"ORIGINAL").unwrap();
        std::os::unix::fs::symlink(&host_target, paths.out.join("evil.txt")).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        state.set_clipboard("ATTACKER".into());
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let config = DaemonConfig {
            session_id: "clip-symlink".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths: paths.clone(),
        };
        let mut last_frame_tick = Instant::now();

        let symlink_resp = handle_clipboard_read(
            None,
            Some("evil.txt"),
            None,
            &config,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        assert!(
            matches!(symlink_resp, DaemonResponse::Err { .. }),
            "expected symlink save_name to be rejected, got {symlink_resp:?}"
        );
        assert_eq!(fs::read(&host_target).unwrap(), b"ORIGINAL");

        // Reject NUL byte in save_name, allow benign double-dot filenames like `a..b.txt`.
        let nul_resp = handle_clipboard_read(
            None,
            Some("bad\0name.txt"),
            None,
            &config,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        assert!(matches!(nul_resp, DaemonResponse::Err { ref code, .. } if code == "invalid_args"));

        let ok_resp = handle_clipboard_read(
            None,
            Some("report..v2.txt"),
            None,
            &config,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        assert!(
            matches!(ok_resp, DaemonResponse::Ok { .. }),
            "got: {ok_resp:?}"
        );
        assert_eq!(
            fs::read(paths.out.join("report..v2.txt")).unwrap(),
            b"ATTACKER"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn request_human_accepts_late_watch_subscriber_and_resumes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-human-watch-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "s-human");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let ctl_listener = UnixListener::bind(&paths.ctl_sock).unwrap();
        ctl_listener.set_nonblocking(true).unwrap();

        let config = DaemonConfig {
            session_id: "s-human".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths: paths.clone(),
        };
        let mut last_frame_tick = Instant::now();
        let mut ctrl = DaemonControl::new(&ctl_listener, None);

        let ctl_path = paths.ctl_sock.clone();
        let watcher_thread = thread::spawn(move || {
            // Connect AFTER handle_request_human has already entered its wait loop.
            thread::sleep(Duration::from_millis(60));
            let mut client =
                crate::watch::WatchClient::connect(&ctl_path, 10, 320, 240, 70).unwrap();
            client
                .send_control(&unbox_core::WatchControl {
                    human_action: Some(unbox_core::HumanControlAction::Resume),
                    ..Default::default()
                })
                .unwrap();
        });

        let resp = handle_request_human(
            "Complete login".into(),
            5_000,
            AfterAction::None,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        watcher_thread.join().unwrap();

        match resp {
            DaemonResponse::Ok { data } => {
                assert_eq!(data["ok"], true);
                assert_eq!(data["status"], "resumed");
            }
            other => panic!("expected resumed Ok response, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_rpc_line_capped_enforces_limit_and_handles_valid_lines() {
        let mut buf = Vec::new();
        let mut small = std::io::Cursor::new(b"{\"ok\":true}\n".to_vec());
        match read_rpc_line_capped(&mut small, &mut buf, 64).unwrap() {
            CappedLine::Line(s) => assert_eq!(s, "{\"ok\":true}\n"),
            other => panic!(
                "expected Line, got {}",
                matches!(other, CappedLine::TooLarge)
            ),
        }

        let oversized = vec![b'a'; 128];
        let mut large = std::io::Cursor::new(oversized);
        assert!(matches!(
            read_rpc_line_capped(&mut large, &mut buf, 64).unwrap(),
            CappedLine::TooLarge
        ));
    }

    #[test]
    fn crop_region_validation_uses_checked_add_and_clamps_screen_bounds() {
        let rgba = vec![0u8; 16 * 16 * 4];
        let overflow_rect = Rect {
            x: i32::MAX,
            y: 0,
            width: u32::MAX,
            height: 4,
        };
        assert!(crop_rgba_region(&rgba, 16, 16, overflow_rect).is_err());

        let clamped = clamp_rect_to_screen(-20, -10, 50, 40, 100, 100).unwrap();
        assert_eq!(
            clamped,
            Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 30,
            }
        );
        assert!(clamp_rect_to_screen(-50, 0, 20, 20, 100, 100).is_none());
    }

    #[test]
    fn screenshot_bypass_encode_records_observed_frame_and_batch_keeps_image() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-bypass-shot-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "bypass-shot");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let mut config = DaemonConfig {
            session_id: "bypass-shot".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths,
        };
        let mut last_frame_tick = Instant::now();
        let mut ctrl = DaemonControl::none();

        state.last_frame_hash = Some("stale-hash-from-prev-frame".into());
        state.bump_frame_gen();
        assert!(state.last_observed_frame.is_none());

        let resp = dispatch_rpc_inner(
            DaemonRequest::Screenshot {
                window_id: None,
                window_query: None,
                region: None,
                regions: Vec::new(),
                format: ImageFormat::Jpeg,
                quality: 80,
                scale: 1.0,
                grid: 0,
                mark: None,
                save_path: None,
                sample: Vec::new(),
                find_color: None,
                no_image: true,
                if_changed: false,
                cursor: false,
            },
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut config,
            &mut last_frame_tick,
            false,
        );
        match resp {
            DaemonResponse::Ok { data } => {
                assert_ne!(
                    data["sha256"].as_str(),
                    Some("stale-hash-from-prev-frame"),
                    "bypass_encode must not return stale hash when frame_gen changed"
                );
                assert!(state.last_observed_frame.is_some());
            }
            other => panic!("expected Ok response, got {other:?}"),
        }

        // Batch with Screenshot followed by Pointer { after: ChangedCrop } that makes no change
        // must still return the Screenshot's image.
        let steps = vec![
            BatchStep {
                label: Some("shot".into()),
                tool: "screenshot".into(),
                request: DaemonRequest::Screenshot {
                    window_id: None,
                    window_query: None,
                    region: None,
                    regions: Vec::new(),
                    format: ImageFormat::Jpeg,
                    quality: 75,
                    scale: 0.5,
                    grid: 0,
                    mark: None,
                    save_path: None,
                    sample: Vec::new(),
                    find_color: None,
                    no_image: false,
                    if_changed: false,
                    cursor: false,
                },
            },
            BatchStep {
                label: Some("noop-click".into()),
                tool: "click".into(),
                request: DaemonRequest::Pointer {
                    action: PointerOp::Click,
                    x: Some(50),
                    y: Some(50),
                    dx: None,
                    dy: None,
                    steps: None,
                    to_x: None,
                    to_y: None,
                    points: Vec::new(),
                    window_id: None,
                    window_query: None,
                    button: 1,
                    count: 1,
                    hover_ms: Some(0),
                    hold_ms: Some(8),
                    duration_ms: None,
                    scroll_dx: 0,
                    scroll_dy: 0,
                    modifiers: Vec::new(),
                    pace: InputPace::Fast,
                    region: None,
                    check_change: false,
                    expect_change: false,
                    min_change_pct: None,
                    settle_ms: 40,
                    wait_ms: 0,
                    after: AfterAction::ChangedCrop,
                    crop_pad: 24,
                    grid: 0,
                },
            },
        ];
        let batch_resp = handle_batch(
            steps,
            0,
            true,
            false,
            AfterAction::None,
            0,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut config,
            &mut last_frame_tick,
        );
        assert!(
            matches!(
                batch_resp,
                DaemonResponse::Batch {
                    image_base64: Some(_),
                    ..
                }
            ),
            "expected batch to preserve step 0 screenshot image when step 1 ChangedCrop had no change, got {batch_resp:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn keyboard_validates_before_focus_click_and_bg_stderr_ring_is_bounded() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-kb-validate-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "kb-validate");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let mut config = DaemonConfig {
            session_id: "kb-validate".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths,
        };
        let mut last_frame_tick = Instant::now();
        let mut ctrl = DaemonControl::none();

        let resp = dispatch_rpc_inner(
            DaemonRequest::Keyboard {
                action: KeyOp::Hotkey,
                text: None,
                text_file: None,
                key: None,
                combo: Some("nonexistent_key_xyz".into()),
                x: Some(120),
                y: Some(120),
                window_id: None,
                window_query: None,
                delay_ms: 4,
                hold_ms: None,
                method: None,
                focus_click: 1,
                clear: false,
                submit: false,
                pace: InputPace::Fast,
                region: None,
                check_change: false,
                expect_change: false,
                min_change_pct: None,
                settle_ms: 40,
                wait_ms: 0,
                after: AfterAction::None,
                crop_pad: 24,
                grid: 0,
            },
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut config,
            &mut last_frame_tick,
            false,
        );
        assert!(matches!(resp, DaemonResponse::Err { ref code, .. } if code == "invalid_args"));
        assert!(
            state.last_click_pos.is_none(),
            "focus_click must not fire when keyboard arguments are invalid"
        );

        // Verify BgStderrCapture bounds memory to max_bytes and drains cleanly after stop.
        let (rfd, wfd) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let cap = BgStderrCapture::spawn(fs::File::from(rfd), 64);
        let mut writer = fs::File::from(wfd);
        writer.write_all(&[b'x'; 200]).unwrap();
        writer.write_all(b"TAIL").unwrap();
        thread::sleep(Duration::from_millis(20));
        let tail = cap.take_tail_and_stop().unwrap();
        assert_eq!(tail.len(), 64);
        assert!(tail.ends_with("TAIL"));
        // Further writes after stop_discarding must not fail with EPIPE.
        writer.write_all(&[b'y'; 8192]).unwrap();
        drop(writer);

        // Verify bounded read_file_tail reads only the tail.
        let tail_file = base.join("tail.log");
        fs::write(&tail_file, format!("{}END", "a".repeat(5000))).unwrap();
        let tail_str = read_file_tail(&tail_file, 16).unwrap();
        assert_eq!(tail_str.len(), 16);
        assert!(tail_str.ends_with("END"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn write_regular_file_nofollow_rejects_fifo_without_blocking() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("unbox-fifo-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let fifo_path = dir.join("clip.fifo");
        let status = Command::new("mkfifo").arg(&fifo_path).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        // Without any reader, O_WRONLY | O_NONBLOCK must fail immediately (ENXIO).
        let started = Instant::now();
        let res_no_reader = write_regular_file_nofollow(&dir, "clip.fifo", b"hello");
        assert!(res_no_reader.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "write_regular_file_nofollow blocked on readerless FIFO"
        );

        // Even with an open reader, metadata().is_file() must reject the FIFO before writing.
        let reader_fd = open(
            &fifo_path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let _reader_file = fs::File::from(reader_fd);
        let started2 = Instant::now();
        let res_with_reader = write_regular_file_nofollow(&dir, "clip.fifo", b"hello");
        assert!(
            matches!(res_with_reader, Err(Error::InvalidArgument(_))),
            "expected InvalidArgument for FIFO with reader, got {res_with_reader:?}"
        );
        assert!(
            started2.elapsed() < Duration::from_secs(1),
            "write_regular_file_nofollow blocked on FIFO with reader"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_change_services_status_window_list_and_shutdown_concurrently() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "unbox-wait-ctl-test-{}-{nanos}",
            std::process::id()
        ));
        let paths = SessionPaths::for_session(&base, "s-wait-ctl");
        fs::create_dir_all(&paths.work).unwrap();
        fs::create_dir_all(&paths.shots).unwrap();

        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();
        let wl_listener = ListeningSocket::bind_absolute(paths.wayland_sock.clone()).unwrap();
        let ctl_listener = UnixListener::bind(&paths.ctl_sock).unwrap();
        ctl_listener.set_nonblocking(true).unwrap();

        let config = DaemonConfig {
            session_id: "s-wait-ctl".into(),
            host_home: base.clone(),
            resolution: res,
            policy: SandboxPolicy::default(),
            paths: paths.clone(),
        };
        let mut last_frame_tick = Instant::now();
        let mut ctrl = DaemonControl::new(&ctl_listener, None);

        let ctl_path = paths.ctl_sock.clone();
        let client_thread = thread::spawn(move || {
            // Wait until handle_wait has entered its WaitKind::Change loop.
            thread::sleep(Duration::from_millis(60));

            let t0 = Instant::now();
            let status_resp =
                crate::session::send_to_socket(&ctl_path, &DaemonRequest::Status).unwrap();
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "Status blocked during wait: {:?}",
                t0.elapsed()
            );
            match status_resp {
                DaemonResponse::Ok { data } => {
                    assert_eq!(data["running"], true);
                    assert_eq!(data["session_id"], "s-wait-ctl");
                }
                other => panic!("expected Ok Status response, got {other:?}"),
            }

            let t1 = Instant::now();
            let list_resp = crate::session::send_to_socket(
                &ctl_path,
                &DaemonRequest::WindowAction {
                    action: WindowOp::List,
                    window_id: None,
                    query: None,
                    x: None,
                    y: None,
                    width: None,
                    height: None,
                },
            )
            .unwrap();
            assert!(
                t1.elapsed() < Duration::from_secs(2),
                "WindowOp::List blocked during wait: {:?}",
                t1.elapsed()
            );
            match list_resp {
                DaemonResponse::Ok { data } => {
                    assert!(data["windows"].is_array());
                    assert!(data["popups"].is_array());
                }
                other => panic!("expected Ok WindowOp::List response, got {other:?}"),
            }

            let t2 = Instant::now();
            let shut_resp =
                crate::session::send_to_socket(&ctl_path, &DaemonRequest::Shutdown).unwrap();
            assert!(
                t2.elapsed() < Duration::from_secs(2),
                "Shutdown blocked during wait: {:?}",
                t2.elapsed()
            );
            match shut_resp {
                DaemonResponse::Ok { data } => {
                    assert_eq!(data["stopping"], true);
                }
                other => panic!("expected Ok Shutdown response, got {other:?}"),
            }
        });

        let wait_started = Instant::now();
        let wait_resp = handle_wait(
            WaitKind::Change,
            None,
            None,
            None,
            10_000,
            300,
            0,
            Some(5.0),
            None,
            Some(false),
            0,
            AfterAction::None,
            24,
            0,
            &config,
            &mut ctrl,
            &mut display,
            &wl_listener,
            &mut state,
            &mut last_frame_tick,
        );
        client_thread.join().unwrap();

        assert!(
            wait_started.elapsed() < Duration::from_secs(3),
            "handle_wait did not abort promptly on Shutdown (elapsed: {:?})",
            wait_started.elapsed()
        );
        assert!(ctrl.shutdown_requested);
        assert!(
            matches!(wait_resp, DaemonResponse::Err { ref code, .. } if code == "protocol_error"),
            "expected protocol_error on shutdown-aborted wait, got {wait_resp:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
