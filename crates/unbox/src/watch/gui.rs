//! Native desktop GUI live viewer for `unbox watch` / `unbox live` built with
//! `eframe` (`egui` + `wgpu`).
//!
//! All session discovery, Unix socket handshakes, and shared-memory frame reads
//! run on a dedicated background I/O thread so the UI thread never blocks or
//! freezes when agents are mid-RPC or when resizing the window and panels.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use base64::Engine as _;
use egui::{
    Align, Color32, ColorImage, CornerRadius, CursorGrab, FontData, FontDefinitions, FontFamily,
    FontId, Frame, Id, Key, Layout, Margin, Modal, Pos2, Rect, RichText, ScrollArea, Sense, Shadow,
    Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, UserAttentionType, ViewportBuilder,
    ViewportCommand, pos2, vec2,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use unbox_compositor::session;
use unbox_compositor::watch::WatchClient;
use unbox_core::{
    AgentEvent, AgentEventKind, HumanControlAction, RegisteredSession, WatchControl, WatchInput,
    WatchMessage,
};

use super::camera::{SkydiveCamera, ViewportRect};
use super::font;
use super::hud::{ActionTicker, short_session_label};
use super::kinetic::KineticOverlay;
use super::{WatchOptions, select_session_index};

/// 14px maps our 5x7 retro TTF (unitsPerEm=700) to an exact 2x2 pixel grid.
const RETRO_FONT_PX: f32 = 14.0;
const RETRO_RADIUS: CornerRadius = CornerRadius::same(3);

// Exact UnBox dark-slate / cyan / violet / amber palette.
const BG_CANVAS: Color32 = Color32::from_rgb(10, 12, 16);
const BG_STANDBY: Color32 = Color32::from_rgb(10, 13, 19);
const BG_TOP_BAR: Color32 = Color32::from_rgb(16, 20, 28);
const BG_TICKER: Color32 = Color32::from_rgb(13, 17, 23);
const BG_FOOTER: Color32 = Color32::from_rgb(20, 25, 36);
const BG_MODAL: Color32 = Color32::from_rgb(18, 24, 36);
const BG_PILL: Color32 = Color32::from_rgb(22, 27, 38);
const BG_PILL_HOVER: Color32 = Color32::from_rgb(28, 36, 52);
const BG_PILL_ACTIVE: Color32 = Color32::from_rgb(30, 41, 59);
const BG_STATUS_PILL: Color32 = Color32::from_rgb(22, 30, 44);
const BG_ROW_SELECTED: Color32 = Color32::from_rgb(30, 58, 95);
const BG_ROW_HOVER: Color32 = Color32::from_rgb(24, 38, 60);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(30, 41, 59);
const BORDER_CARD: Color32 = Color32::from_rgb(51, 65, 85);

const ACCENT_CYAN: Color32 = Color32::from_rgb(0, 245, 212);
const ACCENT_SKY: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_VIOLET: Color32 = Color32::from_rgb(192, 132, 252);
const ACCENT_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const ACCENT_RED: Color32 = Color32::from_rgb(248, 113, 113);

const TEXT_PRIMARY: Color32 = Color32::from_rgb(248, 250, 252);
const TEXT_BODY: Color32 = Color32::from_rgb(203, 213, 225);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);
const TEXT_DIM: Color32 = Color32::from_rgb(100, 116, 139);
const TEXT_FAINT: Color32 = Color32::from_rgb(71, 85, 105);

/// Hard upper bound on queued non-frame worker events while the UI thread is
/// stalled or occluded. Older `AgentEvent`s are dropped first so session
/// lifecycle transitions (`Connecting`/`Connected`/`Disconnected`) are preserved.
const MAX_QUEUED_EVENTS: usize = 256;

/// Pause daemon frame streaming if `eframe::App::ui()` has not run for this
/// long (3x the 250ms visible idle repaint cadence), avoiding wasted GPU
/// readback when the Sway window is hidden, occluded, locked, or DPMS-off.
const UI_STALL_PAUSE_AFTER: Duration = Duration::from_millis(750);

enum WorkerCmd {
    SelectSession(String),
    StopSession { session_id: String, base: PathBuf },
    SetControlActive(bool),
    SendInput(WatchInput),
    SendHumanAction(HumanControlAction),
    SetFollow(bool),
    SetPaused(bool),
    Shutdown,
}

struct WorkerHandle {
    tx: Sender<WorkerCmd>,
    wake_tx: Option<File>,
}

impl WorkerHandle {
    fn send(&self, cmd: WorkerCmd) -> std::result::Result<(), mpsc::SendError<WorkerCmd>> {
        let res = self.tx.send(cmd);
        if let Some(ref f) = self.wake_tx {
            let mut f_ref = f;
            let _ = f_ref.write(&[1u8]);
        }
        res
    }
}

fn make_nonblocking_pipe() -> Option<(File, File)> {
    let (rfd, wfd) = rustix::pipe::pipe().ok()?;
    for fd in [&rfd, &wfd] {
        if let Ok(flags) = fcntl_getfl(fd) {
            let _ = fcntl_setfl(fd, flags | OFlags::NONBLOCK);
        }
    }
    Some((File::from(rfd), File::from(wfd)))
}

struct FramePayload {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    src_width: u32,
    src_height: u32,
    pointer: [i32; 2],
    windows: usize,
    renderer: String,
    changed_box: Option<[u32; 4]>,
    pointer_constraint: Option<String>,
}

enum WorkerEvent {
    Connecting {
        session_id: String,
    },
    Connected {
        session_id: String,
        width: u32,
        height: u32,
        renderer: String,
        windows: usize,
        pointer: [i32; 2],
    },
    AgentEvent {
        event: AgentEvent,
        pointer: [i32; 2],
        windows: usize,
    },
    PointerConstraint(Option<String>),
    HumanRequest {
        active: bool,
        reason: Option<String>,
        timeout_ms: Option<u64>,
    },
    Notice(String),
    Disconnected,
}

struct MailboxBatch {
    sessions: Option<Vec<RegisteredSession>>,
    events: VecDeque<WorkerEvent>,
    frame: Option<FramePayload>,
}

struct WatchMailboxInner {
    sessions: Option<Vec<RegisteredSession>>,
    events: VecDeque<WorkerEvent>,
    latest_frame: Option<FramePayload>,
    spare_rgba: Vec<u8>,
    repaint_pending: bool,
    last_ui_tick: Instant,
    ui_occluded: bool,
    closed: bool,
}

/// Bounded, non-blocking, drop-oldest mailbox between `unbox-watch-io` and the
/// `eframe` UI thread.
///
/// Guarantees O(1) frame memory (at most 2 RGBA buffers total, reused in-place)
/// and bounded event memory even if Wayland/Sway stops firing frame callbacks
/// for hours while the viewer window is hidden, locked, or DPMS-off.
struct WatchMailbox {
    inner: Mutex<WatchMailboxInner>,
}

impl WatchMailbox {
    fn new(now: Instant) -> Self {
        Self {
            inner: Mutex::new(WatchMailboxInner {
                sessions: None,
                events: VecDeque::with_capacity(32),
                latest_frame: None,
                spare_rgba: Vec::new(),
                repaint_pending: false,
                last_ui_tick: now,
                ui_occluded: false,
                closed: false,
            }),
        }
    }

    fn close(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.latest_frame = None;
        inner.spare_rgba = Vec::new();
        inner.events.clear();
        inner.sessions = None;
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    fn is_ui_stalled(&self, now: Instant) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.ui_occluded
            || now.saturating_duration_since(inner.last_ui_tick) >= UI_STALL_PAUSE_AFTER
    }

    /// Coalesce session list updates to the latest snapshot. Returns
    /// `Some(should_repaint)` or `None` if the UI has closed.
    fn push_sessions(&self, list: Vec<RegisteredSession>) -> Option<bool> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return None;
        }
        inner.sessions = Some(list);
        Some(mark_repaint_needed(&mut inner))
    }

    /// Enqueue a bounded non-frame event, dropping the oldest `AgentEvent` first
    /// if the queue is at capacity. Lifecycle transitions clear any stale
    /// pending frame from a previous session.
    fn push_event(&self, ev: WorkerEvent) -> Option<bool> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return None;
        }
        if matches!(
            ev,
            WorkerEvent::Connecting { .. } | WorkerEvent::Disconnected
        ) {
            if let Some(old) = inner.latest_frame.take() {
                store_spare_rgba(&mut inner.spare_rgba, old.rgba);
            }
            // Drop any stale events (AgentEvent, PointerConstraint, HumanRequest)
            // queued from the previous session so they cannot leak across switches.
            inner.events.clear();
            if matches!(ev, WorkerEvent::Disconnected) {
                inner.spare_rgba = Vec::new();
            }
        }
        if inner.events.len() >= MAX_QUEUED_EVENTS {
            if let Some(pos) = inner
                .events
                .iter()
                .position(|e| matches!(e, WorkerEvent::AgentEvent { .. }))
            {
                inner.events.remove(pos);
            } else {
                inner.events.pop_front();
            }
        }
        inner.events.push_back(ev);
        Some(mark_repaint_needed(&mut inner))
    }

    /// Overwrite the single pending frame slot in-place and return a reusable
    /// RGBA buffer (either from the overwritten unconsumed frame or from the
    /// UI-recycled spare slot) so steady-state streaming performs zero per-frame
    /// heap allocations.
    fn push_frame(&self, frame: FramePayload) -> Option<(Vec<u8>, bool)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return None;
        }
        let recycled = if let Some(old) = inner.latest_frame.replace(frame) {
            old.rgba
        } else {
            std::mem::take(&mut inner.spare_rgba)
        };
        let should_repaint = mark_repaint_needed(&mut inner);
        Some((recycled, should_repaint))
    }

    /// Drain all pending updates on the UI thread, record a live UI heartbeat,
    /// and re-arm coalesced repaint notifications.
    fn drain(&self, now: Instant, occluded: bool) -> MailboxBatch {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_ui_tick = now;
        inner.ui_occluded = occluded;
        inner.repaint_pending = false;
        MailboxBatch {
            sessions: inner.sessions.take(),
            events: std::mem::take(&mut inner.events),
            frame: inner.latest_frame.take(),
        }
    }

    /// Return a consumed RGBA buffer from the UI thread for reuse by the worker.
    fn recycle_rgba(&self, mut buf: Vec<u8>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        buf.clear();
        store_spare_rgba(&mut inner.spare_rgba, buf);
    }

    /// Check out the UI-recycled spare RGBA buffer before reading an SHM frame
    /// so steady-state streaming reuses a single allocation.
    fn take_spare_rgba(&self) -> Vec<u8> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut inner.spare_rgba)
    }
}

fn mark_repaint_needed(inner: &mut WatchMailboxInner) -> bool {
    if inner.repaint_pending {
        false
    } else {
        inner.repaint_pending = true;
        true
    }
}

fn store_spare_rgba(spare: &mut Vec<u8>, mut candidate: Vec<u8>) {
    candidate.clear();
    if candidate.capacity() > spare.capacity() {
        *spare = candidate;
    }
}

struct WorkerConfig {
    extra_bases: Vec<PathBuf>,
    initial_selector: Option<String>,
    fps: u32,
    follow: bool,
}

struct WorkerDone {
    state: Mutex<bool>,
    cv: Condvar,
}

