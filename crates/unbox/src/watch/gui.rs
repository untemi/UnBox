//! Native desktop GUI window for `unbox watch` / `unbox live` using pure-Rust
//! `winit` + `softbuffer` (Wayland & X11 native, zero `unsafe`).

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use unbox_compositor::session;
use unbox_core::{RegisteredSession, WatchControl, WatchMessage};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Modifiers, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

use super::camera::ViewportRect;
use super::gui_ui::{self, BOTTOM_HUD_H, GuiHudState, HitBox, PixelCanvas, TOP_BAR_H, UiAction};
use super::{ActiveStream, WatchOptions, select_session_index};

struct GuiWatchApp {
    opts: WatchOptions,
    extra_bases: Vec<PathBuf>,
    window: Option<Arc<Window>>,
    _context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    win_w: u32,
    win_h: u32,
    surf_size: (u32, u32),
    stream_max_size: (u32, u32),
    cursor_pos: (i32, i32),
    modifiers: Modifiers,
    hitboxes: Vec<HitBox>,

    started_at: Instant,
    sessions: Vec<RegisteredSession>,
    active_idx: usize,
    active: Option<ActiveStream>,
    follow_enabled: bool,
    trails_enabled: bool,
    hud_enabled: bool,
    paused: bool,
    show_picker: bool,
    picker_cursor: usize,

    last_discovery: Instant,
    last_tick: Instant,
    last_render: Instant,
    last_title: String,
    dirty: bool,
}

impl GuiWatchApp {
    fn new(opts: WatchOptions) -> Self {
        let extra_bases: Vec<PathBuf> = opts.extra_base.iter().cloned().collect();
        let sessions = session::discover_sessions(&extra_bases);
        let active_idx = if let Some(ref sel) = opts.session_selector {
            select_session_index(&sessions, sel).unwrap_or(0)
        } else {
            0
        };
        let follow_enabled = opts.follow;
        let trails_enabled = opts.trails;
        let hud_enabled = opts.hud;
        let show_picker = opts.picker && !sessions.is_empty();
        let active = sessions
            .get(active_idx)
            .and_then(|reg| ActiveStream::connect(reg, opts.fps, follow_enabled).ok());
        let now = Instant::now();

        Self {
            opts,
            extra_bases,
            window: None,
            _context: None,
            surface: None,
            win_w: 1280,
            win_h: 858,
            surf_size: (0, 0),
            stream_max_size: (1280, 720),
            cursor_pos: (0, 0),
            modifiers: Modifiers::default(),
            hitboxes: Vec::new(),
            started_at: now,
            sessions,
            active_idx,
            active,
            follow_enabled,
            trails_enabled,
            hud_enabled,
            paused: false,
            show_picker,
            picker_cursor: active_idx,
            last_discovery: now,
            last_tick: now,
            last_render: now - Duration::from_secs(1),
            last_title: String::new(),
            dirty: true,
        }
    }

    fn switch_to_session(&mut self, idx: usize) {
        if idx >= self.sessions.len() {
            return;
        }
        if self.active.is_some() && idx == self.active_idx {
            return;
        }
        if let Ok(stream) =
            ActiveStream::connect(&self.sessions[idx], self.opts.fps, self.follow_enabled)
        {
            self.active_idx = idx;
            self.picker_cursor = idx;
            self.paused = false;
            self.active = Some(stream);
            self.dirty = true;
        }
    }

    fn sync_stream_resolution(&mut self) {
        let Some(ref mut stream) = self.active else {
            return;
        };
        let (target_w, target_h) = if self.follow_enabled {
            (stream.src_w.clamp(320, 1280), stream.src_h.clamp(240, 720))
        } else {
            let hud_h = if self.hud_enabled {
                TOP_BAR_H + BOTTOM_HUD_H
            } else {
                0
            };
            let avail_w = self.win_w.clamp(320, 1280);
            let avail_h = self.win_h.saturating_sub(hud_h).clamp(240, 720);
            // Round up to multiples of 32 so resizing does not spam daemon controls.
            (avail_w.div_ceil(32) * 32, avail_h.div_ceil(32) * 32)
        };
        if (target_w, target_h) != self.stream_max_size {
            self.stream_max_size = (target_w, target_h);
            let _ = stream.client.send_control(&WatchControl {
                max_width: Some(target_w),
                max_height: Some(target_h),
                ..Default::default()
            });
        }
    }

