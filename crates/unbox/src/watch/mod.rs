//! Terminal live-preview engine (`unbox watch` / `unbox live`).
//!
//! Connects to any running UnBox compositor session over its host-only
//! `ctl.sock` via non-blocking `Subscribe` streaming, renders live frames with
//! Kitty / Sixel / 24-bit half-block graphics, and composites kinetic
//! "Skydive-style" cursor trails, click ripples, drag vectors, spring-damped
//! follow-cam zoom/pan, and a sleek minimal HUD at up to 60 FPS.

pub mod camera;
pub mod gui;
pub mod gui_ui;
pub mod hud;
pub mod kinetic;
pub mod render;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use base64::Engine as _;
use image::{Rgba, RgbaImage};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::stdio::{stdin, stdout};
use rustix::termios::{OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr};
use serde_json::json;
use unbox_compositor::session;
use unbox_compositor::watch::WatchClient;
use unbox_core::{AgentEventKind, RegisteredSession, WatchControl, WatchMessage};

use self::camera::{SkydiveCamera, ViewportRect};
use self::hud::{ActionTicker, HudSnapshot};
use self::kinetic::KineticOverlay;
use self::render::{GraphicsProtocol, clear_kitty, resolve_protocol, sample_viewport};

pub struct WatchOptions {
    pub extra_base: Option<PathBuf>,
    pub list: bool,
    pub json: bool,
    pub session_selector: Option<String>,
    pub fps: u32,
    pub follow: bool,
    pub renderer: GraphicsProtocol,
    pub tui: bool,
    pub hud: bool,
    pub trails: bool,
    pub picker: bool,
}