impl WorkerDone {
    fn new() -> Self {
        Self {
            state: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn mark_done(&self) {
        let mut done = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.cv.notify_all();
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut done = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while !*done {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (guard, wait_res) = self
                .cv
                .wait_timeout(done, rem)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if wait_res.timed_out() {
                return *done;
            }
        }
        true
    }
}

fn spawn_watch_worker(
    cfg: WorkerConfig,
    ctx: egui::Context,
    mailbox: Arc<WatchMailbox>,
) -> (WorkerHandle, Arc<WorkerDone>, JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (wake_rx, wake_tx) = match make_nonblocking_pipe() {
        Some((r, w)) => (Some(r), Some(w)),
        None => (None, None),
    };
    let done = Arc::new(WorkerDone::new());
    let done_bg = Arc::clone(&done);

    let handle = thread::Builder::new()
        .name("unbox-watch-io".into())
        .spawn(move || {
            run_watch_worker(cfg, ctx, cmd_rx, wake_rx, mailbox);
            done_bg.mark_done();
        })
        .expect("spawn unbox-watch-io thread");

    (
        WorkerHandle {
            tx: cmd_tx,
            wake_tx,
        },
        done,
        handle,
    )
}

fn drain_wake_pipe(wake_rx: &mut Option<File>) {
    if let Some(ref mut f) = *wake_rx {
        let mut buf = [0u8; 64];
        while matches!(f.read(&mut buf), Ok(n) if n > 0) {}
    }
}

fn run_watch_worker(
    cfg: WorkerConfig,
    ctx: egui::Context,
    cmd_rx: Receiver<WorkerCmd>,
    mut wake_rx: Option<File>,
    mailbox: Arc<WatchMailbox>,
) {
    let emit_sessions = |list: Vec<RegisteredSession>| -> bool {
        match mailbox.push_sessions(list) {
            Some(true) => {
                ctx.request_repaint();
                true
            }
            Some(false) => true,
            None => false,
        }
    };
    let emit_event = |ev: WorkerEvent| -> bool {
        match mailbox.push_event(ev) {
            Some(true) => {
                ctx.request_repaint();
                true
            }
            Some(false) => true,
            None => false,
        }
    };

    let mut sessions = session::discover_sessions(&cfg.extra_bases);
    if !emit_sessions(sessions.clone()) {
        return;
    }

    let mut follow_enabled = cfg.follow;
    let mut paused = false;
    let mut auto_paused = false;
    let mut desired_session_id: Option<String> = if let Some(ref sel) = cfg.initial_selector {
        select_session_index(&sessions, sel).map(|i| sessions[i].state.session_id.clone())
    } else {
        sessions.first().map(|s| s.state.session_id.clone())
    };
    let mut active_session_id: Option<String> = None;
    let mut client: Option<WatchClient> = None;
    let mut last_discovery = Instant::now();
    let mut retry_after = Instant::now();
    let mut shm_scratch: Vec<u8> = Vec::new();

    loop {
        if mailbox.is_closed() {
            return;
        }

        // 1. Drain UI commands without blocking.
        let mut need_switch = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WorkerCmd::Shutdown => return,
                WorkerCmd::SelectSession(id) => {
                    if desired_session_id.as_deref() != Some(id.as_str()) || client.is_none() {
                        desired_session_id = Some(id);
                        paused = false;
                        need_switch = true;
                        retry_after = Instant::now();
                    }
                }
                WorkerCmd::StopSession { session_id, base } => {
                    let was_active = active_session_id.as_deref() == Some(session_id.as_str())
                        || desired_session_id.as_deref() == Some(session_id.as_str());
                    if was_active {
                        client = None;
                        active_session_id = None;
                        desired_session_id = None;
                        paused = false;
                        if !emit_event(WorkerEvent::Disconnected) {
                            return;
                        }
                    }
                    let stop_res = session::stop(&base);
                    if let Err(ref err) = stop_res {
                        let msg =
                            format!("Failed to stop {}: {err}", short_session_label(&session_id));
                        eprintln!("unbox watch: {msg}");
                        if !emit_event(WorkerEvent::Notice(msg)) {
                            return;
                        }
                        retry_after = Instant::now() + Duration::from_secs(2);
                    }
                    sessions = session::discover_sessions(&cfg.extra_bases);
                    last_discovery = Instant::now();
                    if !emit_sessions(sessions.clone()) {
                        return;
                    }
                    if was_active
                        && stop_res.is_ok()
                        && let Some(next) = sessions.first()
                    {
                        desired_session_id = Some(next.state.session_id.clone());
                        retry_after = Instant::now();
                    } else if was_active
                        && stop_res.is_err()
                        && let Some(next) =
                            sessions.iter().find(|s| s.state.session_id != session_id)
                    {
                        desired_session_id = Some(next.state.session_id.clone());
                        retry_after = Instant::now();
                    }
                }
                WorkerCmd::SetControlActive(active) => {
                    if let Some(ref mut c) = client {
                        let _ = c.send_control(&WatchControl {
                            control_active: Some(active),
                            input: (!active).then_some(WatchInput::ReleaseAll),
                            ..Default::default()
                        });
                    }
                }
                WorkerCmd::SendInput(input) => {
                    if let Some(ref mut c) = client {
                        let _ = c.send_control(&WatchControl {
                            input: Some(input),
                            ..Default::default()
                        });
                    }
                }
                WorkerCmd::SendHumanAction(action) => {
                    if let Some(ref mut c) = client {
                        let _ = c.send_control(&WatchControl {
                            human_action: Some(action),
                            ..Default::default()
                        });
                    }
                }
                WorkerCmd::SetFollow(enabled) => {
                    follow_enabled = enabled;
                    if let Some(ref mut c) = client {
                        let _ = c.send_control(&WatchControl {
                            follow: Some(enabled),
                            ..Default::default()
                        });
                    }
                }
                WorkerCmd::SetPaused(p) => {
                    let prev_effective = paused || auto_paused;
                    paused = p;
                    let next_effective = paused || auto_paused;
                    if next_effective != prev_effective
                        && let Some(ref mut c) = client
                    {
                        let _ = c.send_control(&WatchControl {
                            paused: Some(next_effective),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        // 1b. Auto-pause daemon streaming when the UI thread stops rendering
        // (hidden Sway workspace, scratchpad, screen lock, or DPMS-off), and
        // immediately resume when the UI wakes up.
        let want_auto_pause = mailbox.is_ui_stalled(Instant::now());
        if want_auto_pause != auto_paused {
            let prev_effective = paused || auto_paused;
            auto_paused = want_auto_pause;
            let next_effective = paused || auto_paused;
            if next_effective != prev_effective
                && let Some(ref mut c) = client
            {
                let _ = c.send_control(&WatchControl {
                    paused: Some(next_effective),
                    ..Default::default()
                });
            }
        }

        // 2. Periodically refresh host-wide active session list.
        if last_discovery.elapsed() >= Duration::from_millis(1200) {
            last_discovery = Instant::now();
            let discovered = session::discover_sessions(&cfg.extra_bases);
            if discovered != sessions {
                sessions = discovered;
                if !emit_sessions(sessions.clone()) {
                    return;
                }
            }
            if desired_session_id.is_none() && !sessions.is_empty() {
                let idx = cfg
                    .initial_selector
                    .as_deref()
                    .and_then(|sel| select_session_index(&sessions, sel))
                    .unwrap_or(0);
                desired_session_id = Some(sessions[idx].state.session_id.clone());
                retry_after = Instant::now();
            }
        }

        // 3. Connect or switch stream when needed.
        if need_switch {
            client = None;
            active_session_id = None;
        }

        if client.is_none() && Instant::now() >= retry_after {
            let target = desired_session_id
                .as_deref()
                .and_then(|id| sessions.iter().find(|s| s.state.session_id == id))
                .or_else(|| sessions.first())
                .cloned();

            if let Some(reg) = target {
                let target_id = reg.state.session_id.clone();
                desired_session_id = Some(target_id.clone());
                if !emit_event(WorkerEvent::Connecting {
                    session_id: target_id.clone(),
                }) {
                    return;
                }
                let req_w = reg.state.resolution.width.min(1280);
                let req_h = reg.state.resolution.height.min(720);
                match WatchClient::connect_with_shm(
                    &reg.state.paths.ctl_sock,
                    cfg.fps,
                    req_w,
                    req_h,
                    70,
                    true,
                ) {
                    Ok(mut new_client) => {
                        if follow_enabled {
                            let _ = new_client.send_control(&WatchControl {
                                follow: Some(true),
                                ..Default::default()
                            });
                        }
                        if paused || auto_paused {
                            let _ = new_client.send_control(&WatchControl {
                                paused: Some(true),
                                ..Default::default()
                            });
                        }
                        active_session_id = Some(target_id.clone());
                        let w = reg.state.resolution.width;
                        let h = reg.state.resolution.height;
                        let renderer = if reg.state.policy.gpu {
                            "gles".to_string()
                        } else {
                            "pixman".to_string()
                        };
                        if !emit_event(WorkerEvent::Connected {
                            session_id: target_id,
                            width: w,
                            height: h,
                            renderer,
                            windows: 0,
                            pointer: [(w / 2) as i32, (h / 2) as i32],
                        }) {
                            return;
                        }
                        client = Some(new_client);
                    }
                    Err(_) => {
                        // Refresh session list on failed connect and back off briefly.
                        let discovered = session::discover_sessions(&cfg.extra_bases);
                        if discovered != sessions {
                            sessions = discovered;
                            if !emit_sessions(sessions.clone()) {
                                return;
                            }
                        }
                        if desired_session_id
                            .as_deref()
                            .is_some_and(|id| !sessions.iter().any(|s| s.state.session_id == id))
                        {
                            desired_session_id =
                                sessions.first().map(|s| s.state.session_id.clone());
                        }
                        if sessions.is_empty() && !emit_event(WorkerEvent::Disconnected) {
                            return;
                        }
                        retry_after = Instant::now() + Duration::from_millis(500);
                    }
                }
            }
        }

        // 4. Wait reactively on both the active watch socket AND the UI wakeup
        // pipe so interactive [CONTROL] inputs leave the viewer in <0.5ms.
        if let Some(ref mut active_client) = client {
            let wait = Timespec {
                tv_sec: 0,
                tv_nsec: 25_000_000,
            };
            if let Some(ref wake) = wake_rx {
                let mut pfds = [
                    PollFd::new(&*active_client, PollFlags::IN),
                    PollFd::new(wake, PollFlags::IN),
                ];
                let _ = poll(&mut pfds, Some(&wait));
                if pfds[1].revents().contains(PollFlags::IN) {
                    drain_wake_pipe(&mut wake_rx);
                }
            } else {
                let mut pfd = [PollFd::new(&*active_client, PollFlags::IN)];
                let _ = poll(&mut pfd, Some(&wait));
            }

            let mut disconnected = false;
            match active_client.drain_messages() {
                Ok(msgs) => {
                    let mut latest_frame: Option<WatchMessage> = None;
                    for msg in msgs {
                        match msg {
                            WatchMessage::Shutdown => {
                                disconnected = true;
                                break;
                            }
                            WatchMessage::Hello {
                                session_id,
                                width,
                                height,
                                renderer,
                                windows,
                                pointer,
                                pointer_constraint,
                                human_request,
                                ..
                            } => {
                                active_session_id = Some(session_id.clone());
                                if !emit_event(WorkerEvent::Connected {
                                    session_id,
                                    width,
                                    height,
                                    renderer,
                                    windows,
                                    pointer,
                                }) {
                                    return;
                                }
                                if !emit_event(WorkerEvent::PointerConstraint(pointer_constraint)) {
                                    return;
                                }
                                if let Some(req) = human_request
                                    && !emit_event(WorkerEvent::HumanRequest {
                                        active: true,
                                        reason: Some(req.reason),
                                        timeout_ms: Some(req.timeout_ms),
                                    })
                                {
                                    return;
                                }
                            }
                            WatchMessage::PointerConstraint { constraint } => {
                                if !emit_event(WorkerEvent::PointerConstraint(constraint)) {
                                    return;
                                }
                            }
                            WatchMessage::HumanRequest {
                                active,
                                reason,
                                timeout_ms,
                            } => {
                                if !emit_event(WorkerEvent::HumanRequest {
                                    active,
                                    reason,
                                    timeout_ms,
                                }) {
                                    return;
                                }
                            }
                            WatchMessage::Event {
                                event,
                                pointer,
                                windows,
                                ..
                            } => {
                                if !emit_event(WorkerEvent::AgentEvent {
                                    event,
                                    pointer,
                                    windows,
                                }) {
                                    return;
                                }
                            }
                            WatchMessage::Frame { .. } | WatchMessage::ShmFrame { .. } => {
                                latest_frame = Some(msg);
                            }
                        }
                    }

                    if !disconnected
                        && !auto_paused
                        && let Some(frame_msg) = latest_frame
                    {
                        if shm_scratch.capacity() == 0 {
                            shm_scratch = mailbox.take_spare_rgba();
                        }
                        if let Some(frame) =
                            decode_frame_message(active_client, frame_msg, &mut shm_scratch)
                        {
                            match mailbox.push_frame(frame) {
                                Some((recycled, should_repaint)) => {
                                    shm_scratch = recycled;
                                    if should_repaint {
                                        ctx.request_repaint();
                                    }
                                }
                                None => return,
                            }
                        }
                    }
                }
                Err(_) => {
                    disconnected = true;
                }
            }

            if disconnected {
                client = None;
                shm_scratch = Vec::new();
                let dead_id = active_session_id.take();
                sessions = session::discover_sessions(&cfg.extra_bases);
                if !emit_sessions(sessions.clone()) {
                    return;
                }
                if desired_session_id == dead_id
                    || desired_session_id
                        .as_deref()
                        .is_some_and(|id| !sessions.iter().any(|s| s.state.session_id == id))
                {
                    desired_session_id = sessions.first().map(|s| s.state.session_id.clone());
                }
                if !emit_event(WorkerEvent::Disconnected) {
                    return;
                }
                retry_after = Instant::now() + Duration::from_millis(200);
            }
        } else {
            // Standby: wait briefly for a command or next discovery/retry tick.
            if let Ok(cmd) = cmd_rx.recv_timeout(Duration::from_millis(80)) {
                match cmd {
                    WorkerCmd::Shutdown => return,
                    WorkerCmd::SelectSession(id) => {
                        desired_session_id = Some(id);
                        paused = false;
                        retry_after = Instant::now();
                    }
                    WorkerCmd::StopSession { session_id, base } => {
                        if desired_session_id.as_deref() == Some(session_id.as_str()) {
                            desired_session_id = None;
                        }
                        let stop_res = session::stop(&base);
                        if let Err(ref err) = stop_res {
                            let msg = format!(
                                "Failed to stop {}: {err}",
                                short_session_label(&session_id)
                            );
                            eprintln!("unbox watch: {msg}");
                            if !emit_event(WorkerEvent::Notice(msg)) {
                                return;
                            }
                            retry_after = Instant::now() + Duration::from_secs(2);
                        }
                        sessions = session::discover_sessions(&cfg.extra_bases);
                        last_discovery = Instant::now();
                        if !emit_sessions(sessions.clone()) {
                            return;
                        }
                        if desired_session_id.is_none()
                            && let Some(next) = sessions
                                .iter()
                                .find(|s| stop_res.is_ok() || s.state.session_id != session_id)
                        {
                            desired_session_id = Some(next.state.session_id.clone());
                            retry_after = Instant::now();
                        }
                    }
                    WorkerCmd::SetFollow(enabled) => follow_enabled = enabled,
                    WorkerCmd::SetPaused(p) => paused = p,
                    WorkerCmd::SetControlActive(_)
                    | WorkerCmd::SendInput(_)
                    | WorkerCmd::SendHumanAction(_) => {}
                }
            }
        }
    }
}

fn decode_frame_message(
    client: &mut WatchClient,
    msg: WatchMessage,
    shm_scratch: &mut Vec<u8>,
) -> Option<FramePayload> {
    match msg {
        WatchMessage::ShmFrame {
            width,
            height,
            src_width,
            src_height,
            pointer,
            windows,
            renderer,
            changed_box,
            pointer_constraint,
            shm_path,
            slot_offset,
            byte_len,
            ..
        } => {
            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4));
            if expected == Some(byte_len)
                && client.read_shm_frame(&shm_path, slot_offset, byte_len, shm_scratch)
            {
                let rgba = std::mem::take(shm_scratch);
                return Some(FramePayload {
                    rgba,
                    width,
                    height,
                    src_width,
                    src_height,
                    pointer,
                    windows,
                    renderer,
                    changed_box,
                    pointer_constraint,
                });
            }
            None
        }
        WatchMessage::Frame {
            src_width,
            src_height,
            pointer,
            windows,
            renderer,
            changed_box,
            pointer_constraint,
            data_base64,
            ..
        } => {
            let raw_bytes = base64::engine::general_purpose::STANDARD
                .decode(data_base64)
                .ok()?;
            let decoded =
                image::load_from_memory_with_format(&raw_bytes, image::ImageFormat::Jpeg).ok()?;
            let rgba_img = decoded.to_rgba8();
            let width = rgba_img.width();
            let height = rgba_img.height();
            Some(FramePayload {
                rgba: rgba_img.into_raw(),
                width,
                height,
                src_width,
                src_height,
                pointer,
                windows,
                renderer,
                changed_box,
                pointer_constraint,
            })
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionStatus {
    Standby,
    Connecting(String),
    Connected(String),
}

struct GuiWatchApp {
    cmd_tx: WorkerHandle,
    mailbox: Arc<WatchMailbox>,
    worker_done: Arc<WorkerDone>,
    worker: Option<JoinHandle<()>>,

    sessions: Vec<RegisteredSession>,
    status: ConnectionStatus,
    src_w: u32,
    src_h: u32,
    renderer: String,
    windows: usize,
    pointer: [i32; 2],

    texture: Option<TextureHandle>,
    camera: SkydiveCamera,
    kinetic: KineticOverlay,
    ticker: ActionTicker,
    frame_times: VecDeque<Instant>,

    follow_enabled: bool,
    trails_enabled: bool,
    hud_enabled: bool,
    paused: bool,
    control_enabled: bool,
    control_skip_pointer_frame: bool,
    cursor_grabbed: bool,
    pointer_constraint: Option<String>,
    control_buttons_down: u8,
    last_control_xy: Option<[i32; 2]>,
    last_locked_hover_pos: Option<Pos2>,
    scroll_accum_x: f32,
    scroll_accum_y: f32,
    last_notice: Option<String>,
    prev_control_mods: (bool, bool, bool, bool),
    sent_control_mods: (bool, bool, bool, bool),
    control_keys_down: HashSet<String>,
    human_request: Option<(String, Option<u64>)>,
    show_picker: bool,
    picker_cursor: usize,

    started_at: Instant,
    last_tick: Instant,
    last_title: String,
}

impl GuiWatchApp {
    fn new(cc: &eframe::CreationContext<'_>, opts: WatchOptions) -> Self {
        apply_unbox_theme(&cc.egui_ctx);

        let extra_bases: Vec<PathBuf> = opts.extra_base.iter().cloned().collect();
        let worker_cfg = WorkerConfig {
            extra_bases,
            initial_selector: opts.session_selector.clone(),
            fps: opts.fps,
            follow: opts.follow,
        };
        let now = Instant::now();
        let mailbox = Arc::new(WatchMailbox::new(now));
        let (cmd_tx, worker_done, worker) =
            spawn_watch_worker(worker_cfg, cc.egui_ctx.clone(), Arc::clone(&mailbox));

        let mut kinetic = KineticOverlay::new();
        kinetic.reset([640, 360]);

        Self {
            cmd_tx,
            mailbox,
            worker_done,
            worker: Some(worker),
            sessions: Vec::new(),
            status: ConnectionStatus::Standby,
            src_w: 1280,
            src_h: 720,
            renderer: "gles".into(),
            windows: 0,
            pointer: [640, 360],
            texture: None,
            camera: SkydiveCamera::new(1280, 720, opts.follow),
            kinetic,
            ticker: ActionTicker::default(),
            frame_times: VecDeque::with_capacity(64),
            follow_enabled: opts.follow,
            trails_enabled: opts.trails,
            hud_enabled: opts.hud,
            paused: false,
            control_enabled: false,
            control_skip_pointer_frame: false,
            cursor_grabbed: false,
            pointer_constraint: None,
            control_buttons_down: 0,
            last_control_xy: None,
            last_locked_hover_pos: None,
            scroll_accum_x: 0.0,
            scroll_accum_y: 0.0,
            last_notice: None,
            prev_control_mods: (false, false, false, false),
            sent_control_mods: (false, false, false, false),
            control_keys_down: HashSet::new(),
            human_request: None,
            show_picker: opts.picker,
            picker_cursor: 0,
            started_at: now,
            last_tick: now,
            last_title: String::new(),
        }
    }

    fn active_session_id(&self) -> Option<&str> {
        match &self.status {
            ConnectionStatus::Connected(id) | ConnectionStatus::Connecting(id) => Some(id.as_str()),
            ConnectionStatus::Standby => None,
        }
    }

    fn active_session_idx(&self) -> Option<usize> {
        let id = self.active_session_id()?;
        self.sessions.iter().position(|s| s.state.session_id == id)
    }

    fn active_display_name(&self) -> Option<String> {
        let id = self.active_session_id()?;
        if let Some(reg) = self.sessions.iter().find(|s| s.state.session_id == id) {
            Some(reg.state.display_name().to_string())
        } else {
            Some(id.to_string())
        }
    }

    fn measured_fps(&mut self, now: Instant) -> f32 {
        while let Some(&front) = self.frame_times.front() {
            if now.saturating_duration_since(front) > Duration::from_secs(2) {
                self.frame_times.pop_front();
            } else {
                break;
            }
        }
        self.frame_times.len() as f32 / 2.0
    }

    fn select_session_by_idx(&mut self, idx: usize) {
        let Some(reg) = self.sessions.get(idx) else {
            return;
        };
        let target_id = reg.state.session_id.clone();
        if self.active_session_id() == Some(target_id.as_str())
            && matches!(self.status, ConnectionStatus::Connected(_))
        {
            self.show_picker = false;
            return;
        }
        self.disable_control();
        self.pointer_constraint = None;
        self.human_request = None;
        self.last_notice = None;
        self.picker_cursor = idx;
        self.paused = false;
        self.show_picker = false;
        self.texture = None;
        self.kinetic = KineticOverlay::new();
        self.scroll_accum_x = 0.0;
        self.scroll_accum_y = 0.0;
        self.ticker.clear();
        self.frame_times.clear();
        self.status = ConnectionStatus::Connecting(target_id.clone());
        let _ = self.cmd_tx.send(WorkerCmd::SelectSession(target_id));
    }

    fn stop_session_by_idx(&mut self, idx: usize) {
        let Some(reg) = self.sessions.get(idx) else {
            return;
        };
        let session_id = reg.state.session_id.clone();
        let base = reg.state.paths.base.clone();
        if self.active_session_id() == Some(session_id.as_str()) {
            self.disable_control();
            self.pointer_constraint = None;
            self.human_request = None;
            self.status = ConnectionStatus::Standby;
            self.texture = None;
            self.kinetic = KineticOverlay::new();
            self.scroll_accum_x = 0.0;
            self.scroll_accum_y = 0.0;
            self.ticker.clear();
            self.frame_times.clear();
            self.paused = false;
        }
        let _ = self
            .cmd_tx
            .send(WorkerCmd::StopSession { session_id, base });
    }

    fn is_pointer_locked_control(&self) -> bool {
        self.control_enabled && self.pointer_constraint.as_deref() == Some("locked")
    }

    fn enable_control(&mut self, ctx: &egui::Context, now: Instant) {
        if !matches!(self.status, ConnectionStatus::Connected(_)) {
            return;
        }
        if self.follow_enabled {
            self.follow_enabled = false;
            self.camera.set_enabled(false, now);
            let _ = self.cmd_tx.send(WorkerCmd::SetFollow(false));
        }
        if self.paused {
            self.paused = false;
            let _ = self.cmd_tx.send(WorkerCmd::SetPaused(false));
        }
        self.show_picker = false;
        self.control_enabled = true;
        self.control_skip_pointer_frame = true;
        self.control_buttons_down = 0;
        self.last_control_xy = None;
        self.last_locked_hover_pos = None;
        self.scroll_accum_x = 0.0;
        self.scroll_accum_y = 0.0;
        self.prev_control_mods = ctx.input(|i| modifiers_tuple(i.modifiers));
        self.sent_control_mods = (false, false, false, false);
        self.control_keys_down.clear();
        let _ = self.cmd_tx.send(WorkerCmd::SetControlActive(true));
    }

    fn disable_control(&mut self) {
        if self.control_enabled {
            self.control_enabled = false;
            self.control_skip_pointer_frame = false;
            self.control_buttons_down = 0;
            self.last_control_xy = None;
            self.last_locked_hover_pos = None;
            self.scroll_accum_x = 0.0;
            self.scroll_accum_y = 0.0;
            self.prev_control_mods = (false, false, false, false);
            self.sent_control_mods = (false, false, false, false);
            self.control_keys_down.clear();
            let _ = self.cmd_tx.send(WorkerCmd::SetControlActive(false));
        }
    }

    fn sync_cursor_grab(&mut self, ctx: &egui::Context) {
        let want_grab = self.is_pointer_locked_control();
        if want_grab != self.cursor_grabbed {
            self.cursor_grabbed = want_grab;
            self.last_locked_hover_pos = None;
            if want_grab {
                ctx.send_viewport_cmd(ViewportCommand::CursorGrab(CursorGrab::Locked));
                ctx.send_viewport_cmd(ViewportCommand::CursorVisible(false));
            } else {
                ctx.send_viewport_cmd(ViewportCommand::CursorGrab(CursorGrab::None));
                ctx.send_viewport_cmd(ViewportCommand::CursorVisible(true));
            }
        }
    }

    fn send_human_action(&mut self, action: HumanControlAction) {
        self.disable_control();
        self.human_request = None;
        let _ = self.cmd_tx.send(WorkerCmd::SendHumanAction(action));
    }

    fn toggle_follow(&mut self, now: Instant) {
        self.follow_enabled = !self.follow_enabled;
        self.camera.set_enabled(self.follow_enabled, now);
        let _ = self.cmd_tx.send(WorkerCmd::SetFollow(self.follow_enabled));
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        let _ = self.cmd_tx.send(WorkerCmd::SetPaused(self.paused));
    }

    fn drain_worker_events(&mut self, ctx: &egui::Context, now: Instant) {
        let occluded = ctx.input(|i| {
            let vp = i.viewport();
            vp.occluded == Some(true) || vp.minimized == Some(true)
        });
        let batch = self.mailbox.drain(now, occluded);

        if let Some(list) = batch.sessions {
            self.sessions = list;
            if self.sessions.is_empty() {
                self.picker_cursor = 0;
            } else if let Some(idx) = self.active_session_idx() {
                self.picker_cursor = self.picker_cursor.min(self.sessions.len() - 1);
                if !self.show_picker {
                    self.picker_cursor = idx;
                }
            } else {
                self.picker_cursor = self.picker_cursor.min(self.sessions.len() - 1);
            }
        }

        for ev in batch.events {
            match ev {
                WorkerEvent::Connecting { session_id } => {
                    if !matches!(self.status, ConnectionStatus::Connected(ref cur) if cur == &session_id)
                    {
                        self.status = ConnectionStatus::Connecting(session_id);
                    }
                }
                WorkerEvent::Connected {
                    session_id,
                    width,
                    height,
                    renderer,
                    windows,
                    pointer,
                } => {
                    let changed_session = self.active_session_id() != Some(session_id.as_str());
                    self.status = ConnectionStatus::Connected(session_id);
                    self.src_w = width.max(1);
                    self.src_h = height.max(1);
                    self.renderer = renderer;
                    self.windows = windows;
                    self.pointer = pointer;
                    self.camera.set_desktop_size(self.src_w, self.src_h);
                    if changed_session {
                        self.pointer_constraint = None;
                        self.human_request = None;
                        self.last_notice = None;
                        self.scroll_accum_x = 0.0;
                        self.scroll_accum_y = 0.0;
                        self.kinetic.reset(pointer);
                        self.ticker.clear();
                        self.frame_times.clear();
                        self.texture = None;
                    } else {
                        self.kinetic.set_pointer(pointer[0], pointer[1], now);
                    }
                }
                WorkerEvent::AgentEvent {
                    event,
                    pointer,
                    windows,
                } => {
                    self.pointer = pointer;
                    self.windows = windows;
                    self.ticker.push_event(&event);
                    match &event.event {
                        AgentEventKind::PointerMove { x, y } => {
                            self.kinetic.set_pointer(*x, *y, now);
                            self.camera.focus_point(*x as f32, *y as f32, 1.85, now);
                        }
                        AgentEventKind::Click {
                            x,
                            y,
                            button,
                            count,
                        } => {
                            self.kinetic.on_click(*x, *y, *button, *count, now);
                            self.camera.focus_point(*x as f32, *y as f32, 2.2, now);
                        }
                        AgentEventKind::DragStart {
                            x,
                            y,
                            to_x,
                            to_y,
                            button,
                        } => {
                            self.kinetic
                                .on_drag_start(*x, *y, *to_x, *to_y, *button, now);
                            let bx = (*x).min(*to_x) as f32;
                            let by = (*y).min(*to_y) as f32;
                            let bw = x.abs_diff(*to_x).max(40) as f32;
                            let bh = y.abs_diff(*to_y).max(40) as f32;
                            self.camera.focus_region(bx, by, bw, bh, now);
                        }
                        AgentEventKind::DragEnd { to, button, .. } => {
                            self.kinetic.on_drag_end(*to, *button, now);
                        }
                        AgentEventKind::Scroll { x, y, dx, dy } => {
                            self.kinetic.on_scroll(*x, *y, *dx, *dy, now);
                            self.camera.focus_point(*x as f32, *y as f32, 1.9, now);
                        }
                        AgentEventKind::Type { .. } | AgentEventKind::Key { .. } => {
                            self.kinetic.on_key_activity(false, now);
                            self.camera
                                .focus_point(pointer[0] as f32, pointer[1] as f32, 2.0, now);
                        }
                        AgentEventKind::Hotkey { .. } => {
                            self.kinetic.on_key_activity(true, now);
                        }
                        AgentEventKind::ScreenChange { changed_box, .. } => {
                            self.kinetic.on_region(*changed_box, false, now);
                            self.camera.focus_region(
                                changed_box[0] as f32,
                                changed_box[1] as f32,
                                changed_box[2] as f32,
                                changed_box[3] as f32,
                                now,
                            );
                        }
                        AgentEventKind::Popup { delta, rect } => {
                            if *delta > 0
                                && let Some(r) = rect
                            {
                                self.kinetic.on_region(
                                    [r.x.max(0) as u32, r.y.max(0) as u32, r.width, r.height],
                                    true,
                                    now,
                                );
                                self.camera.focus_region(
                                    r.x as f32,
                                    r.y as f32,
                                    r.width as f32,
                                    r.height as f32,
                                    now,
                                );
                            }
                        }
                        AgentEventKind::Resize { width, height } => {
                            self.src_w = (*width).max(1);
                            self.src_h = (*height).max(1);
                            self.camera.set_desktop_size(self.src_w, self.src_h);
                        }
                        _ => {}
                    }
                }
                WorkerEvent::PointerConstraint(constraint) => {
                    self.pointer_constraint = constraint;
                }
                WorkerEvent::HumanRequest {
                    active,
                    reason,
                    timeout_ms,
                } => {
                    if active {
                        self.human_request = Some((
                            reason.unwrap_or_else(|| "Human intervention requested".into()),
                            timeout_ms,
                        ));
                        ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
                            UserAttentionType::Critical,
                        ));
                    } else {
                        self.human_request = None;
                    }
                }
                WorkerEvent::Notice(msg) => {
                    self.last_notice = Some(msg);
                }
                WorkerEvent::Disconnected => {
                    self.disable_control();
                    self.pointer_constraint = None;
                    self.human_request = None;
                    self.status = ConnectionStatus::Standby;
                    self.texture = None;
                    self.kinetic = KineticOverlay::new();
                    self.scroll_accum_x = 0.0;
                    self.scroll_accum_y = 0.0;
                    self.frame_times.clear();
                    self.paused = false;
                }
            }
        }

        if let Some(frame) = batch.frame {
            self.src_w = frame.src_width.max(1);
            self.src_h = frame.src_height.max(1);
            self.pointer = frame.pointer;
            self.windows = frame.windows;
            self.renderer = frame.renderer;
            self.pointer_constraint = frame.pointer_constraint;
            self.camera.set_desktop_size(self.src_w, self.src_h);
            self.kinetic
                .set_pointer(frame.pointer[0], frame.pointer[1], now);
            if let Some(bbox) = frame.changed_box {
                self.kinetic.on_region(bbox, false, now);
                self.camera.focus_region(
                    bbox[0] as f32,
                    bbox[1] as f32,
                    bbox[2] as f32,
                    bbox[3] as f32,
                    now,
                );
            }
            let expected_len = (frame.width as usize)
                .checked_mul(frame.height as usize)
                .and_then(|px| px.checked_mul(4));
            if frame.width > 0 && frame.height > 0 && expected_len == Some(frame.rgba.len()) {
                if self.frame_times.len() >= 256 {
                    self.frame_times.pop_front();
                }
                self.frame_times.push_back(now);
                let image = ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                );
                match self.texture {
                    Some(ref mut tex) => tex.set(image, TextureOptions::LINEAR),
                    None => {
                        self.texture = Some(ctx.load_texture(
                            "unbox-live-frame",
                            image,
                            TextureOptions::LINEAR,
                        ));
                    }
                }
            }
            self.mailbox.recycle_rgba(frame.rgba);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, now: Instant) {
        let (focused, toggle_control) = ctx.input(|i| {
            let toggle = i
                .events
                .iter()
                .any(|ev| is_control_toggle_event(ev, i.modifiers));
            (i.focused, toggle)
        });
        if !focused && self.control_enabled {
            self.disable_control();
            return;
        }
        if toggle_control && matches!(self.status, ConnectionStatus::Connected(_)) {
            if self.control_enabled {
                self.disable_control();
            } else {
                self.enable_control(ctx, now);
            }
            return;
        }

        if self.control_enabled {
            // Forward modifiers, keys, and egui-intercepted Copy/Cut/Paste
            // directly into the sandboxed compositor instead of viewer hotkeys.
            let (mods, key_events, combos) = ctx.input(|i| {
                let mods = modifiers_tuple(i.modifiers);
                let mut evs = Vec::new();
                let mut combos = Vec::new();
                for ev in &i.events {
                    match ev {
                        egui::Event::Key {
                            key,
                            pressed,
                            repeat: false,
                            ..
                        } if *key != Key::F9 => {
                            if let Some(xkb) = egui_key_to_xkb(*key) {
                                evs.push((xkb, *pressed));
                            }
                        }
                        egui::Event::Copy => combos.push("ctrl+c"),
                        egui::Event::Cut => combos.push("ctrl+x"),
                        egui::Event::Paste(_) => combos.push("ctrl+v"),
                        _ => {}
                    }
                }
                (mods, evs, combos)
            });
            for (name, now_down, prev_down, sent_down) in [
                (
                    "Shift_L",
                    mods.0,
                    self.prev_control_mods.0,
                    &mut self.sent_control_mods.0,
                ),
                (
                    "Control_L",
                    mods.1,
                    self.prev_control_mods.1,
                    &mut self.sent_control_mods.1,
                ),
                (
                    "Alt_L",
                    mods.2,
                    self.prev_control_mods.2,
                    &mut self.sent_control_mods.2,
                ),
                (
                    "Super_L",
                    mods.3,
                    self.prev_control_mods.3,
                    &mut self.sent_control_mods.3,
                ),
            ] {
                if now_down && !prev_down {
                    *sent_down = true;
                    let _ = self.cmd_tx.send(WorkerCmd::SendInput(WatchInput::Key {
                        key: name.into(),
                        pressed: true,
                    }));
                } else if !now_down && prev_down && *sent_down {
                    *sent_down = false;
                    let _ = self.cmd_tx.send(WorkerCmd::SendInput(WatchInput::Key {
                        key: name.into(),
                        pressed: false,
                    }));
                }
            }
            self.prev_control_mods = mods;
            for (key, pressed) in key_events {
                if pressed {
                    self.control_keys_down.insert(key.clone());
                } else if !self.control_keys_down.remove(&key) {
                    continue;
                }
                let _ = self
                    .cmd_tx
                    .send(WorkerCmd::SendInput(WatchInput::Key { key, pressed }));
            }
            for combo in combos {
                let _ = self.cmd_tx.send(WorkerCmd::SendInput(WatchInput::Combo {
                    combo: combo.into(),
                }));
            }
            return;
        }

        if ctx.egui_wants_keyboard_input() {
            return;
        }
        ctx.input(|i| {
            if i.key_pressed(Key::Q) {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            }
            if i.key_pressed(Key::Escape) {
                if self.show_picker {
                    self.show_picker = false;
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                return;
            }
            if i.key_pressed(Key::L) {
                self.show_picker = !self.show_picker;
                if let Some(idx) = self.active_session_idx() {
                    self.picker_cursor = idx;
                }
            }
            if self.show_picker {
                if i.key_pressed(Key::ArrowUp) && !self.sessions.is_empty() {
                    self.picker_cursor = if self.picker_cursor == 0 {
                        self.sessions.len() - 1
                    } else {
                        self.picker_cursor - 1
                    };
                }
                if i.key_pressed(Key::ArrowDown) && !self.sessions.is_empty() {
                    self.picker_cursor = (self.picker_cursor + 1) % self.sessions.len();
                }
                if i.key_pressed(Key::Enter) && self.picker_cursor < self.sessions.len() {
                    self.select_session_by_idx(self.picker_cursor);
                }
                let num_keys = [
                    Key::Num1,
                    Key::Num2,
                    Key::Num3,
                    Key::Num4,
                    Key::Num5,
                    Key::Num6,
                    Key::Num7,
                    Key::Num8,
                    Key::Num9,
                ];
                for (idx, key) in num_keys.into_iter().enumerate() {
                    if i.key_pressed(key) && idx < self.sessions.len() {
                        self.select_session_by_idx(idx);
                    }
                }
                return;
            }

            if i.key_pressed(Key::F) {
                self.toggle_follow(now);
            }
            if i.key_pressed(Key::C) {
                self.trails_enabled = !self.trails_enabled;
            }
            if i.key_pressed(Key::O) {
                self.hud_enabled = !self.hud_enabled;
            }
            if i.key_pressed(Key::P) || i.key_pressed(Key::Space) {
                self.toggle_pause();
            }
            if i.key_pressed(Key::Tab) && self.sessions.len() > 1 {
                let cur = self.active_session_idx().unwrap_or(0);
                let next = if i.modifiers.shift {
                    if cur == 0 {
                        self.sessions.len() - 1
                    } else {
                        cur - 1
                    }
                } else {
                    (cur + 1) % self.sessions.len()
                };
                self.select_session_by_idx(next);
            }

            let num_keys = [
                Key::Num1,
                Key::Num2,
                Key::Num3,
                Key::Num4,
                Key::Num5,
                Key::Num6,
                Key::Num7,
                Key::Num8,
                Key::Num9,
            ];
            for (idx, key) in num_keys.into_iter().enumerate() {
                if i.key_pressed(key) && idx < self.sessions.len() {
                    self.select_session_by_idx(idx);
                }
            }
        });
    }

    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let title = match &self.status {
            ConnectionStatus::Connected(_) => {
                let label = self
                    .active_display_name()
                    .unwrap_or_else(|| "session".into());
                let mode = if self.is_pointer_locked_control() {
                    " | LOCKED [F9 / Ctrl+Alt+G to release]"
                } else if self.control_enabled {
                    " | CONTROL [F9 / Ctrl+Alt+G to release]"
                } else if self.follow_enabled {
                    " | Skydive"
                } else {
                    ""
                };
                format!("UnBox Live | {label} ({}x{}){mode}", self.src_w, self.src_h)
            }
            ConnectionStatus::Connecting(_) => {
                let label = self
                    .active_display_name()
                    .unwrap_or_else(|| "session".into());
                format!("UnBox Live | Connecting to {label}...")
            }
            ConnectionStatus::Standby => "UnBox Live | Waiting for session...".into(),
        };
        if title != self.last_title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }

    fn render_top_bar(&mut self, ui: &mut Ui, now: Instant) {
        let ctx = ui.ctx().clone();
        let fps = self.measured_fps(now);
        let active_idx = self.active_session_idx();
        let chrome_interactive = !self.is_pointer_locked_control();

        let frame = Frame::NONE
            .fill(BG_TOP_BAR)
            .inner_margin(Margin::symmetric(10, 6));

        let resp = egui::Panel::top("unbox_top_bar")
            .exact_size(38.0)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    // 1. Live / Paused / Connecting / Standby pulsing retro badge
                    let (status_lbl, status_col, pulse_on) = match &self.status {
                        ConnectionStatus::Connected(_) if self.paused => {
                            ("PAUSED", ACCENT_AMBER, true)
                        }
                        ConnectionStatus::Connected(_) => (
                            "LIVE",
                            ACCENT_CYAN,
                            (self.started_at.elapsed().as_millis() / 550).is_multiple_of(2),
                        ),
                        ConnectionStatus::Connecting(_) => (
                            "CONNECTING",
                            ACCENT_SKY,
                            (self.started_at.elapsed().as_millis() / 350).is_multiple_of(2),
                        ),
                        ConnectionStatus::Standby => ("STANDBY", TEXT_DIM, false),
                    };
                    let status_interactive =
                        chrome_interactive && matches!(self.status, ConnectionStatus::Connected(_));
                    let status_resp = status_pill(
                        ui,
                        status_lbl,
                        status_col,
                        pulse_on,
                        status_interactive,
                    );
                    if status_interactive
                        && status_resp
                            .on_hover_text("Click or press [p] / [Space] to pause/resume")
                            .clicked()
                    {
                        self.toggle_pause();
                    }

                    // 2. Session switcher tabs
                    let mut switch_to: Option<usize> = None;
                    if self.sessions.len() > 1 {
                        for (i, reg) in self.sessions.iter().take(9).enumerate() {
                            let label = format!(
                                "[{}]{}",
                                i + 1,
                                short_session_label(reg.state.display_name())
                            );
                            let is_active = active_idx == Some(i);
                            let tab_resp = toggle_pill(
                                ui,
                                &label,
                                is_active,
                                ACCENT_SKY,
                                chrome_interactive,
                            );
                            if chrome_interactive
                                && tab_resp
                                    .on_hover_text(format!(
                                        "{} ({})\n{}",
                                        reg.state.session_id,
                                        reg.state.resolution,
                                        reg.state.paths.base.display()
                                    ))
                                    .clicked()
                            {
                                switch_to = Some(i);
                            }
                        }
                    } else if let Some(label) = self.active_display_name() {
                        ui.label(
                            RichText::new(short_session_label(&label))
                                .font(FontId::monospace(RETRO_FONT_PX))
                                .color(TEXT_PRIMARY),
                        );
                    }
                    if let Some(idx) = switch_to {
                        self.select_session_by_idx(idx);
                    }

                    // 3. Telemetry strip (only when connected)
                    if matches!(self.status, ConnectionStatus::Connected(_)) {
                        ui.label(
                            RichText::new(format!("| {}x{}", self.src_w, self.src_h))
                                .font(FontId::monospace(RETRO_FONT_PX))
                                .color(TEXT_MUTED),
                        );
                        let is_gles = self.renderer.eq_ignore_ascii_case("gles");
                        let (ren_lbl, ren_col) = if is_gles {
                            ("GLES", ACCENT_SKY)
                        } else {
                            ("PIXMAN", ACCENT_AMBER)
                        };
                        ui.label(
                            RichText::new(ren_lbl)
                                .font(FontId::monospace(RETRO_FONT_PX))
                                .color(ren_col),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "| {:>4.1}fps | W:{} | ({},{})",
                                    fps, self.windows, self.pointer[0], self.pointer[1]
                                ))
                                .font(FontId::monospace(RETRO_FONT_PX))
                                .color(TEXT_BODY),
                            )
                            .truncate(),
                        );
                    }

                    // 4. Right-aligned quick-toggle pills (exact retro layout)
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        if let Some(idx) = active_idx {
                            let stop_resp =
                                toggle_pill(ui, "STOP", true, ACCENT_RED, chrome_interactive);
                            if chrome_interactive
                                && stop_resp
                                    .on_hover_text(
                                        "Stop active UnBox session (closes sandbox & apps)",
                                    )
                                    .clicked()
                            {
                                self.stop_session_by_idx(idx);
                            }
                        }

                        let sessions_lbl = format!("SESSIONS({})", self.sessions.len());
                        let sess_resp = toggle_pill(
                            ui,
                            &sessions_lbl,
                            self.show_picker,
                            ACCENT_SKY,
                            chrome_interactive,
                        );
                        if chrome_interactive
                            && sess_resp.on_hover_text("Open session picker [l]").clicked()
                        {
                            self.show_picker = !self.show_picker;
                            if let Some(idx) = active_idx {
                                self.picker_cursor = idx;
                            }
                        }

                        let trails_resp = toggle_pill(
                            ui,
                            "TRAILS",
                            self.trails_enabled,
                            ACCENT_CYAN,
                            chrome_interactive,
                        );
                        if chrome_interactive
                            && trails_resp
                                .on_hover_text("Toggle cursor comet trails & click ripples [c]")
                                .clicked()
                        {
                            self.trails_enabled = !self.trails_enabled;
                        }

                        let follow_lbl = if self.follow_enabled {
                            format!("SKY {:.1}x", self.camera.current_zoom())
                        } else {
                            "FOLLOW".to_string()
                        };
                        let follow_resp = toggle_pill(
                            ui,
                            &follow_lbl,
                            self.follow_enabled,
                            ACCENT_VIOLET,
                            chrome_interactive,
                        );
                        if chrome_interactive
                            && follow_resp
                                .on_hover_text("Toggle Skydive spring follow-cam [f]")
                                .clicked()
                        {
                            self.toggle_follow(now);
                        }

                        if matches!(self.status, ConnectionStatus::Connected(_)) {
                            let is_locked = self.is_pointer_locked_control();
                            let (ctrl_lbl, ctrl_accent) = if is_locked {
                                ("LOCKED [F9]", ACCENT_CYAN)
                            } else if self.control_enabled {
                                ("EXIT CONTROL [F9]", ACCENT_AMBER)
                            } else {
                                ("CONTROL [F9]", ACCENT_AMBER)
                            };
                            let ctrl_resp = toggle_pill(
                                ui,
                                ctrl_lbl,
                                self.control_enabled,
                                ctrl_accent,
                                chrome_interactive,
                            );
                            if chrome_interactive
                                && ctrl_resp
                                    .on_hover_text(if self.control_enabled {
                                        "Release interactive control and resume agent [F9 / Ctrl+Alt+G]"
                                    } else {
                                        "Take interactive control (pauses agent mutations until released) [F9 / Ctrl+Alt+G]"
                                    })
                                    .clicked()
                            {
                                if self.control_enabled {
                                    self.disable_control();
                                } else {
                                    self.enable_control(&ctx, now);
                                }
                            }
                        }
                    });
                });
            });

        // Crisp 1px terminal bottom divider across the full width.
        let r = resp.response.rect;
        ui.painter().line_segment(
            [pos2(r.min.x, r.max.y - 0.5), pos2(r.max.x, r.max.y - 0.5)],
            Stroke::new(1.0, BORDER_SUBTLE),
        );
    }

    fn render_control_bar(&mut self, ui: &mut Ui) {
        if !self.control_enabled {
            return;
        }
        let is_locked = self.is_pointer_locked_control();
        let accent = if is_locked { ACCENT_CYAN } else { ACCENT_AMBER };
        let frame = Frame::NONE
            .fill(BG_MODAL)
            .inner_margin(Margin::symmetric(12, 4));
        let mut release_clicked = false;
        let resp = egui::Panel::top("unbox_control_bar")
            .exact_size(30.0)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let badge = if is_locked {
                        "MOUSE LOCKED (AGENT PAUSED)"
                    } else {
                        "CONTROL ACTIVE (AGENT PAUSED)"
                    };
                    ui.label(
                        RichText::new(badge)
                            .font(FontId::monospace(RETRO_FONT_PX))
                            .color(accent),
                    );
                    let hint = if is_locked {
                        "Press [F9] or [Ctrl+Alt+G] to release control (or Alt+Tab)"
                    } else {
                        "Press [F9] or [Ctrl+Alt+G] to release control"
                    };
                    if !is_locked {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if toggle_pill(ui, "RELEASE [F9]", true, ACCENT_AMBER, true)
                                .on_hover_text("Exit interactive control and hand back to agent")
                                .clicked()
                            {
                                release_clicked = true;
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(hint)
                                            .font(FontId::monospace(RETRO_FONT_PX))
                                            .color(TEXT_BODY),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(hint)
                                    .font(FontId::monospace(RETRO_FONT_PX))
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        );
                    }
                });
            });
        let r = resp.response.rect;
        ui.painter().line_segment(
            [pos2(r.min.x, r.max.y - 0.5), pos2(r.max.x, r.max.y - 0.5)],
            Stroke::new(1.0, accent),
        );
        if release_clicked {
            self.disable_control();
        }
    }

    fn render_locked_pointer_shield(&self, ctx: &egui::Context) {
        if !self.is_pointer_locked_control() {
            return;
        }
        // While pointer lock is active, the host OS keeps the hidden logical
        // cursor frozen wherever it was when lock started (often over the top
        // bar's CONTROL button). Capturing pointer events on a foreground
        // shield prevents clicks from accidentally toggling viewer buttons.
        let full_rect = ctx.content_rect();
        egui::Area::new(Id::unique("unbox_locked_pointer_shield"))
            .order(egui::Order::Foreground)
            .fixed_pos(full_rect.min)
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                let _ = ui.allocate_exact_size(full_rect.size(), Sense::click_and_drag());
            });
    }

    fn render_bottom_panels(&mut self, ui: &mut Ui) {
        if !self.hud_enabled {
            return;
        }
        let chrome_interactive = !self.is_pointer_locked_control();

        // Compact retro hotkey footer bar pinned at the very bottom.
        let footer_frame = Frame::NONE
            .fill(BG_FOOTER)
            .inner_margin(Margin::symmetric(14, 5));
        let footer_resp = egui::Panel::bottom("unbox_footer_bar")
            .exact_size(28.0)
            .frame(footer_frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let (legend, legend_col) = if self.is_pointer_locked_control() {
                        (
                            "MOUSE LOCKED (agent paused)   |   [F9] or [Ctrl+Alt+G] release control   |   All mouse & keyboard input goes to sandbox".to_string(),
                            ACCENT_CYAN,
                        )
                    } else if self.control_enabled {
                        (
                            "CONTROL ACTIVE (agent paused)   |   [F9] or [Ctrl+Alt+G] release control   |   Or click [RELEASE] above".to_string(),
                            ACCENT_AMBER,
                        )
                    } else {
                        let f_state = if self.follow_enabled { "ON" } else { "OFF" };
                        let c_state = if self.trails_enabled { "ON" } else { "OFF" };
                        let p_state = if self.paused { "resume" } else { "pause" };
                        (
                            format!(
                                "[F9 / Ctrl+Alt+G] control   [f] follow:{f_state}   [c] trails:{c_state}   [o] hud   [p] {p_state}   [Tab/1-9] session ({})   [l] picker   [q/Esc] quit",
                                self.sessions.len()
                            ),
                            TEXT_MUTED,
                        )
                    };
                    if !self.ticker.is_empty() && chrome_interactive {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let clear_resp = ui.add(
                                egui::Label::new(
                                    RichText::new("[clear]")
                                        .font(FontId::monospace(RETRO_FONT_PX))
                                        .color(TEXT_DIM),
                                )
                                .sense(Sense::click()),
                            );
                            if clear_resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if clear_resp.clicked() {
                                self.ticker.clear();
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&legend)
                                            .font(FontId::monospace(RETRO_FONT_PX))
                                            .color(legend_col),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&legend)
                                    .font(FontId::monospace(RETRO_FONT_PX))
                                    .color(legend_col),
                            )
                            .truncate(),
                        );
                    }
                });
            });
        let fr = footer_resp.response.rect;
        ui.painter().line_segment(
            [
                pos2(fr.min.x, fr.min.y + 0.5),
                pos2(fr.max.x, fr.min.y + 0.5),
            ],
            Stroke::new(1.0, BORDER_SUBTLE),
        );

        // Pure sleek resizable & scrollable retro TUI action ticker (no GUI header bloat).
        let ticker_frame = Frame::NONE
            .fill(BG_TICKER)
            .inner_margin(Margin::symmetric(14, 6));
        egui::Panel::bottom("unbox_action_ticker")
            .resizable(chrome_interactive)
            .default_size(76.0)
            .min_size(34.0)
            .max_size(420.0)
            .frame(ticker_frame)
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("action_ticker_scroll")
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        if self.ticker.is_empty() {
                            ui.label(
                                RichText::new("waiting for agent actions...")
                                    .font(FontId::monospace(RETRO_FONT_PX))
                                    .color(TEXT_FAINT),
                            );
                        } else {
                            for entry in self.ticker.entries() {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 12.0;
                                    ui.label(
                                        RichText::new(&entry.elapsed_label)
                                            .font(FontId::monospace(RETRO_FONT_PX))
                                            .color(TEXT_DIM),
                                    );
                                    ui.label(
                                        RichText::new(format!("{:<6}", entry.badge))
                                            .font(FontId::monospace(RETRO_FONT_PX))
                                            .color(Color32::from_rgb(
                                                entry.color[0],
                                                entry.color[1],
                                                entry.color[2],
                                            )),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&entry.detail)
                                                .font(FontId::monospace(RETRO_FONT_PX))
                                                .color(Color32::from_rgb(226, 232, 240)),
                                        )
                                        .truncate(),
                                    );
                                });
                            }
                        }
                    });
            });
    }

    fn render_viewport(&mut self, ui: &mut Ui, now: Instant) {
        let central_frame = Frame::NONE.fill(BG_CANVAS);
        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ui, |ui| {
                let avail = ui.available_rect_before_wrap();
                let painter = ui.painter_at(avail);

                match &self.status {
                    ConnectionStatus::Standby => {
                        let subline = self.last_notice.as_deref().unwrap_or(
                            "Run `unbox start` or launch an MCP agent. Press [q] to quit.",
                        );
                        paint_standby_screen(
                            &painter,
                            avail,
                            self.started_at,
                            "Waiting for an UnBox session to start...",
                            subline,
                        );
                    }
                    ConnectionStatus::Connecting(_) => {
                        let label = self
                            .active_display_name()
                            .unwrap_or_else(|| "session".into());
                        paint_standby_screen(
                            &painter,
                            avail,
                            self.started_at,
                            &format!("Connecting to {label}..."),
                            "Live stream will attach automatically as soon as the daemon responds.",
                        );
                    }
                    ConnectionStatus::Connected(_) => {
                        let viewport = if self.follow_enabled || self.camera.current_zoom() > 1.005
                        {
                            self.camera.viewport()
                        } else {
                            ViewportRect::full(self.src_w, self.src_h)
                        };

                        let fit_rect = fit_aspect_rect(avail, viewport.w, viewport.h);

                        if let Some(ref tex) = self.texture {
                            let sw = self.src_w.max(1) as f32;
                            let sh = self.src_h.max(1) as f32;
                            let uv = Rect::from_min_max(
                                pos2(
                                    (viewport.x / sw).clamp(0.0, 1.0),
                                    (viewport.y / sh).clamp(0.0, 1.0),
                                ),
                                pos2(
                                    ((viewport.x + viewport.w) / sw).clamp(0.0, 1.0),
                                    ((viewport.y + viewport.h) / sh).clamp(0.0, 1.0),
                                ),
                            );
                            painter.image(tex.id(), fit_rect, uv, Color32::WHITE);
                        } else {
                            painter.rect_filled(fit_rect, 0.0, Color32::from_rgb(20, 23, 28));
                            paint_orbital_spinner(&painter, fit_rect.center(), self.started_at);
                        }

                        self.kinetic
                            .paint(&painter, fit_rect, viewport, self.trails_enabled, now);

                        if self.control_enabled {
                            // Claim full click-and-drag ownership over the video canvas so
                            // dragging works smoothly without egui panels stealing focus.
                            let _ = ui.allocate_rect(fit_rect, Sense::click_and_drag());
                            let border_col = if self.is_pointer_locked_control() {
                                ACCENT_CYAN
                            } else {
                                ACCENT_AMBER
                            };
                            painter.rect_stroke(
                                fit_rect,
                                0.0,
                                Stroke::new(2.0, border_col),
                                StrokeKind::Inside,
                            );
                            if !self.control_skip_pointer_frame {
                                self.forward_pointer_control(ui, fit_rect, viewport);
                            }
                        }
                    }
                }
            });
    }

    fn render_human_banner(&mut self, ui: &mut Ui, now: Instant) {
        let Some((reason, _)) = self.human_request.clone() else {
            return;
        };
        let ctx = ui.ctx().clone();
        let chrome_interactive = !self.is_pointer_locked_control();
        let frame = Frame::NONE
            .fill(BG_MODAL)
            .inner_margin(Margin::symmetric(12, 6));
        let mut take_control = false;
        let mut action: Option<HumanControlAction> = None;
        let resp = egui::Panel::top("unbox_human_banner")
            .exact_size(36.0)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new("HUMAN NEEDED:")
                            .font(FontId::monospace(RETRO_FONT_PX))
                            .color(ACCENT_AMBER),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let cancel_resp =
                            toggle_pill(ui, "CANCEL", true, ACCENT_RED, chrome_interactive);
                        if chrome_interactive
                            && cancel_resp
                                .on_hover_text("Cancel human request and notify agent")
                                .clicked()
                        {
                            action = Some(HumanControlAction::Cancel);
                        }
                        let resume_resp =
                            toggle_pill(ui, "RESUME AGENT", true, ACCENT_CYAN, chrome_interactive);
                        if chrome_interactive
                            && resume_resp
                                .on_hover_text("Finish human intervention and resume agent")
                                .clicked()
                        {
                            action = Some(HumanControlAction::Resume);
                        }
                        if !self.control_enabled {
                            let take_resp = toggle_pill(
                                ui,
                                "TAKE CONTROL",
                                true,
                                ACCENT_AMBER,
                                chrome_interactive,
                            );
                            if chrome_interactive
                                && take_resp
                                    .on_hover_text(
                                        "Enable interactive mouse/keyboard input [F9 / Ctrl+Alt+G]",
                                    )
                                    .clicked()
                            {
                                take_control = true;
                            }
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&reason)
                                        .font(FontId::monospace(RETRO_FONT_PX))
                                        .color(TEXT_PRIMARY),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            });
        let r = resp.response.rect;
        ui.painter().line_segment(
            [pos2(r.min.x, r.max.y - 0.5), pos2(r.max.x, r.max.y - 0.5)],
            Stroke::new(1.0, ACCENT_AMBER),
        );
        if take_control {
            self.enable_control(&ctx, now);
        } else if let Some(act) = action {
            self.send_human_action(act);
        }
    }

    fn forward_pointer_control(&mut self, ui: &Ui, fit_rect: Rect, viewport: ViewportRect) {
        if fit_rect.width() <= 1.0 || fit_rect.height() <= 1.0 {
            return;
        }
        let is_locked = self.pointer_constraint.as_deref() == Some("locked");
        let map_pos = |pos: Pos2| -> [i32; 2] {
            let nx = ((pos.x - fit_rect.min.x) / fit_rect.width()).clamp(0.0, 1.0);
            let ny = ((pos.y - fit_rect.min.y) / fit_rect.height()).clamp(0.0, 1.0);
            let x = (viewport.x + nx * viewport.w)
                .round()
                .clamp(0.0, self.src_w.saturating_sub(1) as f32) as i32;
            let y = (viewport.y + ny * viewport.h)
                .round()
                .clamp(0.0, self.src_h.saturating_sub(1) as f32) as i32;
            [x, y]
        };

        enum PtrEv {
            Moved(Pos2),
            RawDelta(egui::Vec2),
            Button {
                pos: Pos2,
                code: u32,
                pressed: bool,
            },
            Wheel {
                unit: egui::MouseWheelUnit,
                delta: egui::Vec2,
            },
        }

        let (events, pointer_pos): (Vec<PtrEv>, Option<Pos2>) = ui.ctx().input(|i| {
            let mut out = Vec::with_capacity(i.events.len());
            for ev in &i.events {
                match ev {
                    egui::Event::PointerMoved(pos) => out.push(PtrEv::Moved(*pos)),
                    egui::Event::MouseMoved(delta) => out.push(PtrEv::RawDelta(*delta)),
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        ..
                    } => {
                        let code = match button {
                            egui::PointerButton::Primary => 1u32,
                            egui::PointerButton::Middle => 2u32,
                            egui::PointerButton::Secondary => 3u32,
                            egui::PointerButton::Extra1 => 4u32,
                            egui::PointerButton::Extra2 => 5u32,
                        };
                        out.push(PtrEv::Button {
                            pos: *pos,
                            code,
                            pressed: *pressed,
                        });
                    }
                    egui::Event::MouseWheel { unit, delta, .. } => out.push(PtrEv::Wheel {
                        unit: *unit,
                        delta: *delta,
                    }),
                    _ => {}
                }
            }
            (
                out,
                i.pointer.hover_pos().or_else(|| i.pointer.latest_pos()),
            )
        });

        let mut raw_delta = egui::Vec2::ZERO;
        let has_raw_delta = events.iter().any(|ev| matches!(ev, PtrEv::RawDelta(_)));
        let allow_wheel = is_locked || pointer_pos.is_some_and(|p| fit_rect.contains(p));

        for ev in events {
            match ev {
                PtrEv::RawDelta(d) => {
                    if is_locked {
                        raw_delta += d;
                    }
                }
                PtrEv::Moved(pos) => {
                    if is_locked {
                        // Fallback if the host compositor denied CursorGrab::Locked
                        // and only emits logical PointerMoved deltas.
                        if !has_raw_delta {
                            if let Some(prev) = self.last_locked_hover_pos {
                                let dx = (pos.x - prev.x) as f64;
                                let dy = (pos.y - prev.y) as f64;
                                if dx.abs() > 0.01 || dy.abs() > 0.01 {
                                    let _ = self.cmd_tx.send(WorkerCmd::SendInput(
                                        WatchInput::PointerRelative { dx, dy },
                                    ));
                                }
                            }
                            self.last_locked_hover_pos = Some(pos);
                        }
                    } else if fit_rect.contains(pos) || self.control_buttons_down != 0 {
                        // While dragging (any button held), keep forwarding edge-clamped
                        // positions even if the cursor reaches or leaves the canvas border.
                        let xy = map_pos(pos);
                        if self.last_control_xy != Some(xy) {
                            self.last_control_xy = Some(xy);
                            let _ =
                                self.cmd_tx
                                    .send(WorkerCmd::SendInput(WatchInput::PointerMove {
                                        x: xy[0],
                                        y: xy[1],
                                    }));
                        }
                    }
                }
                PtrEv::Button { pos, code, pressed } => {
                    let bit = 1u8 << code.saturating_sub(1).min(7);
                    if !is_locked {
                        if pressed && !fit_rect.contains(pos) {
                            continue;
                        }
                        if !pressed
                            && (self.control_buttons_down & bit) == 0
                            && !fit_rect.contains(pos)
                        {
                            continue;
                        }
                        if fit_rect.contains(pos) || self.control_buttons_down != 0 {
                            let xy = map_pos(pos);
                            if self.last_control_xy != Some(xy) {
                                self.last_control_xy = Some(xy);
                                let _ = self.cmd_tx.send(WorkerCmd::SendInput(
                                    WatchInput::PointerMove { x: xy[0], y: xy[1] },
                                ));
                            }
                        }
                    }
                    if pressed {
                        self.control_buttons_down |= bit;
                    } else {
                        self.control_buttons_down &= !bit;
                    }
                    let _ = self
                        .cmd_tx
                        .send(WorkerCmd::SendInput(WatchInput::PointerButton {
                            button: code,
                            pressed,
                        }));
                }
                PtrEv::Wheel { unit, delta } => {
                    if allow_wheel {
                        let (sx, sy) = scroll_event_to_steps(unit, delta);
                        self.scroll_accum_x += sx;
                        self.scroll_accum_y += sy;
                    }
                }
            }
        }

        if is_locked && (raw_delta.x.abs() > 0.01 || raw_delta.y.abs() > 0.01) {
            let _ = self
                .cmd_tx
                .send(WorkerCmd::SendInput(WatchInput::PointerRelative {
                    dx: raw_delta.x as f64,
                    dy: raw_delta.y as f64,
                }));
        }

        let sdx = self.scroll_accum_x.trunc() as i32;
        let sdy = self.scroll_accum_y.trunc() as i32;
        if sdx != 0 || sdy != 0 {
            self.scroll_accum_x -= sdx as f32;
            self.scroll_accum_y -= sdy as f32;
            let _ = self
                .cmd_tx
                .send(WorkerCmd::SendInput(WatchInput::PointerScroll {
                    dx: sdx.clamp(-10, 10),
                    dy: sdy.clamp(-10, 10),
                }));
        }
    }

    fn render_session_picker(&mut self, ctx: &egui::Context) {
        if !self.show_picker {
            return;
        }

        let active_idx = self.active_session_idx();
        let mut chosen_idx: Option<usize> = None;
        let mut stop_idx: Option<usize> = None;
        let mut close_requested = false;

        let avail_w = ctx.content_rect().width();
        let max_modal_w = (avail_w - 40.0).max(120.0);
        let modal_w = (avail_w - 80.0).clamp(480.0, 960.0).min(max_modal_w);
        let modal_frame = Frame::NONE
            .fill(BG_MODAL)
            .corner_radius(RETRO_RADIUS)
            .stroke(Stroke::new(1.0, ACCENT_SKY))
            .inner_margin(Margin::same(14));

        let response = Modal::new(Id::unique("unbox_session_picker"))
            .backdrop_color(Color32::from_rgba_unmultiplied(4, 7, 12, 185))
            .frame(modal_frame)
            .show(ctx, |ui| {
                ui.set_width(modal_w);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Active UnBox Sessions ({})", self.sessions.len()))
                            .font(FontId::monospace(RETRO_FONT_PX))
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_pill(ui, "X", false, ACCENT_SKY, true).clicked() {
                            close_requested = true;
                        }
                    });
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);

                if self.sessions.is_empty() {
                    ui.label(
                        RichText::new("No active UnBox sessions found.")
                            .font(FontId::monospace(RETRO_FONT_PX))
                            .color(TEXT_MUTED),
                    );
                } else {
                    ScrollArea::vertical()
                        .max_height(360.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (i, reg) in self.sessions.iter().enumerate() {
                                let is_sel = i == self.picker_cursor;
                                let is_act = active_idx == Some(i);
                                let gpu = if reg.state.policy.gpu { "GPU" } else { "CPU" };
                                let prefix = format!(
                                    "[{}] {}  {}  {}  pid:{}  ",
                                    i + 1,
                                    short_session_label(reg.state.display_name()),
                                    reg.state.resolution,
                                    gpu,
                                    reg.state.daemon_pid,
                                );
                                let full_base = reg.state.paths.base.display().to_string();

                                let desired = vec2(ui.available_width(), 28.0);
                                let mut row_stopped = false;
                                let (rect, resp) = ui
                                    .horizontal(|ui| {
                                        let stop_galley = ui.painter().layout_no_wrap(
                                            "STOP".to_string(),
                                            FontId::monospace(RETRO_FONT_PX),
                                            ACCENT_RED,
                                        );
                                        let stop_w = stop_galley.size().x + 16.0;
                                        let spacing = ui.spacing().item_spacing.x;
                                        let row_w = (desired.x - stop_w - spacing).max(60.0);
                                        let (rect, resp) = ui.allocate_exact_size(
                                            vec2(row_w, desired.y),
                                            Sense::click(),
                                        );
                                        if toggle_pill(ui, "STOP", true, ACCENT_RED, true)
                                            .on_hover_text(format!(
                                                "Stop session {}",
                                                reg.state.display_name()
                                            ))
                                            .clicked()
                                        {
                                            row_stopped = true;
                                        }
                                        (rect, resp)
                                    })
                                    .inner;
                                if row_stopped {
                                    stop_idx = Some(i);
                                }
                                let row_painter = ui.painter().with_clip_rect(rect);
                                let bg = if is_sel {
                                    BG_ROW_SELECTED
                                } else if resp.hovered() {
                                    BG_ROW_HOVER
                                } else {
                                    Color32::TRANSPARENT
                                };
                                if bg != Color32::TRANSPARENT {
                                    row_painter.rect_filled(rect, RETRO_RADIUS, bg);
                                }
                                if is_act {
                                    row_painter.circle_filled(
                                        pos2(rect.min.x + 12.0, rect.center().y),
                                        4.0,
                                        ACCENT_CYAN,
                                    );
                                }
                                let fg = if is_sel || resp.hovered() {
                                    TEXT_PRIMARY
                                } else {
                                    TEXT_BODY
                                };
                                let text_left = rect.min.x + 24.0;
                                let avail_px = (rect.max.x - text_left - 10.0).max(0.0);
                                let max_chars = (avail_px / 12.0).floor() as usize;
                                let prefix_chars = prefix.chars().count();
                                let line = if prefix_chars + full_base.chars().count() <= max_chars
                                {
                                    format!("{prefix}{full_base}")
                                } else if max_chars > prefix_chars + 6 {
                                    let path_budget = max_chars - prefix_chars;
                                    format!("{prefix}{}", truncate_middle(&full_base, path_budget))
                                } else {
                                    truncate_end(&format!("{prefix}{full_base}"), max_chars)
                                };
                                row_painter
                                    .with_clip_rect(Rect::from_min_max(
                                        pos2(text_left, rect.min.y),
                                        pos2((rect.max.x - 8.0).max(text_left), rect.max.y),
                                    ))
                                    .text(
                                        pos2(text_left, rect.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        line,
                                        FontId::monospace(RETRO_FONT_PX),
                                        fg,
                                    );
                                if resp.hovered() {
                                    self.picker_cursor = i;
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp
                                    .on_hover_text(format!(
                                        "{}\n{}\n{} ({}) pid:{}",
                                        reg.state.display_name(),
                                        full_base,
                                        reg.state.resolution,
                                        gpu,
                                        reg.state.daemon_pid
                                    ))
                                    .clicked()
                                {
                                    chosen_idx = Some(i);
                                }
                            }
                        });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "[Up/Down] select   [Click/Enter/1-9] switch   [Esc/l] close   [q] quit",
                        )
                        .font(FontId::monospace(RETRO_FONT_PX))
                        .color(TEXT_DIM),
                    )
                    .truncate(),
                );
            });

        if let Some(idx) = stop_idx {
            self.stop_session_by_idx(idx);
        } else if let Some(idx) = chosen_idx {
            self.select_session_by_idx(idx);
        } else if close_requested || response.should_close() {
            self.show_picker = false;
        }
    }
}