    fn apply_action(&mut self, action: UiAction, now: Instant) {
        match action {
            UiAction::SelectSession(idx) => {
                self.switch_to_session(idx);
                self.show_picker = false;
                self.dirty = true;
            }
            UiAction::ToggleFollow => {
                self.follow_enabled = !self.follow_enabled;
                if let Some(ref mut a) = self.active {
                    a.camera.set_enabled(self.follow_enabled, now);
                    let _ = a.client.send_control(&WatchControl {
                        follow: Some(self.follow_enabled),
                        ..Default::default()
                    });
                }
                self.sync_stream_resolution();
                self.dirty = true;
            }
            UiAction::ToggleTrails => {
                self.trails_enabled = !self.trails_enabled;
                self.dirty = true;
            }
            UiAction::TogglePause => {
                self.paused = !self.paused;
                if let Some(ref mut a) = self.active {
                    let _ = a.client.send_control(&WatchControl {
                        paused: Some(self.paused),
                        ..Default::default()
                    });
                }
                self.dirty = true;
            }
            UiAction::TogglePicker => {
                self.show_picker = !self.show_picker;
                self.picker_cursor = self.active_idx.min(self.sessions.len().saturating_sub(1));
                self.dirty = true;
            }
            UiAction::ClosePicker => {
                self.show_picker = false;
                self.dirty = true;
            }
        }
    }

    fn update_title(&mut self) {
        let title = if let Some(ref stream) = self.active {
            let label = self
                .sessions
                .get(self.active_idx)
                .map(|r| r.state.display_name())
                .unwrap_or(&stream.session_id);
            let mode = if self.follow_enabled {
                " | Skydive"
            } else {
                ""
            };
            format!(
                "UnBox Live | {label} ({}x{}){mode}",
                stream.src_w, stream.src_h
            )
        } else {
            "UnBox Live | Waiting for session...".to_string()
        };
        if title != self.last_title {
            if let Some(ref win) = self.window {
                win.set_title(&title);
            }
            self.last_title = title;
        }
    }