/// Print all discovered live UnBox sessions across the host.
pub fn list_sessions(extra_base: Option<&Path>, as_json: bool) -> Result<()> {
    let extra: Vec<PathBuf> = extra_base
        .map(|p| vec![p.to_path_buf()])
        .unwrap_or_default();
    let sessions = session::discover_sessions(&extra);

    if as_json {
        let items: Vec<_> = sessions
            .iter()
            .enumerate()
            .map(|(idx, reg)| {
                json!({
                    "index": idx + 1,
                    "session_id": reg.state.session_id,
                    "name": reg.state.name,
                    "daemon_pid": reg.state.daemon_pid,
                    "resolution": reg.state.resolution.to_string(),
                    "width": reg.state.resolution.width,
                    "height": reg.state.resolution.height,
                    "gpu": reg.state.policy.gpu,
                    "net": reg.state.policy.net,
                    "sandbox": reg.state.policy.enabled,
                    "mounts": reg.state.policy.mounts.len(),
                    "base": reg.state.paths.base,
                    "ctl_sock": reg.state.paths.ctl_sock,
                    "started_at_ms": reg.started_at_ms,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }

    if sessions.is_empty() {
        println!("No active UnBox sessions found.");
        return Ok(());
    }

    println!(
        "{:<4} {:<20} {:<10} {:<6} {:<8} BASE",
        "#", "SESSION", "RES", "MODE", "PID"
    );
    for (idx, reg) in sessions.iter().enumerate() {
        let mode = if reg.state.policy.gpu { "GPU" } else { "CPU" };
        println!(
            "{:<4} {:<24} {:<10} {:<6} {:<8} {}",
            idx + 1,
            reg.state.display_name(),
            reg.state.resolution,
            mode,
            reg.state.daemon_pid,
            reg.state.paths.base.display()
        );
    }
    Ok(())
}

/// RAII terminal guard that safely enters raw mode + alternate screen and
/// always restores the user's terminal state on exit or error.
struct TerminalGuard {
    orig_termios: Termios,
    used_kitty: bool,
}

impl TerminalGuard {
    fn enter(used_kitty: bool) -> Result<Self> {
        let stdin_fd = stdin();
        let orig = tcgetattr(stdin_fd)?;
        let mut raw = orig.clone();
        raw.make_raw();
        tcsetattr(stdin_fd, OptionalActions::Now, &raw)?;

        let mut out = io::stdout().lock();
        // Enter alternate screen, hide cursor, clear screen
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")?;
        out.flush()?;
        Ok(Self {
            orig_termios: orig,
            used_kitty,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut cleanup = String::new();
        if self.used_kitty {
            clear_kitty(&mut cleanup);
        }
        cleanup.push_str("\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().lock().write_all(cleanup.as_bytes());
        let _ = io::stdout().lock().flush();
        let _ = tcsetattr(stdin(), OptionalActions::Now, &self.orig_termios);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TermSize {
    cols: u16,
    rows: u16,
    xpixel: u16,
    ypixel: u16,
}

fn query_term_size() -> TermSize {
    match tcgetwinsize(stdout()) {
        Ok(ws) if ws.ws_col > 0 && ws.ws_row > 0 => TermSize {
            cols: ws.ws_col,
            rows: ws.ws_row,
            xpixel: ws.ws_xpixel,
            ypixel: ws.ws_ypixel,
        },
        _ => TermSize {
            cols: 120,
            rows: 36,
            xpixel: 0,
            ypixel: 0,
        },
    }
}

enum KeyInput {
    Char(u8),
    Tab,
    BackTab,
    Up,
    Down,
    Enter,
    Esc,
}

fn read_keys_nonblocking() -> Vec<KeyInput> {
    let mut buf = [0u8; 64];
    let mut keys = Vec::new();
    let mut stdin_handle = io::stdin().lock();
    let stdin_fd = stdin();
    // Poll stdin with 0 timeout before reading so we never block.
    loop {
        let mut pfd = [PollFd::new(&stdin_fd, PollFlags::IN)];
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if poll(&mut pfd, Some(&zero)).unwrap_or(0) == 0
            || !pfd[0].revents().contains(PollFlags::IN)
        {
            break;
        }
        let n = match stdin_handle.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut i = 0;
        while i < n {
            match buf[i] {
                b'\x1b' => {
                    if i + 2 < n && buf[i + 1] == b'[' {
                        match buf[i + 2] {
                            b'A' => keys.push(KeyInput::Up),
                            b'B' => keys.push(KeyInput::Down),
                            b'Z' => keys.push(KeyInput::BackTab),
                            _ => {}
                        }
                        i += 3;
                    } else {
                        keys.push(KeyInput::Esc);
                        i += 1;
                    }
                }
                b'\t' => {
                    keys.push(KeyInput::Tab);
                    i += 1;
                }
                b'\r' | b'\n' => {
                    keys.push(KeyInput::Enter);
                    i += 1;
                }
                b => {
                    keys.push(KeyInput::Char(b));
                    i += 1;
                }
            }
        }
    }
    keys
}

pub(crate) struct ActiveStream {
    pub(crate) session_id: String,
    pub(crate) client: WatchClient,
    pub(crate) src_w: u32,
    pub(crate) src_h: u32,
    pub(crate) renderer: String,
    pub(crate) windows: usize,
    pub(crate) pointer: [i32; 2],
    pub(crate) latest_rgba: Vec<u8>,
    pub(crate) latest_w: u32,
    pub(crate) latest_h: u32,
    pub(crate) camera: SkydiveCamera,
    pub(crate) kinetic: KineticOverlay,
    pub(crate) ticker: ActionTicker,
    frame_times: std::collections::VecDeque<Instant>,
}

impl ActiveStream {
    pub(crate) fn connect(reg: &RegisteredSession, fps: u32, follow: bool) -> Result<Self> {
        // Request up to desktop native resolution (capped at 1280x720) so
        // Skydive follow-cam zoom stays crisp even when zooming 2.5x.
        let req_w = reg.state.resolution.width.min(1280);
        let req_h = reg.state.resolution.height.min(720);
        let mut client =
            WatchClient::connect_with_shm(&reg.state.paths.ctl_sock, fps, req_w, req_h, 70, true)?;
        if follow {
            let _ = client.send_control(&WatchControl {
                follow: Some(true),
                ..Default::default()
            });
        }
        let w = reg.state.resolution.width;
        let h = reg.state.resolution.height;
        let mut kinetic = KineticOverlay::new();
        kinetic.reset([(w / 2) as i32, (h / 2) as i32]);
        Ok(Self {
            session_id: reg.state.session_id.clone(),
            client,
            src_w: w,
            src_h: h,
            renderer: if reg.state.policy.gpu {
                "gles".into()
            } else {
                "pixman".into()
            },
            windows: 0,
            pointer: [(w / 2) as i32, (h / 2) as i32],
            latest_rgba: Vec::new(),
            latest_w: 0,
            latest_h: 0,
            camera: SkydiveCamera::new(w, h, follow),
            kinetic,
            ticker: ActionTicker::default(),
            frame_times: std::collections::VecDeque::with_capacity(64),
        })
    }

    pub(crate) fn measured_fps(&mut self, now: Instant) -> f32 {
        while let Some(&front) = self.frame_times.front() {
            if now.saturating_duration_since(front) > Duration::from_secs(2) {
                self.frame_times.pop_front();
            } else {
                break;
            }
        }
        self.frame_times.len() as f32 / 2.0
    }

    pub(crate) fn handle_message(&mut self, msg: WatchMessage, now: Instant) -> bool {
        match msg {
            WatchMessage::Hello {
                session_id,
                width,
                height,
                renderer,
                windows,
                pointer,
                ..
            } => {
                self.session_id = session_id;
                self.src_w = width;
                self.src_h = height;
                self.renderer = renderer;
                self.windows = windows;
                self.pointer = pointer;
                self.camera.set_desktop_size(width, height);
                self.kinetic.reset(pointer);
                true
            }
            WatchMessage::Event {
                event,
                pointer,
                windows,
                ..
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
                        let bw = (*x - *to_x).unsigned_abs().max(40) as f32;
                        let bh = (*y - *to_y).unsigned_abs().max(40) as f32;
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
                        self.src_w = *width;
                        self.src_h = *height;
                        self.camera.set_desktop_size(*width, *height);
                    }
                    _ => {}
                }
                true
            }
            WatchMessage::Frame {
                src_width,
                src_height,
                pointer,
                windows,
                renderer,
                changed_box,
                data_base64,
                ..
            } => {
                self.src_w = src_width;
                self.src_h = src_height;
                self.pointer = pointer;
                self.windows = windows;
                self.renderer = renderer;
                self.camera.set_desktop_size(src_width, src_height);
                self.kinetic.set_pointer(pointer[0], pointer[1], now);
                if let Some(bbox) = changed_box {
                    self.kinetic.on_region(bbox, false, now);
                    self.camera.focus_region(
                        bbox[0] as f32,
                        bbox[1] as f32,
                        bbox[2] as f32,
                        bbox[3] as f32,
                        now,
                    );
                }
                if let Ok(raw_bytes) = base64::engine::general_purpose::STANDARD.decode(data_base64)
                    && let Ok(decoded) =
                        image::load_from_memory_with_format(&raw_bytes, image::ImageFormat::Jpeg)
                {
                    let rgba = decoded.to_rgba8();
                    self.latest_w = rgba.width();
                    self.latest_h = rgba.height();
                    self.latest_rgba = rgba.into_raw();
                    self.frame_times.push_back(now);
                    return true;
                }
                false
            }
            WatchMessage::ShmFrame {
                width,
                height,
                src_width,
                src_height,
                pointer,
                windows,
                renderer,
                changed_box,
                shm_path,
                slot_offset,
                byte_len,
                ..
            } => {
                self.src_w = src_width;
                self.src_h = src_height;
                self.pointer = pointer;
                self.windows = windows;
                self.renderer = renderer;
                self.camera.set_desktop_size(src_width, src_height);
                self.kinetic.set_pointer(pointer[0], pointer[1], now);
                if let Some(bbox) = changed_box {
                    self.kinetic.on_region(bbox, false, now);
                    self.camera.focus_region(
                        bbox[0] as f32,
                        bbox[1] as f32,
                        bbox[2] as f32,
                        bbox[3] as f32,
                        now,
                    );
                }
                let expected = width as usize * height as usize * 4;
                if byte_len == expected
                    && self.client.read_shm_frame(
                        &shm_path,
                        slot_offset,
                        byte_len,
                        &mut self.latest_rgba,
                    )
                {
                    self.latest_w = width;
                    self.latest_h = height;
                    self.frame_times.push_back(now);
                    return true;
                }
                false
            }
            WatchMessage::Shutdown => false,
        }
    }
}

/// Match a user-supplied `--session` selector against discovered sessions
/// (1-based index, session_id prefix, or base path substring).
pub fn select_session_index(sessions: &[RegisteredSession], selector: &str) -> Option<usize> {
    if let Ok(idx_1) = selector.trim().parse::<usize>()
        && idx_1 >= 1
        && idx_1 <= sessions.len()
    {
        return Some(idx_1 - 1);
    }
    let needle = selector.trim().to_ascii_lowercase();
    sessions
        .iter()
        .position(|s| s.state.session_id.to_ascii_lowercase() == needle)
        .or_else(|| {
            sessions
                .iter()
                .position(|s| s.state.session_id.to_ascii_lowercase().starts_with(&needle))
        })
        .or_else(|| {
            sessions.iter().position(|s| {
                s.state
                    .paths
                    .base
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(&needle)
            })
        })
}

pub fn run_watch(opts: WatchOptions) -> Result<()> {
    if opts.list {
        return list_sessions(opts.extra_base.as_deref(), opts.json);
    }

    // Default to the crisp native desktop GUI window whenever a Wayland/X11
    // display is present, unless the user explicitly passed `--tui` or a
    // terminal graphics protocol.
    let force_tui = opts.tui || opts.renderer != GraphicsProtocol::Auto;
    if !force_tui && gui::has_desktop_display() {
        return gui::run_gui_watch(opts);
    }

    if !isatty(stdin()) || !isatty(stdout()) {
        bail!(
            "`unbox watch` requires a desktop display (WAYLAND_DISPLAY/DISPLAY) or interactive terminal (use `unbox watch --list` for scripting)"
        );
    }

    let extra_bases: Vec<PathBuf> = opts.extra_base.iter().cloned().collect();
    let protocol = resolve_protocol(opts.renderer);
    let _guard = TerminalGuard::enter(protocol == GraphicsProtocol::Kitty)?;

    let started_at = Instant::now();
    let mut sessions = session::discover_sessions(&extra_bases);
    let mut active_idx = if let Some(ref sel) = opts.session_selector {
        select_session_index(&sessions, sel).unwrap_or(0)
    } else {
        0
    };

    let mut follow_enabled = opts.follow;
    let mut trails_enabled = opts.trails;
    let mut hud_enabled = opts.hud;
    let mut paused = false;
    let mut show_picker = opts.picker && !sessions.is_empty();
    let mut picker_cursor = active_idx;

    let mut active: Option<ActiveStream> = sessions
        .get(active_idx)
        .and_then(|reg| ActiveStream::connect(reg, opts.fps, follow_enabled).ok());

    let mut last_discovery = Instant::now();
    let mut last_tick = Instant::now();
    let mut last_size = query_term_size();
    let mut dirty = true;
    let mut clear_next = true;
    let mut frame_buf = String::with_capacity(128 * 1024);

    loop {
        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick).as_secs_f32();
        last_tick = now;

        // 1. Periodically refresh host-wide active session list
        if last_discovery.elapsed() >= Duration::from_millis(1200) {
            last_discovery = now;
            let current_id = active.as_ref().map(|a| a.session_id.clone());
            let new_sessions = session::discover_sessions(&extra_bases);
            if new_sessions != sessions {
                sessions = new_sessions;
                if let Some(ref cid) = current_id {
                    if let Some(pos) = sessions.iter().position(|s| &s.state.session_id == cid) {
                        active_idx = pos;
                    } else {
                        active_idx = active_idx.min(sessions.len().saturating_sub(1));
                    }
                } else {
                    active_idx = 0;
                }
                picker_cursor = picker_cursor.min(sessions.len().saturating_sub(1));
                dirty = true;
            }
            if active.is_none() && !sessions.is_empty() {
                let idx = opts
                    .session_selector
                    .as_deref()
                    .and_then(|sel| select_session_index(&sessions, sel))
                    .unwrap_or(0);
                active_idx = idx;
                if let Ok(stream) = ActiveStream::connect(&sessions[idx], opts.fps, follow_enabled)
                {
                    active = Some(stream);
                    paused = false;
                    dirty = true;
                }
            }
        }

        // 2. Detect terminal resize
        let cur_size = query_term_size();
        if cur_size != last_size {
            last_size = cur_size;
            dirty = true;
            clear_next = true;
        }

        // 3. Handle keyboard hotkeys
        let mut switch_target: Option<usize> = None;
        for key in read_keys_nonblocking() {
            match key {
                KeyInput::Char(b'q' | b'Q' | 0x03) => return Ok(()),
                KeyInput::Esc => {
                    if show_picker {
                        show_picker = false;
                        dirty = true;
                        clear_next = true;
                    } else {
                        return Ok(());
                    }
                }
                KeyInput::Char(b'l' | b'L') => {
                    show_picker = !show_picker;
                    picker_cursor = active_idx.min(sessions.len().saturating_sub(1));
                    dirty = true;
                    clear_next = true;
                }
                KeyInput::Up if show_picker => {
                    if !sessions.is_empty() {
                        picker_cursor = if picker_cursor == 0 {
                            sessions.len() - 1
                        } else {
                            picker_cursor - 1
                        };
                        dirty = true;
                    }
                }
                KeyInput::Down if show_picker => {
                    if !sessions.is_empty() {
                        picker_cursor = (picker_cursor + 1) % sessions.len();
                        dirty = true;
                    }
                }
                KeyInput::Enter if show_picker => {
                    if picker_cursor < sessions.len() {
                        switch_target = Some(picker_cursor);
                        show_picker = false;
                        dirty = true;
                    }
                }
                KeyInput::Char(b'f' | b'F') => {
                    follow_enabled = !follow_enabled;
                    if let Some(ref mut a) = active {
                        a.camera.set_enabled(follow_enabled, now);
                    }
                    dirty = true;
                }
                KeyInput::Char(b'c' | b'C') => {
                    trails_enabled = !trails_enabled;
                    dirty = true;
                }
                KeyInput::Char(b'o' | b'O') => {
                    hud_enabled = !hud_enabled;
                    dirty = true;
                    clear_next = true;
                }
                KeyInput::Char(b'p' | b'P') => {
                    paused = !paused;
                    if let Some(ref mut a) = active {
                        let _ = a.client.send_control(&WatchControl {
                            paused: Some(paused),
                            ..Default::default()
                        });
                    }
                    dirty = true;
                }
                KeyInput::Tab => {
                    if sessions.len() > 1 {
                        switch_target = Some((active_idx + 1) % sessions.len());
                    }
                }
                KeyInput::BackTab => {
                    if sessions.len() > 1 {
                        switch_target = Some(if active_idx == 0 {
                            sessions.len() - 1
                        } else {
                            active_idx - 1
                        });
                    }
                }
                KeyInput::Char(d @ b'1'..=b'9') => {
                    let idx = (d - b'1') as usize;
                    if idx < sessions.len() {
                        switch_target = Some(idx);
                        show_picker = false;
                    }
                }
                _ => {}
            }
        }

        if let Some(idx) = switch_target
            && idx < sessions.len()
            && (active.is_none() || idx != active_idx)
            && let Ok(stream) = ActiveStream::connect(&sessions[idx], opts.fps, follow_enabled)
        {
            active_idx = idx;
            picker_cursor = idx;
            paused = false;
            active = Some(stream);
            dirty = true;
            clear_next = true;
        }

        // 4. Drain live messages from active watch stream
        let mut disconnected = false;
        if let Some(ref mut stream) = active {
            match stream.client.drain_messages() {
                Ok(msgs) => {
                    for msg in msgs {
                        if matches!(msg, WatchMessage::Shutdown) {
                            disconnected = true;
                            break;
                        }
                        if stream.handle_message(msg, now) {
                            dirty = true;
                        }
                    }
                }
                Err(_) => {
                    disconnected = true;
                }
            }
        }
        if disconnected {
            active = None;
            sessions = session::discover_sessions(&extra_bases);
            if !sessions.is_empty() {
                active_idx = active_idx.min(sessions.len() - 1);
                if let Ok(stream) =
                    ActiveStream::connect(&sessions[active_idx], opts.fps, follow_enabled)
                {
                    active = Some(stream);
                    paused = false;
                }
            }
            dirty = true;
        }

        // 5. Advance 60 FPS kinetic animations & spring-damped Skydive camera
        let animating = if let Some(ref mut stream) = active {
            if !paused {
                stream.camera.step(dt, now);
                stream.kinetic.step(dt, now);
            }
            let is_anim =
                !paused && (stream.camera.is_animating(now) || stream.kinetic.is_animating());
            if is_anim {
                dirty = true;
            }
            is_anim
        } else {
            // Animate waiting spinner gently
            dirty = true;
            true
        };

        // 6. Render frame atomically using Synchronized Output (?2026h/?2026l)
        if dirty {
            dirty = false;
            frame_buf.clear();
            // Begin synchronized update
            frame_buf.push_str("\x1b[?2026h");
            if clear_next {
                clear_next = false;
                if protocol == GraphicsProtocol::Kitty {
                    clear_kitty(&mut frame_buf);
                }
                frame_buf.push_str("\x1b[2J");
            }

            if let Some(ref mut stream) = active {
                let top_offset: u16 = if hud_enabled { 1 } else { 0 };
                let bot_offset: u16 = if hud_enabled { 4 } else { 0 };
                let view_rows = cur_size.rows.saturating_sub(top_offset + bot_offset).max(1);
                let view_cols = cur_size.cols.max(1);

                let viewport = if follow_enabled || stream.camera.current_zoom() > 1.005 {
                    stream.camera.viewport()
                } else {
                    ViewportRect::full(stream.src_w, stream.src_h)
                };

                // Map desktop-space viewport into latest RGBA frame pixel space
                let (canvas_cols, canvas_rows, left_col, top_row, px_w, px_h) =
                    compute_canvas_geometry(
                        view_cols,
                        view_rows,
                        cur_size,
                        viewport,
                        protocol,
                        top_offset + 1,
                    );

                // Clear letterboxing margins when needed
                if protocol == GraphicsProtocol::Kitty && show_picker {
                    clear_kitty(&mut frame_buf);
                }
                if left_col > 1 || top_row > top_offset + 1 || canvas_rows < view_rows {
                    for r in (top_offset + 1)..=(top_offset + view_rows) {
                        let _ = std::fmt::Write::write_fmt(
                            &mut frame_buf,
                            format_args!("\x1b[{r};1H\x1b[48;2;10;12;16m\x1b[K"),
                        );
                    }
                    frame_buf.push_str("\x1b[0m");
                }

                let mut canvas = if stream.latest_w > 0
                    && stream.latest_h > 0
                    && let Some(src) = RgbaImage::from_raw(
                        stream.latest_w,
                        stream.latest_h,
                        stream.latest_rgba.clone(),
                    ) {
                    let scale_x = src.width() as f32 / stream.src_w.max(1) as f32;
                    let scale_y = src.height() as f32 / stream.src_h.max(1) as f32;
                    let src_vp = ViewportRect {
                        x: viewport.x * scale_x,
                        y: viewport.y * scale_y,
                        w: viewport.w * scale_x,
                        h: viewport.h * scale_y,
                    };
                    sample_viewport(&src, src_vp, px_w, px_h)
                } else {
                    RgbaImage::from_pixel(px_w, px_h, Rgba([20, 23, 28, 255]))
                };

                stream
                    .kinetic
                    .composite_onto(&mut canvas, viewport, trails_enabled, now);

                match protocol {
                    GraphicsProtocol::Kitty => {
                        if !show_picker {
                            render::render_kitty(
                                &canvas,
                                top_row,
                                left_col,
                                canvas_cols,
                                canvas_rows,
                                &mut frame_buf,
                            );
                        }
                    }
                    GraphicsProtocol::Sixel => {
                        if !show_picker {
                            render::render_sixel(&canvas, top_row, left_col, &mut frame_buf);
                        }
                    }
                    GraphicsProtocol::Halfblock | GraphicsProtocol::Auto => {
                        render::render_halfblock(&canvas, top_row, left_col, &mut frame_buf);
                    }
                }

                if hud_enabled {
                    let fps = stream.measured_fps(now);
                    let snap = HudSnapshot {
                        sessions: &sessions,
                        active_idx,
                        session_id: &stream.session_id,
                        width: stream.src_w,
                        height: stream.src_h,
                        renderer: &stream.renderer,
                        fps,
                        windows: stream.windows,
                        pointer: stream.pointer,
                        zoom: stream.camera.current_zoom(),
                        follow_enabled,
                        trails_enabled,
                        paused,
                        protocol,
                        ticker: &stream.ticker,
                        started_at,
                    };
                    hud::render_top_bar(&snap, cur_size.cols, &mut frame_buf);
                    hud::render_bottom_hud(&snap, cur_size.cols, cur_size.rows, &mut frame_buf);
                }

                if show_picker {
                    hud::render_session_picker(
                        &sessions,
                        picker_cursor,
                        active_idx,
                        cur_size.cols,
                        cur_size.rows,
                        &mut frame_buf,
                    );
                }
            } else {
                if protocol == GraphicsProtocol::Kitty {
                    clear_kitty(&mut frame_buf);
                }
                hud::render_waiting_screen(
                    cur_size.cols,
                    cur_size.rows,
                    started_at,
                    &mut frame_buf,
                );
            }

            // End synchronized update
            frame_buf.push_str("\x1b[?2026l");
            let mut out = io::stdout().lock();
            out.write_all(frame_buf.as_bytes())?;
            out.flush()?;
        }

        // 7. Reactive sleep on [stdin, watch_fd]: 16ms when animating (~60 FPS),
        //    120ms when idle (near-zero CPU, instant wakeup on any event/frame/key!)
        let wait_ms = if animating { 16 } else { 120 };
        let ts = Timespec {
            tv_sec: 0,
            tv_nsec: wait_ms * 1_000_000,
        };
        let stdin_fd = stdin();
        if let Some(ref stream) = active {
            let mut fds = [
                PollFd::new(&stdin_fd, PollFlags::IN),
                PollFd::new(&stream.client, PollFlags::IN),
            ];
            let _ = poll(&mut fds, Some(&ts));
        } else {
            let mut fds = [PollFd::new(&stdin_fd, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
        }
    }
}

/// Compute aspect-ratio-preserving terminal cell placement and pixel dimensions
/// for the active graphics protocol.
fn compute_canvas_geometry(
    view_cols: u16,
    view_rows: u16,
    term: TermSize,
    viewport: ViewportRect,
    protocol: GraphicsProtocol,
    base_top_row: u16,
) -> (u16, u16, u16, u16, u32, u32) {
    let aspect = (viewport.w / viewport.h.max(1.0)).clamp(0.25, 4.0);
    // Estimate cell pixel aspect ratio (typically ~1:2 width:height)
    let (cell_w, cell_h) = if term.xpixel > 0 && term.ypixel > 0 && term.cols > 0 && term.rows > 0 {
        (
            (term.xpixel as f32 / term.cols as f32).clamp(4.0, 32.0),
            (term.ypixel as f32 / term.rows as f32).clamp(8.0, 64.0),
        )
    } else {
        (8.0f32, 16.0f32)
    };

    let avail_px_w = view_cols as f32 * cell_w;
    let avail_px_h = view_rows as f32 * cell_h;

    let (fit_px_w, fit_px_h) = if avail_px_w / avail_px_h.max(1.0) > aspect {
        (avail_px_h * aspect, avail_px_h)
    } else {
        (avail_px_w, avail_px_w / aspect)
    };

    let fit_cols = (fit_px_w / cell_w).round().clamp(1.0, view_cols as f32) as u16;
    let fit_rows = (fit_px_h / cell_h).round().clamp(1.0, view_rows as f32) as u16;
    let left_col = 1 + view_cols.saturating_sub(fit_cols) / 2;
    let top_row = base_top_row + view_rows.saturating_sub(fit_rows) / 2;

    let (px_w, px_h) = match protocol {
        GraphicsProtocol::Kitty => {
            let w = (fit_px_w.round() as u32).clamp(64, 1280);
            let h = (fit_px_h.round() as u32).clamp(48, 720);
            (w, h)
        }
        GraphicsProtocol::Sixel => {
            let w = (fit_px_w.round() as u32).clamp(64, 960);
            let h = ((fit_px_h.round() as u32).clamp(48, 540) / 6).max(1) * 6;
            (w, h)
        }
        GraphicsProtocol::Halfblock | GraphicsProtocol::Auto => {
            (u32::from(fit_cols), u32::from(fit_rows) * 2)
        }
    };

    (fit_cols, fit_rows, left_col, top_row, px_w, px_h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbox_core::{Resolution, SandboxPolicy, SessionPaths, SessionState};

    fn fake_reg(id: &str, base: &str) -> RegisteredSession {
        RegisteredSession {
            state: SessionState {
                session_id: id.into(),
                name: None,
                boot_id: "boot".into(),
                daemon_pid: 1,
                daemon_start: 1,
                resolution: Resolution::DEFAULT,
                policy: SandboxPolicy::default(),
                paths: SessionPaths::for_session(Path::new(base), id),
            },
            started_at_ms: 1000,
        }
    }

    #[test]
    fn select_session_matches_index_prefix_and_base_path() {
        let sessions = vec![
            fake_reg("s-aaa111-10", "/tmp/unbox-1000"),
            fake_reg("s-bbb222-20", "/tmp/opencode/agent-sandbox"),
        ];
        assert_eq!(select_session_index(&sessions, "1"), Some(0));
        assert_eq!(select_session_index(&sessions, "2"), Some(1));
        assert_eq!(select_session_index(&sessions, "s-bbb"), Some(1));
        assert_eq!(select_session_index(&sessions, "agent-sandbox"), Some(1));
        assert_eq!(select_session_index(&sessions, "missing"), None);
    }
}