impl eframe::App for GuiWatchApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG_CANVAS.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        self.drain_worker_events(&ctx, now);
        self.handle_shortcuts(&ctx, now);
        self.sync_cursor_grab(&ctx);

        let animating = if matches!(self.status, ConnectionStatus::Connected(_)) {
            if !self.paused {
                self.camera.step(dt, now);
                self.kinetic.step(dt, now);
            }
            !self.paused && (self.camera.is_animating(now) || self.kinetic.is_animating())
        } else {
            false
        };

        self.sync_window_title(&ctx);

        self.render_top_bar(ui, now);
        self.render_control_bar(ui);
        self.render_human_banner(ui, now);
        self.render_bottom_panels(ui);
        self.render_viewport(ui, now);
        self.render_session_picker(&ctx);
        self.render_locked_pointer_shield(&ctx);

        // Sync cursor grab and title again in case top bar or banner toggled CONTROL this frame.
        self.sync_cursor_grab(&ctx);
        self.sync_window_title(&ctx);
        self.control_skip_pointer_frame = false;

        // Clean repaint pacing without spinning CPU when idle.
        if animating || self.control_enabled {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if !matches!(self.status, ConnectionStatus::Connected(_)) || self.texture.is_none() {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else if !self.paused {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self) {
        self.shutdown_worker();
    }
}

impl GuiWatchApp {
    fn shutdown_worker(&mut self) {
        self.mailbox.close();
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        if let Some(handle) = self.worker.take()
            && self.worker_done.wait_timeout(Duration::from_millis(250))
        {
            let _ = handle.join();
        }
    }
}

impl Drop for GuiWatchApp {
    fn drop(&mut self) {
        self.shutdown_worker();
    }
}

fn scroll_event_to_steps(unit: egui::MouseWheelUnit, delta: egui::Vec2) -> (f32, f32) {
    let scale = match unit {
        egui::MouseWheelUnit::Line => 1.0,
        egui::MouseWheelUnit::Page => 3.0,
        egui::MouseWheelUnit::Point => 1.0 / 20.0,
    };
    (delta.x * scale, -delta.y * scale)
}

fn modifiers_tuple(m: egui::Modifiers) -> (bool, bool, bool, bool) {
    (m.shift, m.ctrl, m.alt, m.mac_cmd || (m.command && !m.ctrl))
}

fn is_control_toggle_event(ev: &egui::Event, current_mods: egui::Modifiers) -> bool {
    match ev {
        egui::Event::Key {
            key,
            pressed: true,
            repeat: false,
            modifiers,
            ..
        } => {
            *key == Key::F9
                || (*key == Key::G
                    && ((modifiers.ctrl && modifiers.alt)
                        || (current_mods.ctrl && current_mods.alt)))
        }
        _ => false,
    }
}

fn egui_key_to_xkb(key: Key) -> Option<String> {
    let name = match key {
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::ArrowUp => "Up",
        Key::Escape => "Escape",
        Key::Tab => "Tab",
        Key::Backspace => "BackSpace",
        Key::Enter => "Return",
        Key::Space => "space",
        Key::Insert => "Insert",
        Key::Delete => "Delete",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "Page_Up",
        Key::PageDown => "Page_Down",
        Key::Colon => "colon",
        Key::Comma => "comma",
        Key::Backslash => "backslash",
        Key::Slash => "slash",
        Key::Pipe => "bar",
        Key::Questionmark => "question",
        Key::Exclamationmark => "exclam",
        Key::OpenBracket => "bracketleft",
        Key::CloseBracket => "bracketright",
        Key::OpenCurlyBracket => "braceleft",
        Key::CloseCurlyBracket => "braceright",
        Key::Backtick => "grave",
        Key::Minus => "minus",
        Key::Period => "period",
        Key::Plus => "plus",
        Key::Equals => "equal",
        Key::Semicolon => "semicolon",
        Key::Quote => "apostrophe",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::A => "a",
        Key::B => "b",
        Key::C => "c",
        Key::D => "d",
        Key::E => "e",
        Key::F => "f",
        Key::G => "g",
        Key::H => "h",
        Key::I => "i",
        Key::J => "j",
        Key::K => "k",
        Key::L => "l",
        Key::M => "m",
        Key::N => "n",
        Key::O => "o",
        Key::P => "p",
        Key::Q => "q",
        Key::R => "r",
        Key::S => "s",
        Key::T => "t",
        Key::U => "u",
        Key::V => "v",
        Key::W => "w",
        Key::X => "x",
        Key::Y => "y",
        Key::Z => "z",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        _ => return None,
    };
    Some(name.to_string())
}

fn apply_unbox_theme(ctx: &egui::Context) {
    // Install our synthesized 5x7 crisp retro pixel bitmap TTF as the primary
    // font for both Monospace and Proportional (falling back to Hack for
    // extended Unicode symbols).
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "unbox_retro".into(),
        Arc::new(FontData::from_owned(font::build_retro_ttf())),
    );
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "unbox_retro".into());
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "unbox_retro".into());
    ctx.set_fonts(fonts);

    let mut style = (*ctx.global_style()).clone();
    style.override_font_id = Some(FontId::monospace(RETRO_FONT_PX));
    style.spacing.scroll = egui::style::ScrollStyle::thin();

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_MODAL;
    visuals.extreme_bg_color = BG_TICKER;
    visuals.faint_bg_color = BG_PILL;
    visuals.window_stroke = Stroke::new(1.0, BORDER_CARD);
    visuals.window_corner_radius = RETRO_RADIUS;
    visuals.menu_corner_radius = RETRO_RADIUS;
    visuals.window_shadow = Shadow::NONE;
    visuals.popup_shadow = Shadow::NONE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_BODY);
    visuals.widgets.noninteractive.corner_radius = RETRO_RADIUS;
    visuals.widgets.inactive.bg_fill = BG_PILL;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_BODY);
    visuals.widgets.inactive.corner_radius = RETRO_RADIUS;
    visuals.widgets.hovered.bg_fill = BG_PILL_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_SKY);
    visuals.widgets.hovered.corner_radius = RETRO_RADIUS;
    visuals.widgets.active.bg_fill = BG_PILL_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.active.corner_radius = RETRO_RADIUS;
    visuals.selection.bg_fill = BG_ROW_SELECTED;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_SKY);
    style.visuals = visuals;

    ctx.set_global_style(style);
}