    fn tick_stream_and_animation(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        // 1. Periodically refresh host-wide active session list
        if self.last_discovery.elapsed() >= Duration::from_millis(1200) {
            self.last_discovery = now;
            let current_id = self.active.as_ref().map(|a| a.session_id.clone());
            let new_sessions = session::discover_sessions(&self.extra_bases);
            if new_sessions != self.sessions {
                self.sessions = new_sessions;
                if let Some(ref cid) = current_id {
                    if let Some(pos) = self
                        .sessions
                        .iter()
                        .position(|s| &s.state.session_id == cid)
                    {
                        self.active_idx = pos;
                    } else {
                        self.active_idx =
                            self.active_idx.min(self.sessions.len().saturating_sub(1));
                    }
                } else {
                    self.active_idx = 0;
                }
                self.picker_cursor = self
                    .picker_cursor
                    .min(self.sessions.len().saturating_sub(1));
                self.dirty = true;
            }
            if self.active.is_none() && !self.sessions.is_empty() {
                let idx = self
                    .opts
                    .session_selector
                    .as_deref()
                    .and_then(|sel| select_session_index(&self.sessions, sel))
                    .unwrap_or(0);
                self.active_idx = idx;
                if let Ok(stream) =
                    ActiveStream::connect(&self.sessions[idx], self.opts.fps, self.follow_enabled)
                {
                    self.active = Some(stream);
                    self.paused = false;
                    self.dirty = true;
                }
            }
        }

        // 2. Drain non-blocking WatchClient messages, skipping stale queued
        // frames BEFORE base64+JPEG decoding so the watcher never falls behind
        // into a 100% CPU decode backlog.
        let mut disconnected = false;
        if let Some(ref mut stream) = self.active {
            match stream.client.drain_messages() {
                Ok(msgs) => {
                    let mut latest_frame_msg: Option<WatchMessage> = None;
                    for msg in msgs {
                        match msg {
                            WatchMessage::Shutdown => {
                                disconnected = true;
                                break;
                            }
                            WatchMessage::Frame { .. } | WatchMessage::ShmFrame { .. } => {
                                latest_frame_msg = Some(msg);
                            }
                            other => {
                                if stream.handle_message(other, now) {
                                    self.dirty = true;
                                }
                            }
                        }
                    }
                    if !disconnected
                        && let Some(frame_msg) = latest_frame_msg
                        && stream.handle_message(frame_msg, now)
                    {
                        self.dirty = true;
                    }
                }
                Err(_) => {
                    disconnected = true;
                }
            }
        }
        if disconnected {
            self.active = None;
            self.sessions = session::discover_sessions(&self.extra_bases);
            if !self.sessions.is_empty() {
                self.active_idx = self.active_idx.min(self.sessions.len() - 1);
                if let Ok(stream) = ActiveStream::connect(
                    &self.sessions[self.active_idx],
                    self.opts.fps,
                    self.follow_enabled,
                ) {
                    self.active = Some(stream);
                    self.paused = false;
                }
            }
            self.dirty = true;
        }

        // 3. Step Skydive camera & kinetic overlays
        let animating = if let Some(ref mut stream) = self.active {
            if !self.paused {
                stream.camera.step(dt, now);
                stream.kinetic.step(dt, now);
            }
            let is_anim =
                !self.paused && (stream.camera.is_animating(now) || stream.kinetic.is_animating());
            if is_anim {
                self.dirty = true;
            }
            is_anim
        } else {
            // Animate orbital standby spinner smoothly
            self.dirty = true;
            true
        };

        self.update_title();
        animating
    }

    fn render_frame(&mut self) {
        let Some(ref mut surface) = self.surface else {
            return;
        };
        let w = self.win_w;
        let h = self.win_h;
        let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
            return;
        };
        if self.surf_size != (w, h) {
            if surface.resize(nw, nh).is_err() {
                return;
            }
            self.surf_size = (w, h);
        }
        let Ok(mut buffer) = surface.buffer_mut() else {
            return;
        };

        let now = Instant::now();
        let mut canvas = PixelCanvas::new(&mut buffer, w, h);
        self.hitboxes.clear();

        if let Some(ref mut stream) = self.active {
            let show_hud = self.hud_enabled && h >= TOP_BAR_H + BOTTOM_HUD_H + 60;
            let top_y = if show_hud { TOP_BAR_H } else { 0 };
            let bot_h = if show_hud { BOTTOM_HUD_H } else { 0 };
            let avail_w = w.max(1);
            let avail_h = h.saturating_sub(top_y + bot_h).max(1);

            let viewport = if self.follow_enabled || stream.camera.current_zoom() > 1.005 {
                stream.camera.viewport()
            } else {
                ViewportRect::full(stream.src_w, stream.src_h)
            };

            let aspect = (viewport.w / viewport.h.max(1.0)).clamp(0.25, 4.0);
            let (fit_w, fit_h) = if avail_w as f32 / avail_h as f32 > aspect {
                (
                    ((avail_h as f32 * aspect).round() as u32).clamp(1, avail_w),
                    avail_h,
                )
            } else {
                (
                    avail_w,
                    ((avail_w as f32 / aspect).round() as u32).clamp(1, avail_h),
                )
            };
            let dst_x = ((avail_w - fit_w) / 2) as i32;
            let dst_y = (top_y + (avail_h - fit_h) / 2) as i32;

            // Only clear letterbox strips (skip wiping ~3.7 MB of pixels that
            // blit_viewport_rgba immediately overwrites).
            let bg = [10, 12, 16];
            if dst_y > top_y as i32 {
                canvas.fill_rect(0, top_y as i32, w as i32, dst_y - top_y as i32, bg);
            }
            let view_bottom = dst_y + fit_h as i32;
            let bot_y = (h - bot_h) as i32;
            if view_bottom < bot_y {
                canvas.fill_rect(0, view_bottom, w as i32, bot_y - view_bottom, bg);
            }
            if dst_x > 0 {
                canvas.fill_rect(0, dst_y, dst_x, fit_h as i32, bg);
            }
            let view_right = dst_x + fit_w as i32;
            if view_right < w as i32 {
                canvas.fill_rect(view_right, dst_y, w as i32 - view_right, fit_h as i32, bg);
            }

            if stream.latest_w > 0 && stream.latest_h > 0 && !stream.latest_rgba.is_empty() {
                let scale_x = stream.latest_w as f32 / stream.src_w.max(1) as f32;
                let scale_y = stream.latest_h as f32 / stream.src_h.max(1) as f32;
                let src_vp = ViewportRect {
                    x: viewport.x * scale_x,
                    y: viewport.y * scale_y,
                    w: viewport.w * scale_x,
                    h: viewport.h * scale_y,
                };
                canvas.blit_viewport_rgba(
                    dst_x,
                    dst_y,
                    fit_w,
                    fit_h,
                    &stream.latest_rgba,
                    stream.latest_w,
                    stream.latest_h,
                    src_vp,
                );
            } else {
                canvas.fill_rect(dst_x, dst_y, fit_w as i32, fit_h as i32, [20, 23, 28]);
            }

            stream.kinetic.composite_onto_canvas(
                &mut canvas,
                dst_x,
                dst_y,
                fit_w,
                fit_h,
                viewport,
                self.trails_enabled,
                now,
            );

            if show_hud {
                let fps = stream.measured_fps(now);
                let hud_state = GuiHudState {
                    sessions: &self.sessions,
                    active_idx: self.active_idx,
                    session_id: &stream.session_id,
                    src_w: stream.src_w,
                    src_h: stream.src_h,
                    renderer: &stream.renderer,
                    fps,
                    windows: stream.windows,
                    pointer: stream.pointer,
                    zoom: stream.camera.current_zoom(),
                    follow_enabled: self.follow_enabled,
                    trails_enabled: self.trails_enabled,
                    paused: self.paused,
                    ticker: &stream.ticker,
                    started_at: self.started_at,
                };
                gui_ui::render_top_bar(&mut canvas, &hud_state, &mut self.hitboxes);
                gui_ui::render_bottom_hud(&mut canvas, &hud_state);
            }

            if self.show_picker {
                self.hitboxes.clear();
                gui_ui::render_session_picker(
                    &mut canvas,
                    &self.sessions,
                    self.picker_cursor,
                    self.active_idx,
                    &mut self.hitboxes,
                );
            }
        } else {
            canvas.clear([10, 12, 16]);
            gui_ui::render_waiting_screen(&mut canvas, self.started_at);
        }

        let _ = buffer.present();
        self.last_render = Instant::now();
        self.dirty = false;
    }
}