fn status_pill(
    ui: &mut Ui,
    label: &str,
    accent: Color32,
    bright_dot: bool,
    interactive: bool,
) -> egui::Response {
    let font = FontId::monospace(RETRO_FONT_PX);
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, accent);
    let pad_x = 8.0;
    let dot_space = 14.0;
    let desired = vec2(galley.size().x + pad_x * 2.0 + dot_space, 26.0);
    let sense = if interactive {
        Sense::click()
    } else {
        Sense::empty()
    };
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    let hovered = interactive && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if hovered {
        BG_PILL_HOVER
    } else {
        BG_STATUS_PILL
    };
    ui.painter().rect_filled(rect, RETRO_RADIUS, bg);
    let dot_alpha = if bright_dot { 255 } else { 90 };
    ui.painter().circle_filled(
        pos2(rect.min.x + 11.0, rect.center().y),
        4.0,
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), dot_alpha),
    );
    ui.painter().galley(
        pos2(rect.min.x + 21.0, rect.center().y - galley.size().y * 0.5),
        galley,
        accent,
    );
    resp
}

fn toggle_pill(
    ui: &mut Ui,
    label: &str,
    active: bool,
    accent: Color32,
    interactive: bool,
) -> egui::Response {
    let font = FontId::monospace(RETRO_FONT_PX);
    let galley_measure = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), TEXT_DIM);
    let desired = vec2(galley_measure.size().x + 16.0, 26.0);
    let sense = if interactive {
        Sense::click()
    } else {
        Sense::empty()
    };
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    let hovered = interactive && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if active {
        BG_PILL_ACTIVE
    } else if hovered {
        BG_PILL_HOVER
    } else {
        BG_PILL
    };
    ui.painter().rect_filled(rect, RETRO_RADIUS, bg);
    if hovered {
        ui.painter().rect_stroke(
            rect,
            RETRO_RADIUS,
            Stroke::new(1.0, BORDER_CARD),
            StrokeKind::Inside,
        );
    }
    if active {
        let bar = Rect::from_min_max(
            pos2(rect.min.x + 4.0, rect.max.y - 2.0),
            pos2(rect.max.x - 4.0, rect.max.y),
        );
        ui.painter().rect_filled(bar, 0.0, accent);
    }
    let text_col = if active {
        accent
    } else if hovered {
        TEXT_BODY
    } else {
        TEXT_DIM
    };
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font,
        text_col,
    );
    resp
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 4 {
        return truncate_end(s, max_chars);
    }
    let keep = max_chars - 3;
    let head_len = keep / 3;
    let tail_len = keep - head_len;
    let head: String = s.chars().take(head_len).collect();
    let tail: String = s.chars().skip(count - tail_len).collect();
    format!("{head}...{tail}")
}

fn truncate_end(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn fit_aspect_rect(avail: Rect, src_w: f32, src_h: f32) -> Rect {
    let avail_w = avail.width().max(1.0);
    let avail_h = avail.height().max(1.0);
    let aspect = (src_w / src_h.max(1.0)).clamp(0.25, 4.0);
    let (fit_w, fit_h) = if avail_w / avail_h > aspect {
        ((avail_h * aspect).clamp(1.0, avail_w), avail_h)
    } else {
        (avail_w, (avail_w / aspect).clamp(1.0, avail_h))
    };
    Rect::from_center_size(avail.center(), vec2(fit_w, fit_h))
}

fn paint_orbital_spinner(painter: &egui::Painter, center: Pos2, started_at: Instant) {
    let phase = started_at.elapsed().as_secs_f32() * 3.6;
    for i in 0..10 {
        let angle = phase - i as f32 * 0.42;
        let pt = pos2(center.x + angle.cos() * 26.0, center.y + angle.sin() * 26.0);
        let life = 1.0 - i as f32 / 10.0;
        let alpha = (life * life * 240.0) as u8;
        let r = 2.0 + life * 3.0;
        painter.circle_filled(
            pt,
            r,
            Color32::from_rgba_unmultiplied(
                ACCENT_CYAN.r(),
                ACCENT_CYAN.g(),
                ACCENT_CYAN.b(),
                alpha,
            ),
        );
    }
}

fn paint_standby_screen(
    painter: &egui::Painter,
    avail: Rect,
    started_at: Instant,
    headline: &str,
    subline: &str,
) {
    painter.rect_filled(avail, 0.0, BG_STANDBY);
    let spinner_center = pos2(avail.center().x, avail.min.y + avail.height() * 0.44);
    paint_orbital_spinner(painter, spinner_center, started_at);
    painter.text(
        pos2(spinner_center.x, spinner_center.y + 52.0),
        egui::Align2::CENTER_CENTER,
        headline,
        FontId::monospace(RETRO_FONT_PX),
        ACCENT_CYAN,
    );
    painter.text(
        pos2(spinner_center.x, spinner_center.y + 80.0),
        egui::Align2::CENTER_CENTER,
        subline,
        FontId::monospace(RETRO_FONT_PX),
        TEXT_MUTED,
    );
}

pub fn has_desktop_display() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

pub fn run_gui_watch(opts: WatchOptions) -> Result<()> {
    let native_options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("UnBox Live")
            .with_app_id("unbox-watch")
            .with_inner_size([1280.0, 860.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };

    eframe::run_native(
        "UnBox Live",
        native_options,
        Box::new(move |cc| Ok(Box::new(GuiWatchApp::new(cc, opts)))),
    )
    .map_err(|err| anyhow!("live preview GUI failed: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(buf: Vec<u8>, tag: u8) -> FramePayload {
        let mut rgba = buf;
        rgba.resize(1280 * 720 * 4, 0);
        rgba[0] = tag;
        FramePayload {
            rgba,
            width: 1280,
            height: 720,
            src_width: 1280,
            src_height: 720,
            pointer: [10, 20],
            windows: 1,
            renderer: "gles".into(),
            changed_box: None,
            pointer_constraint: None,
        }
    }

    #[test]
    fn watch_mailbox_overwrites_frames_reuses_buffers_and_coalesces_repaints() {
        let t0 = Instant::now();
        let mailbox = WatchMailbox::new(t0);
        let mut scratch = Vec::new();
        let mut seen_ptrs = std::collections::HashSet::new();

        // Simulate 300 stalled 1280x720 RGBA frames (~1.05 GiB if unbounded)
        // arriving while the UI thread is not draining.
        for i in 0u32..300 {
            if scratch.capacity() == 0 {
                scratch = mailbox.take_spare_rgba();
            }
            let frame = make_frame(std::mem::take(&mut scratch), (i & 0xFF) as u8);
            seen_ptrs.insert(frame.rgba.as_ptr() as usize);
            let (recycled, should_repaint) = mailbox.push_frame(frame).unwrap();
            assert_eq!(should_repaint, i == 0, "repaint must coalesce while unread");
            scratch = recycled;
        }

        // At most 2 backing allocations ever exist (active slot + worker scratch).
        assert!(
            seen_ptrs.len() <= 2,
            "expected at most 2 reused frame buffers, saw {}",
            seen_ptrs.len()
        );

        let batch = mailbox.drain(t0 + Duration::from_millis(50), false);
        let frame = batch.frame.expect("latest frame present");
        assert_eq!(frame.rgba[0], (299 & 0xFF) as u8);

        // Recycling after UI upload lets the next push reuse the buffer and re-arms repaint.
        let recycled_ptr = frame.rgba.as_ptr() as usize;
        mailbox.recycle_rgba(frame.rgba);
        let mut next_scratch = mailbox.take_spare_rgba();
        assert_eq!(next_scratch.as_ptr() as usize, recycled_ptr);
        let (_, should_repaint) = mailbox
            .push_frame(make_frame(std::mem::take(&mut next_scratch), 42))
            .unwrap();
        assert!(should_repaint, "drain must re-arm repaint notifications");
    }

    #[test]
    fn watch_mailbox_caps_events_and_clears_stale_frame_on_disconnect() {
        let t0 = Instant::now();
        let mailbox = WatchMailbox::new(t0);

        assert_eq!(
            mailbox.push_event(WorkerEvent::Connected {
                session_id: "s-1".into(),
                width: 1280,
                height: 720,
                renderer: "gles".into(),
                windows: 1,
                pointer: [0, 0],
            }),
            Some(true)
        );
        let _ = mailbox.push_frame(make_frame(Vec::new(), 7)).unwrap();

        for seq in 1..=(MAX_QUEUED_EVENTS as u64 + 100) {
            let _ = mailbox.push_event(WorkerEvent::AgentEvent {
                event: AgentEvent {
                    seq,
                    ts_ms: seq * 10,
                    event: AgentEventKind::Key {
                        action: "tap".into(),
                        label: "a".into(),
                    },
                },
                pointer: [1, 2],
                windows: 1,
            });
        }

        // Lifecycle Connected event is preserved even after AgentEvent overflow.
        let batch = mailbox.drain(t0 + Duration::from_millis(20), false);
        assert_eq!(batch.events.len(), MAX_QUEUED_EVENTS);
        assert!(matches!(
            batch.events.front(),
            Some(WorkerEvent::Connected { .. })
        ));
        assert!(batch.frame.is_some());

        // Disconnect clears any pending frame from the dead session.
        let _ = mailbox.push_frame(make_frame(Vec::new(), 9)).unwrap();
        let _ = mailbox.push_event(WorkerEvent::Disconnected);
        let batch2 = mailbox.drain(t0 + Duration::from_millis(40), false);
        assert!(batch2.frame.is_none());
        assert!(matches!(
            batch2.events.back(),
            Some(WorkerEvent::Disconnected)
        ));
    }

    #[test]
    fn watch_mailbox_tracks_ui_stall_and_occlusion_state() {
        let t0 = Instant::now();
        let mailbox = WatchMailbox::new(t0);
        assert!(!mailbox.is_ui_stalled(t0 + Duration::from_millis(100)));
        assert!(mailbox.is_ui_stalled(t0 + UI_STALL_PAUSE_AFTER));

        let t1 = t0 + Duration::from_secs(2);
        let _ = mailbox.drain(t1, false);
        assert!(!mailbox.is_ui_stalled(t1 + Duration::from_millis(10)));

        let _ = mailbox.drain(t1 + Duration::from_millis(20), true);
        assert!(mailbox.is_ui_stalled(t1 + Duration::from_millis(25)));

        let _ = mailbox.drain(t1 + Duration::from_millis(30), false);
        assert!(!mailbox.is_ui_stalled(t1 + Duration::from_millis(35)));
    }

    #[test]
    fn control_toggle_accepts_f9_and_ctrl_alt_g_only() {
        let none = egui::Modifiers::NONE;
        let ctrl_alt = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        let ctrl_only = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let key_ev = |key, pressed, repeat, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        };

        assert!(is_control_toggle_event(
            &key_ev(Key::F9, true, false, none),
            none
        ));
        assert!(!is_control_toggle_event(
            &key_ev(Key::F9, false, false, none),
            none
        ));
        assert!(!is_control_toggle_event(
            &key_ev(Key::F9, true, true, none),
            none
        ));

        assert!(is_control_toggle_event(
            &key_ev(Key::G, true, false, ctrl_alt),
            none
        ));
        assert!(is_control_toggle_event(
            &key_ev(Key::G, true, false, none),
            ctrl_alt
        ));
        assert!(!is_control_toggle_event(
            &key_ev(Key::G, true, false, ctrl_only),
            ctrl_only
        ));
        assert!(!is_control_toggle_event(
            &key_ev(Key::G, true, false, none),
            none
        ));
        assert!(!is_control_toggle_event(
            &key_ev(Key::Escape, true, false, ctrl_alt),
            ctrl_alt
        ));
    }

    #[test]
    fn scroll_event_to_steps_preserves_line_notches_and_scales_points() {
        let (dx, dy) = scroll_event_to_steps(egui::MouseWheelUnit::Line, vec2(0.0, 1.0));
        assert_eq!((dx, dy), (0.0, -1.0));

        let (dx, dy) = scroll_event_to_steps(egui::MouseWheelUnit::Line, vec2(2.0, -3.0));
        assert_eq!((dx, dy), (2.0, 3.0));

        let (dx, dy) = scroll_event_to_steps(egui::MouseWheelUnit::Page, vec2(0.0, 1.0));
        assert_eq!((dx, dy), (0.0, -3.0));

        // Fractional Point deltas accumulate cleanly to a whole scroll step.
        let mut accum_y = 0.0f32;
        for _ in 0..4 {
            let (_, sy) = scroll_event_to_steps(egui::MouseWheelUnit::Point, vec2(0.0, -5.0));
            accum_y += sy;
        }
        assert_eq!(accum_y.trunc() as i32, 1);
    }

    #[test]
    fn watch_mailbox_clears_stale_events_on_connecting_switch() {
        let t0 = Instant::now();
        let mailbox = WatchMailbox::new(t0);

        let _ = mailbox.push_event(WorkerEvent::PointerConstraint(Some("locked".into())));
        let _ = mailbox.push_event(WorkerEvent::HumanRequest {
            active: true,
            reason: Some("old session".into()),
            timeout_ms: Some(1000),
        });
        let _ = mailbox.push_event(WorkerEvent::AgentEvent {
            event: AgentEvent {
                seq: 1,
                ts_ms: 10,
                event: AgentEventKind::Key {
                    action: "tap".into(),
                    label: "a".into(),
                },
            },
            pointer: [1, 2],
            windows: 1,
        });
        let _ = mailbox.push_frame(make_frame(Vec::new(), 5));

        let _ = mailbox.push_event(WorkerEvent::Connecting {
            session_id: "s-new".into(),
        });
        let batch = mailbox.drain(t0 + Duration::from_millis(10), false);
        assert!(batch.frame.is_none());
        assert_eq!(batch.events.len(), 1);
        assert!(matches!(
            batch.events.front(),
            Some(WorkerEvent::Connecting { session_id }) if session_id == "s-new"
        ));
    }

    #[test]
    fn handle_shortcuts_blocks_viewer_toggles_while_picker_open() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        let mailbox = Arc::new(WatchMailbox::new(now));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let done = Arc::new(WorkerDone::new());
        done.mark_done();

        let mut app = GuiWatchApp {
            cmd_tx: WorkerHandle {
                tx: cmd_tx,
                wake_tx: None,
            },
            mailbox,
            worker_done: done,
            worker: None,
            sessions: Vec::new(),
            status: ConnectionStatus::Connected("s-1".into()),
            src_w: 800,
            src_h: 600,
            renderer: "pixman".into(),
            windows: 1,
            pointer: [0, 0],
            texture: None,
            camera: SkydiveCamera::new(800, 600, false),
            kinetic: KineticOverlay::new(),
            ticker: ActionTicker::default(),
            frame_times: VecDeque::new(),
            follow_enabled: false,
            trails_enabled: true,
            hud_enabled: true,
            paused: false,
            control_enabled: false,
            control_skip_pointer_frame: false,
            cursor_grabbed: false,
            pointer_constraint: None,
            control_buttons_down: 0,
            last_control_xy: None,
            last_locked_hover_pos: None,
            scroll_accum_x: 0.0,
            scroll_accum_y: 0.0,
            last_notice: None,
            prev_control_mods: (false, false, false, false),
            sent_control_mods: (false, false, false, false),
            control_keys_down: HashSet::new(),
            human_request: None,
            show_picker: true,
            picker_cursor: 0,
            started_at: now,
            last_tick: now,
            last_title: String::new(),
        };

        let press = |key| egui::RawInput {
            focused: true,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };

        for k in [Key::F, Key::C, Key::O, Key::P, Key::Space] {
            let mut out = ctx.run_ui(press(k), |_| {
                app.handle_shortcuts(&ctx, now);
            });
            out.textures_delta.clear();
        }
        assert!(app.show_picker);
        assert!(
            !app.follow_enabled,
            "f must not toggle follow behind picker"
        );
        assert!(app.trails_enabled, "c must not toggle trails behind picker");
        assert!(app.hud_enabled, "o must not toggle hud behind picker");
        assert!(!app.paused, "p/Space must not toggle pause behind picker");

        let mut out = ctx.run_ui(press(Key::Escape), |_| {
            app.handle_shortcuts(&ctx, now);
        });
        out.textures_delta.clear();
        assert!(!app.show_picker, "Escape must close picker");
    }
}