impl ApplicationHandler for GuiWatchApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("UnBox Live")
            .with_inner_size(LogicalSize::new(1280.0, 858.0))
            .with_min_inner_size(LogicalSize::new(640.0, 420.0));
        let Ok(win) = event_loop.create_window(attrs) else {
            event_loop.exit();
            return;
        };
        let win = Arc::new(win);
        let size = win.inner_size();
        self.win_w = size.width.max(1);
        self.win_h = size.height.max(1);

        let Ok(context) = softbuffer::Context::new(Arc::clone(&win)) else {
            event_loop.exit();
            return;
        };
        let Ok(surface) = softbuffer::Surface::new(&context, Arc::clone(&win)) else {
            event_loop.exit();
            return;
        };

        self.window = Some(win);
        self._context = Some(context);
        self.surface = Some(surface);
        self.dirty = true;
        self.update_title();
        if let Some(ref w) = self.window {
            w.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let now = Instant::now();
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                self.win_w = size.width.max(1);
                self.win_h = size.height.max(1);
                self.sync_stream_resolution();
                self.dirty = true;
                if let Some(ref w) = self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods;
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x.round() as i32, position.y.round() as i32);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let (mx, my) = self.cursor_pos;
                if let Some(action) = self
                    .hitboxes
                    .iter()
                    .find(|hb| hb.contains(mx, my))
                    .map(|hb| hb.action)
                {
                    self.apply_action(action, now);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                match event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        if self.show_picker {
                            self.show_picker = false;
                            self.dirty = true;
                        } else {
                            event_loop.exit();
                        }
                    }
                    Key::Named(NamedKey::Tab) => {
                        if self.sessions.len() > 1 {
                            let next = if self.modifiers.state().shift_key() {
                                if self.active_idx == 0 {
                                    self.sessions.len() - 1
                                } else {
                                    self.active_idx - 1
                                }
                            } else {
                                (self.active_idx + 1) % self.sessions.len()
                            };
                            self.switch_to_session(next);
                        }
                    }
                    Key::Named(NamedKey::ArrowUp) if self.show_picker => {
                        if !self.sessions.is_empty() {
                            self.picker_cursor = if self.picker_cursor == 0 {
                                self.sessions.len() - 1
                            } else {
                                self.picker_cursor - 1
                            };
                            self.dirty = true;
                        }
                    }
                    Key::Named(NamedKey::ArrowDown) if self.show_picker => {
                        if !self.sessions.is_empty() {
                            self.picker_cursor = (self.picker_cursor + 1) % self.sessions.len();
                            self.dirty = true;
                        }
                    }
                    Key::Named(NamedKey::Enter) if self.show_picker => {
                        if self.picker_cursor < self.sessions.len() {
                            self.apply_action(UiAction::SelectSession(self.picker_cursor), now);
                        }
                    }
                    Key::Named(NamedKey::Space) => {
                        self.apply_action(UiAction::TogglePause, now);
                    }
                    Key::Character(ref s) => match s.as_str() {
                        "q" | "Q" => event_loop.exit(),
                        "f" | "F" => self.apply_action(UiAction::ToggleFollow, now),
                        "c" | "C" => self.apply_action(UiAction::ToggleTrails, now),
                        "o" | "O" => {
                            self.hud_enabled = !self.hud_enabled;
                            self.dirty = true;
                        }
                        "p" | "P" => self.apply_action(UiAction::TogglePause, now),
                        "l" | "L" => self.apply_action(UiAction::TogglePicker, now),
                        d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
                            let digit = d.as_bytes()[0];
                            if (b'1'..=b'9').contains(&digit) {
                                let idx = (digit - b'1') as usize;
                                if idx < self.sessions.len() {
                                    self.apply_action(UiAction::SelectSession(idx), now);
                                }
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_frame();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let animating = self.tick_stream_and_animation(now);

        // Enforce a real frame-pacing deadline BEFORE calling request_redraw():
        // in winit, calling request_redraw() inside about_to_wait wakes the
        // loop immediately and ignores WaitUntil, which would otherwise spin
        // at 100% CPU.
        let min_interval = if self.active.is_none() {
            // Smooth 20 FPS orbital spinner on the waiting screen (<1% CPU).
            Duration::from_millis(50)
        } else if animating {
            Duration::from_millis(16)
        } else {
            let frame_ms = (1000 / self.opts.fps.clamp(1, 60)) as u64;
            Duration::from_millis(frame_ms.clamp(16, 40))
        };

        let next_due = self.last_render + min_interval;
        if self.dirty {
            if now >= next_due {
                if let Some(ref w) = self.window {
                    w.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::WaitUntil(now + min_interval));
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(next_due));
            }
        } else {
            let poll_wait = if self.active.is_some() {
                min_interval
            } else {
                Duration::from_millis(200)
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + poll_wait));
        }
    }
}

pub fn has_desktop_display() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some()
}

pub fn run_gui_watch(opts: WatchOptions) -> Result<()> {
    let event_loop = EventLoop::new().context("failed to open desktop display event loop")?;
    let mut app = GuiWatchApp::new(opts);
    event_loop
        .run_app(&mut app)
        .context("live preview GUI loop failed")?;
    Ok(())
}
