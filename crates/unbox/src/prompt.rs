//! Always-on-top native Linux desktop approval overlay (`unbox internal-prompt`)
//! for human-approved runtime access requests.
//!
//! Runs strictly on the host desktop (`WAYLAND_DISPLAY` / `DISPLAY`) outside
//! UnBox's headless compositor so sandboxed apps and MCP input tools can never
//! see, focus, or click the prompt. On Wayland compositors that advertise
//! `zwlr_layer_shell_v1`, renders on `Layer::Overlay` with exclusive keyboard
//! interactivity so the prompt appears centered above fullscreen applications,
//! falling back to a `winit` always-on-top window on X11 or compositors without
//! layer-shell. Includes a 500ms arming cooldown before Allow buttons activate
//! to prevent accidental keypress/clickjacking approval, and fails closed on
//! timeout or window close.

use std::collections::HashMap;
use std::io::Read as _;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, registry_handlers,
};
use unbox_core::{AccessPromptDecision, AccessPromptResult, AccessPromptSpec, MountMode};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId, WindowLevel};

const ARMING_MS: u64 = 500;
const CARD_W: u32 = 640;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptAction {
    Cancel,
    Deny,
    AllowCow,
    Allow,
}

fn decision_for_action(action: PromptAction, armed: bool) -> Option<AccessPromptDecision> {
    match action {
        PromptAction::Cancel => Some(AccessPromptDecision::Cancel),
        PromptAction::Deny => Some(AccessPromptDecision::Deny),
        PromptAction::AllowCow => armed.then_some(AccessPromptDecision::AllowCow),
        PromptAction::Allow => armed.then_some(AccessPromptDecision::Allow),
    }
}

fn decision_for_keysym(sym: &str, has_rw: bool, armed: bool) -> Option<AccessPromptDecision> {
    match sym {
        "Escape" | "n" | "N" => Some(AccessPromptDecision::Deny),
        "q" | "Q" => Some(AccessPromptDecision::Cancel),
        // Never allow bare Enter/Return to approve direct RW host access.
        "Return" | "KP_Enter" => (!has_rw && armed).then_some(AccessPromptDecision::Allow),
        "y" | "Y" => armed.then_some(AccessPromptDecision::Allow),
        "c" | "C" => (has_rw && armed).then_some(AccessPromptDecision::AllowCow),
        _ => None,
    }
}

/// Minimal XKB v1 text keymap parser for Wayland `wl_keyboard::Event::Keymap`.
///
/// Maps `(xkb_keycode, group)` to the base keysym name so non-QWERTY layouts
/// (QWERTZ, AZERTY, Dvorak, Colemak, multi-group layouts) decode the actual
/// logical keysym rather than assuming hardcoded QWERTY evdev scancodes.
#[derive(Debug, Default)]
struct XkbKeymap {
    /// `(keycode, group)` where `keycode = evdev + 8` and `group` is 0-indexed.
    symbols: HashMap<(u32, u32), String>,
}

impl XkbKeymap {
    fn parse(text: &str) -> Self {
        let mut keycodes: HashMap<String, u32> = HashMap::new();
        let mut aliases: Vec<(String, String)> = Vec::new();

        if let Some(kc_body) = extract_xkb_section(text, "xkb_keycodes") {
            for raw_stmt in kc_body.split(';') {
                let stmt = raw_stmt.trim();
                if stmt.is_empty() || stmt.starts_with("//") {
                    continue;
                }
                if let Some(rest) = stmt.strip_prefix("alias")
                    && rest.starts_with(char::is_whitespace)
                    && let Some((lhs, rhs)) = rest.split_once('=')
                    && let (Some(a), Some(b)) = (extract_angle_name(lhs), extract_angle_name(rhs))
                {
                    aliases.push((a.to_string(), b.to_string()));
                } else if let Some((lhs, rhs)) = stmt.split_once('=')
                    && let Some(name) = extract_angle_name(lhs)
                    && let Ok(code) = rhs.trim().parse::<u32>()
                {
                    keycodes.insert(name.to_string(), code);
                }
            }
        }
        for (alias, target) in aliases {
            if let Some(&code) = keycodes.get(&target) {
                keycodes.entry(alias).or_insert(code);
            }
        }

        let mut symbols: HashMap<(u32, u32), String> = HashMap::new();
        if let Some(sym_body) = extract_xkb_section(text, "xkb_symbols") {
            for raw_stmt in sym_body.split(';') {
                let mut stmt = raw_stmt.trim();
                for prefix in ["override", "replace", "augment"] {
                    if let Some(rest) = stmt.strip_prefix(prefix)
                        && rest.starts_with(char::is_whitespace)
                    {
                        stmt = rest.trim_start();
                    }
                }
                let Some(rest) = stmt.strip_prefix("key") else {
                    continue;
                };
                if !rest.starts_with(char::is_whitespace) {
                    continue;
                }
                let Some(brace_idx) = rest.find('{') else {
                    continue;
                };
                let Some(end_brace) = rest.rfind('}') else {
                    continue;
                };
                if end_brace <= brace_idx {
                    continue;
                }
                let Some(name) = extract_angle_name(&rest[..brace_idx]) else {
                    continue;
                };
                let Some(&code) = keycodes.get(name) else {
                    continue;
                };
                let body = &rest[brace_idx + 1..end_brace];
                parse_xkb_key_body(body, code, &mut symbols);
            }
        }

        Self { symbols }
    }

    fn keysym_for_evdev(&self, evdev: u32, active_group: u32) -> Option<&str> {
        let kc = evdev.checked_add(8)?;
        self.symbols
            .get(&(kc, active_group))
            .or_else(|| self.symbols.get(&(kc, 0)))
            .map(String::as_str)
    }
}

fn extract_xkb_section<'a>(text: &'a str, header: &str) -> Option<&'a str> {
    let start = text.find(header)?;
    let after = &text[start + header.len()..];
    let open = after.find('{')?;
    let mut depth = 0usize;
    let body_start = open + 1;
    for (idx, ch) in after[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&after[body_start..open + idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_angle_name(s: &str) -> Option<&str> {
    let open = s.find('<')?;
    let close = s[open + 1..].find('>')?;
    let name = s[open + 1..open + 1 + close].trim();
    (!name.is_empty()).then_some(name)
}

fn parse_xkb_key_body(body: &str, keycode: u32, out: &mut HashMap<(u32, u32), String>) {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut group_idx_fallback = 0u32;

    while i < bytes.len() {
        // Find next '[' starting a symbol list (skipping `[GroupN]` brackets).
        if bytes[i] == b'[' {
            let before = body[..i].trim_end();
            let close_rel = body[i + 1..].find(']');
            let Some(close_rel) = close_rel else {
                break;
            };
            let inside = body[i + 1..i + 1 + close_rel].trim();
            let next_i = i + 1 + close_rel + 1;

            // Skip `[GroupN]` itself (part of `symbols[GroupN]= [...]` or `actions[GroupN]= [...]`).
            if inside.starts_with("Group") {
                i = next_i;
                continue;
            }

            let group = if let Some(lhs) = before.strip_suffix('=') {
                let lhs = lhs.trim_end();
                // Extract the attribute name right before `=`.
                let attr = lhs
                    .rsplit([',', '\n', '{'])
                    .next()
                    .map(str::trim)
                    .unwrap_or("");
                if let Some(rest) = attr.strip_prefix("symbols") {
                    parse_group_index(rest).unwrap_or(0)
                } else {
                    // Ignore `actions[GroupN]= [...]`, `vmods=...`, etc.
                    i = next_i;
                    continue;
                }
            } else {
                // Shorthand `key <X> { [ sym0, sym1 ] }` (or multi-group `[ g1 ], [ g2 ]`).
                let g = group_idx_fallback;
                group_idx_fallback += 1;
                g
            };

            if let Some(first_sym) = inside.split(',').next().map(str::trim)
                && !first_sym.is_empty()
                && first_sym != "NoSymbol"
            {
                out.insert((keycode, group), first_sym.to_string());
            }
            i = next_i;
        } else {
            i += 1;
        }
    }
}

fn parse_group_index(rest: &str) -> Option<u32> {
    let open = rest.find('[')?;
    let close = rest[open + 1..].find(']')?;
    let inner = rest[open + 1..open + 1 + close].trim();
    let num_str = inner.strip_prefix("Group").unwrap_or(inner).trim();
    let group_one_based = num_str.parse::<u32>().ok()?;
    group_one_based.checked_sub(1)
}

#[derive(Debug, Clone, Copy)]
struct PromptHitBox {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    action: PromptAction,
}

impl PromptHitBox {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

pub fn run_prompt(spec: AccessPromptSpec) -> Result<AccessPromptResult> {
    // Prefer Wayland wlr-layer-shell Overlay layer so the approval card
    // renders centered above fullscreen applications.
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        && let Ok(res) = run_wayland_layer_prompt(&spec)
    {
        return Ok(res);
    }
    run_winit_prompt(spec)
}

fn run_winit_prompt(spec: AccessPromptSpec) -> Result<AccessPromptResult> {
    let request_id = spec.request_id.clone();
    let event_loop = EventLoop::new().context("failed to initialize host display event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let mut app = PromptApp::new(spec);
    event_loop
        .run_app(&mut app)
        .context("approval overlay event loop failed")?;

    let decision = app.decision.unwrap_or(AccessPromptDecision::Cancel);
    Ok(AccessPromptResult {
        request_id,
        decision,
    })
}

fn run_wayland_layer_prompt(spec: &AccessPromptSpec) -> Result<AccessPromptResult> {
    let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
    let (globals, mut event_queue) =
        registry_queue_init(&conn).context("failed to init Wayland registry")?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("zwlr_layer_shell_v1 unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;

    let win_w = CARD_W;
    let win_h = compute_card_height(spec);

    let surface = compositor.create_surface(&qh);
    let layer =
        layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("unbox-prompt"), None);
    // Empty anchor + exclusive_zone(-1) centers the card across the active
    // monitor above fullscreen windows and bars without reserving space.
    layer.set_anchor(Anchor::empty());
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.set_size(win_w, win_h);
    layer.commit();

    let pool = SlotPool::new((win_w as usize) * (win_h as usize) * 4 * 2, &shm)
        .context("failed to create wl_shm pool")?;

    let now = Instant::now();
    let total_timeout = Duration::from_secs(spec.timeout_secs.max(5));
    let mut app = LayerPromptApp {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        shm,
        pool,
        layer,
        keyboard: None,
        keymap: None,
        active_group: 0,
        pointer: None,
        spec: spec.clone(),
        win_w,
        win_h,
        pixels: vec![0u32; (win_w as usize) * (win_h as usize)],
        cursor_pos: (-1, -1),
        hitboxes: Vec::new(),
        opened_at: now,
        first_presented_at: None,
        last_render: now - Duration::from_secs(1),
        configured: false,
        needs_redraw: true,
        frame_pending: false,
        decision: None,
    };

    let _ = event_queue.roundtrip(&mut app);

    loop {
        if app.decision.is_some() {
            break;
        }
        let elapsed = app.opened_at.elapsed();
        if elapsed >= total_timeout {
            app.decision = Some(AccessPromptDecision::Timeout);
            break;
        }
        let max_pool_bytes = (app.win_w as usize)
            .saturating_mul(app.win_h as usize)
            .saturating_mul(4)
            .saturating_mul(4)
            .max(1024 * 1024);
        let can_draw = !app.frame_pending
            || (app.pool.len() <= max_pool_bytes
                && app.last_render.elapsed() >= Duration::from_secs(1));
        if app.configured
            && can_draw
            && (app.needs_redraw || app.last_render.elapsed() >= Duration::from_millis(80))
        {
            app.draw(&qh);
        }
        let _ = conn.flush();

        if let Some(guard) = conn.prepare_read() {
            let until_tick = Duration::from_millis(80).saturating_sub(app.last_render.elapsed());
            let until_timeout = total_timeout.saturating_sub(app.opened_at.elapsed());
            let wait = until_tick.min(until_timeout);
            let ts = Timespec {
                tv_sec: wait.as_secs() as _,
                tv_nsec: wait.subsec_nanos() as _,
            };
            let conn_fd = guard.connection_fd();
            let mut fds = [PollFd::new(&conn_fd, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
            let ready = fds[0].revents().contains(PollFlags::IN);
            if ready {
                if guard.read().is_err() {
                    break;
                }
            } else {
                drop(guard);
            }
        }
        if event_queue.dispatch_pending(&mut app).is_err() {
            break;
        }
    }

    let decision = app.decision.unwrap_or(AccessPromptDecision::Cancel);
    Ok(AccessPromptResult {
        request_id: spec.request_id.clone(),
        decision,
    })
}

struct LayerPromptApp {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    shm: Shm,
    pool: SlotPool,
    layer: LayerSurface,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    keymap: Option<XkbKeymap>,
    active_group: u32,
    pointer: Option<ThemedPointer>,
    spec: AccessPromptSpec,
    win_w: u32,
    win_h: u32,
    pixels: Vec<u32>,
    cursor_pos: (i32, i32),
    hitboxes: Vec<PromptHitBox>,
    opened_at: Instant,
    first_presented_at: Option<Instant>,
    last_render: Instant,
    configured: bool,
    needs_redraw: bool,
    frame_pending: bool,
    decision: Option<AccessPromptDecision>,
}

impl LayerPromptApp {
    fn is_armed(&self) -> bool {
        self.first_presented_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(ARMING_MS))
    }

    fn has_rw(&self) -> bool {
        self.spec.mounts.iter().any(|m| m.mode == MountMode::Rw)
    }

    fn remaining_secs(&self) -> u64 {
        let total = Duration::from_secs(self.spec.timeout_secs.max(5));
        total
            .saturating_sub(self.opened_at.elapsed())
            .as_secs_f32()
            .ceil() as u64
    }

    fn choose(&mut self, decision: AccessPromptDecision) {
        if self.decision.is_none() {
            self.decision = Some(decision);
        }
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let w = self.win_w;
        let h = self.win_h;
        if w == 0 || h == 0 {
            return;
        }
        let needed = (w as usize) * (h as usize);
        if self.pixels.len() != needed {
            self.pixels.resize(needed, 0);
        }
        let armed = self.is_armed();
        let elapsed_ms = self.opened_at.elapsed().as_millis() as u64;
        let total_ms = self.spec.timeout_secs.max(5) * 1000;
        let rem_secs = self.remaining_secs();
        let mut canvas = PixelCanvas::new(&mut self.pixels, w, h);
        self.hitboxes = draw_prompt_card(
            &mut canvas,
            &self.spec,
            self.cursor_pos,
            armed,
            rem_secs,
            elapsed_ms,
            total_ms,
        );

        let stride = (w * 4) as i32;
        let Ok((buffer, shm_bytes)) =
            self.pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Xrgb8888)
        else {
            return;
        };
        for (dst, &px) in shm_bytes
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.pixels.iter())
        {
            *dst = (px | 0xFF00_0000).to_le_bytes();
        }

        let wl_surface = self.layer.wl_surface();
        wl_surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(wl_surface).is_ok() {
            wl_surface.frame(qh, wl_surface.clone());
            self.frame_pending = true;
            self.layer.commit();
            self.first_presented_at.get_or_insert_with(Instant::now);
        }
        self.last_render = Instant::now();
        self.needs_redraw = false;
    }
}

impl CompositorHandler for LayerPromptApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        self.frame_pending = false;
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for LayerPromptApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for LayerPromptApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.choose(AccessPromptDecision::Cancel);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if configure.new_size.0 > 0 && configure.new_size.1 > 0 {
            self.win_w = configure.new_size.0;
            self.win_h = configure.new_size.1;
        }
        self.configured = true;
        self.needs_redraw = true;
    }
}

impl SeatHandler for LayerPromptApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, ()));
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let cursor_surface = self.compositor.create_surface(qh);
            if let Ok(ptr) = self.seat_state.get_pointer_with_theme(
                qh,
                &seat,
                self.shm.wl_shm(),
                cursor_surface,
                ThemeSpec::default(),
            ) {
                self.pointer = Some(ptr);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kb) = self.keyboard.take()
        {
            kb.release();
        }
        if capability == Capability::Pointer {
            self.pointer = None;
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for LayerPromptApp {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let cap = u64::from(size).min(512 * 1024);
                let mut raw = Vec::new();
                let file = std::fs::File::from(fd);
                if file.take(cap).read_to_end(&mut raw).is_ok() {
                    while raw.last() == Some(&0) {
                        raw.pop();
                    }
                    let text = String::from_utf8_lossy(&raw);
                    state.keymap = Some(XkbKeymap::parse(&text));
                }
            }
            wl_keyboard::Event::Modifiers { group, .. } => {
                state.active_group = group;
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                let decision = if let Some(ref km) = state.keymap {
                    km.keysym_for_evdev(key, state.active_group)
                        .and_then(|sym| decision_for_keysym(sym, state.has_rw(), state.is_armed()))
                } else if key == 1 {
                    // Fail-safe without keymap: only Escape denies; never guess letter scancodes.
                    Some(AccessPromptDecision::Deny)
                } else {
                    None
                };
                if let Some(decision) = decision {
                    state.choose(decision);
                }
            }
            _ => {}
        }
    }
}

impl PointerHandler for LayerPromptApp {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.cursor_pos = (
                        event.position.0.round() as i32,
                        event.position.1.round() as i32,
                    );
                    self.needs_redraw = true;
                    if let Some(ref ptr) = self.pointer {
                        let hovering_btn = self
                            .hitboxes
                            .iter()
                            .any(|h| h.contains(self.cursor_pos.0, self.cursor_pos.1));
                        let icon = if hovering_btn {
                            CursorIcon::Pointer
                        } else {
                            CursorIcon::Default
                        };
                        let _ = ptr.set_cursor(conn, icon);
                    }
                }
                PointerEventKind::Leave { .. } => {
                    self.cursor_pos = (-1, -1);
                    self.needs_redraw = true;
                }
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    let (px, py) = (
                        event.position.0.round() as i32,
                        event.position.1.round() as i32,
                    );
                    self.cursor_pos = (px, py);
                    if let Some(hit) = self.hitboxes.iter().find(|h| h.contains(px, py)).copied()
                        && let Some(decision) = decision_for_action(hit.action, self.is_armed())
                    {
                        self.choose(decision);
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for LayerPromptApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(LayerPromptApp);
delegate_output!(LayerPromptApp);
delegate_shm!(LayerPromptApp);
delegate_seat!(LayerPromptApp);
delegate_pointer!(LayerPromptApp);
delegate_layer!(LayerPromptApp);
delegate_registry!(LayerPromptApp);

impl ProvidesRegistryState for LayerPromptApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

struct PromptApp {
    spec: AccessPromptSpec,
    window: Option<Arc<Window>>,
    _context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    win_w: u32,
    win_h: u32,
    cursor_pos: (i32, i32),
    hitboxes: Vec<PromptHitBox>,
    opened_at: Instant,
    first_presented_at: Option<Instant>,
    last_render: Instant,
    decision: Option<AccessPromptDecision>,
}

impl PromptApp {
    fn new(spec: AccessPromptSpec) -> Self {
        let win_h = compute_card_height(&spec);
        let now = Instant::now();
        Self {
            spec,
            window: None,
            _context: None,
            surface: None,
            win_w: CARD_W,
            win_h,
            cursor_pos: (-1, -1),
            hitboxes: Vec::new(),
            opened_at: now,
            first_presented_at: None,
            last_render: now - Duration::from_secs(1),
            decision: None,
        }
    }

    fn is_armed(&self) -> bool {
        self.first_presented_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(ARMING_MS))
    }

    fn has_rw(&self) -> bool {
        self.spec.mounts.iter().any(|m| m.mode == MountMode::Rw)
    }

    fn remaining_secs(&self) -> u64 {
        let total = Duration::from_secs(self.spec.timeout_secs.max(5));
        total
            .saturating_sub(self.opened_at.elapsed())
            .as_secs_f32()
            .ceil() as u64
    }

    fn choose(&mut self, decision: AccessPromptDecision, event_loop: &ActiveEventLoop) {
        if self.decision.is_none() {
            self.decision = Some(decision);
        }
        event_loop.exit();
    }

    fn render(&mut self) {
        let armed = self.is_armed();
        let elapsed_ms = self.opened_at.elapsed().as_millis() as u64;
        let total_ms = self.spec.timeout_secs.max(5) * 1000;
        let rem_secs = self.remaining_secs();
        let (w, h) = (self.win_w, self.win_h);
        let cursor_pos = self.cursor_pos;
        if w == 0 || h == 0 {
            return;
        }
        let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
            return;
        };
        let Some(ref mut surface) = self.surface else {
            return;
        };
        let _ = surface.resize(nw, nh);
        let Ok(mut buffer) = surface.buffer_mut() else {
            return;
        };
        let mut canvas = PixelCanvas::new(&mut buffer, w, h);
        let hitboxes = draw_prompt_card(
            &mut canvas,
            &self.spec,
            cursor_pos,
            armed,
            rem_secs,
            elapsed_ms,
            total_ms,
        );
        if buffer.present().is_ok() {
            self.first_presented_at.get_or_insert_with(Instant::now);
        }
        self.last_render = Instant::now();
        self.hitboxes = hitboxes;
    }
}

impl ApplicationHandler for PromptApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("UnBox Security Approval")
            .with_inner_size(LogicalSize::new(self.win_w as f64, self.win_h as f64))
            .with_resizable(false)
            .with_decorations(false)
            .with_window_level(WindowLevel::AlwaysOnTop);

        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Arc::new(win);
                let sz = win.inner_size();
                if sz.width > 0 && sz.height > 0 {
                    self.win_w = sz.width;
                    self.win_h = sz.height;
                }
                if let Ok(ctx) = softbuffer::Context::new(win.clone())
                    && let Ok(surf) = softbuffer::Surface::new(&ctx, win.clone())
                {
                    self._context = Some(ctx);
                    self.surface = Some(surf);
                }
                win.request_redraw();
                self.window = Some(win);
            }
            Err(_) => {
                self.choose(AccessPromptDecision::Cancel, event_loop);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let total = Duration::from_secs(self.spec.timeout_secs.max(5));
        if self.opened_at.elapsed() >= total {
            self.choose(AccessPromptDecision::Timeout, event_loop);
            return;
        }
        let interval = Duration::from_millis(80);
        let next_due = self.last_render + interval;
        if now >= next_due {
            if let Some(ref win) = self.window {
                win.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + interval));
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(next_due));
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.choose(AccessPromptDecision::Cancel, event_loop);
            }
            WindowEvent::Resized(sz) => {
                if sz.width > 0 && sz.height > 0 {
                    self.win_w = sz.width;
                    self.win_h = sz.height;
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x.round() as i32, position.y.round() as i32);
                if let Some(ref win) = self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let (px, py) = self.cursor_pos;
                if let Some(hit) = self.hitboxes.iter().find(|h| h.contains(px, py)).copied() {
                    if let Some(decision) = decision_for_action(hit.action, self.is_armed()) {
                        self.choose(decision, event_loop);
                    }
                } else if py < 46
                    && let Some(ref win) = self.window
                {
                    let _ = win.drag_window();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                match event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        self.choose(AccessPromptDecision::Deny, event_loop);
                    }
                    Key::Named(NamedKey::Enter) => {
                        if self.is_armed() && !self.has_rw() {
                            self.choose(AccessPromptDecision::Allow, event_loop);
                        }
                    }
                    Key::Character(ref s) => match s.to_ascii_lowercase().as_str() {
                        "n" => self.choose(AccessPromptDecision::Deny, event_loop),
                        "q" => self.choose(AccessPromptDecision::Cancel, event_loop),
                        "c" if self.has_rw() && self.is_armed() => {
                            self.choose(AccessPromptDecision::AllowCow, event_loop);
                        }
                        "y" if self.is_armed() => {
                            self.choose(AccessPromptDecision::Allow, event_loop);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            WindowEvent::RedrawRequested => {
                self.render();
            }
            _ => {}
        }
    }
}

fn wrap_lines(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(12);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            if word.chars().count() <= max_chars {
                current.push_str(word);
            } else {
                let mut rest = word;
                while rest.chars().count() > max_chars {
                    let split = rest
                        .char_indices()
                        .nth(max_chars)
                        .map(|(i, _)| i)
                        .unwrap_or(rest.len());
                    lines.push(rest[..split].to_string());
                    rest = &rest[split..];
                }
                current.push_str(rest);
            }
        } else if current.chars().count() + 1 + word.chars().count() <= max_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push("(no reason provided)".into());
    }
    lines.truncate(5);
    lines
}

fn truncate_path_mid(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars || max_chars < 10 {
        return path.to_string();
    }
    let keep_head = (max_chars - 3) / 3;
    let keep_tail = max_chars - 3 - keep_head;
    let head: String = path.chars().take(keep_head).collect();
    let tail: String = path.chars().skip(count - keep_tail).collect();
    format!("{head}...{tail}")
}

fn compute_card_height(spec: &AccessPromptSpec) -> u32 {
    let reason_lines = wrap_lines(&spec.reason, 46).len() as u32;
    let net_h = if spec.net { 42 } else { 0 };
    let type_file_h = if spec.type_file.is_some() { 60 } else { 0 };
    let mounts_h = if spec.mounts.is_empty() {
        0
    } else {
        let rows_h: u32 = spec
            .mounts
            .iter()
            .map(|m| if m.target != m.source { 56 } else { 44 })
            .sum();
        26 + rows_h
    };
    let reason_h = 30 + reason_lines * 18 + 14;
    // header (52) + padding (18) + capabilities + reason + footer buttons (72) + progress (6)
    (52 + 18 + net_h + type_file_h + mounts_h + 14 + reason_h + 76).clamp(280, 760)
}

fn draw_prompt_card(
    canvas: &mut PixelCanvas<'_>,
    spec: &AccessPromptSpec,
    cursor: (i32, i32),
    armed: bool,
    rem_secs: u64,
    elapsed_ms: u64,
    total_ms: u64,
) -> Vec<PromptHitBox> {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let has_rw = spec.mounts.iter().any(|m| m.mode == MountMode::Rw);
    let accent = if has_rw {
        [248, 113, 113] // red-coral for RW
    } else if spec.net || spec.type_file.is_some() {
        [251, 191, 36] // amber for outbound net or typing a host file
    } else {
        [34, 211, 238] // cyan for RO/COW only
    };

    // Deep slate card background + outer crisp accent border
    canvas.clear([13, 16, 23]);
    canvas.stroke_rect(0, 0, w, h, accent, 220);
    canvas.stroke_rect(1, 1, w - 2, h - 2, accent, 80);

    // Header bar
    canvas.fill_rect(2, 2, w - 4, 48, [19, 24, 36]);
    canvas.fill_rect(2, 50, w - 4, 1, [45, 56, 78]);

    // Shield emblem dot + title
    canvas.fill_circle(24.0, 26.0, 8.0, accent, 230);
    canvas.fill_circle(24.0, 26.0, 4.0, [13, 16, 23], 255);
    canvas.draw_text(42, 19, "UNBOX ACCESS REQUEST", 2, [241, 245, 249], w - 160);

    // Session & countdown badge on right
    let timer_txt = format!("{rem_secs}s");
    let timer_w = PixelCanvas::text_width(&timer_txt, 2);
    let close_x = w - 36;
    let close_box = PromptHitBox {
        x: close_x,
        y: 12,
        w: 24,
        h: 24,
        action: PromptAction::Cancel,
    };
    let close_hover = close_box.contains(cursor.0, cursor.1);
    canvas.fill_rounded_rect(
        close_box.x,
        close_box.y,
        close_box.w,
        close_box.h,
        5,
        if close_hover {
            [185, 28, 28]
        } else {
            [38, 46, 66]
        },
        255,
    );
    canvas.draw_text(close_box.x + 7, close_box.y + 5, "X", 2, [241, 245, 249], w);
    canvas.draw_text(
        close_x - timer_w - 14,
        19,
        &timer_txt,
        2,
        if rem_secs <= 10 {
            [248, 113, 113]
        } else {
            [148, 163, 184]
        },
        close_x - 4,
    );

    let mut hitboxes = vec![close_box];
    let mut y = 64;
    let pad = 20;
    let inner_w = w - pad * 2;

    // Outbound network capability row
    if spec.net {
        canvas.fill_rounded_rect(pad, y, inner_w, 34, 6, [36, 28, 16], 255);
        canvas.stroke_rect(pad, y, inner_w, 34, [251, 191, 36], 150);
        canvas.fill_rounded_rect(pad + 8, y + 6, 48, 22, 4, [217, 119, 6], 255);
        canvas.draw_text(pad + 15, y + 10, "NET", 2, [15, 23, 42], w);
        canvas.draw_text(
            pad + 68,
            y + 10,
            "OUTBOUND INTERNET ACCESS",
            2,
            [253, 230, 138],
            w - pad - 8,
        );
        y += 42;
    }

    // Optional host file to type directly into the focused window
    if let Some(ref tf) = spec.type_file {
        canvas.draw_text(
            pad,
            y,
            "TYPE FILE INTO FOCUSED WINDOW (NEVER SHOWN TO AGENT)",
            1,
            [251, 191, 36],
            w - pad,
        );
        y += 16;
        canvas.fill_rounded_rect(pad, y, inner_w, 38, 6, [36, 28, 16], 255);
        canvas.stroke_rect(pad, y, inner_w, 38, [251, 191, 36], 160);
        canvas.fill_rounded_rect(pad + 8, y + 8, 56, 22, 4, [217, 119, 6], 255);
        canvas.draw_text(pad + 12, y + 12, "TYPE", 2, [15, 23, 42], w);
        let display_path = truncate_path_mid(&tf.display().to_string(), 40);
        canvas.draw_text(
            pad + 74,
            y + 6,
            &display_path,
            2,
            [253, 230, 138],
            w - pad - 8,
        );
        canvas.draw_text(
            pad + 74,
            y + 25,
            "Typed via keystrokes only; redacted from logs and MCP",
            1,
            [148, 163, 184],
            w - pad - 8,
        );
        y += 44;
    }

    // Requested host mounts (host-verified canonical paths)
    if !spec.mounts.is_empty() {
        canvas.draw_text(
            pad,
            y,
            "HOST PATHS REQUESTED (HOST-VERIFIED)",
            1,
            [148, 163, 184],
            w - pad,
        );
        y += 16;

        for m in &spec.mounts {
            let (badge, badge_bg, badge_fg, note, border_rgb) = match m.mode {
                MountMode::Ro => (
                    "RO",
                    [37, 99, 235],
                    [239, 246, 255],
                    "Read-only bind mount",
                    [59, 130, 246],
                ),
                MountMode::Cow => (
                    "COW",
                    [16, 185, 129],
                    [15, 23, 42],
                    "OverlayFS copy-on-write (host untouched)",
                    [16, 185, 129],
                ),
                MountMode::Rw => (
                    "RW",
                    [220, 38, 38],
                    [254, 242, 242],
                    "Direct host read/write (write guards active)",
                    [239, 68, 68],
                ),
            };
            let remapped = m.target != m.source;
            let row_h = if remapped { 50 } else { 38 };
            canvas.fill_rounded_rect(pad, y, inner_w, row_h, 6, [22, 27, 40], 255);
            canvas.stroke_rect(pad, y, inner_w, row_h, border_rgb, 140);
            canvas.fill_rounded_rect(pad + 8, y + (row_h - 22) / 2, 48, 22, 4, badge_bg, 255);
            let bw = PixelCanvas::text_width(badge, 2);
            canvas.draw_text(
                pad + 8 + (48 - bw) / 2,
                y + (row_h - 22) / 2 + 4,
                badge,
                2,
                badge_fg,
                w,
            );

            let display_path = truncate_path_mid(&m.source.display().to_string(), 42);
            canvas.draw_text(
                pad + 66,
                y + 6,
                &display_path,
                2,
                [241, 245, 249],
                w - pad - 8,
            );
            if remapped {
                let tgt = format!(
                    "-> {}",
                    truncate_path_mid(&m.target.display().to_string(), 62)
                );
                canvas.draw_text(pad + 66, y + 24, &tgt, 1, [251, 191, 36], w - pad - 8);
                canvas.draw_text(pad + 66, y + 36, note, 1, [148, 163, 184], w - pad - 8);
                y += 56;
            } else {
                canvas.draw_text(pad + 66, y + 25, note, 1, [148, 163, 184], w - pad - 8);
                y += 44;
            }
        }
    }

    y += 8;

    // Agent-stated reason box (explicitly quarantined as untrusted)
    let reason_lines = wrap_lines(&spec.reason, 46);
    let reason_box_h = 26 + (reason_lines.len() as i32) * 18 + 10;
    canvas.fill_rounded_rect(pad, y, inner_w, reason_box_h, 6, [18, 22, 32], 255);
    canvas.stroke_rect(pad, y, inner_w, reason_box_h, [51, 65, 85], 190);
    canvas.draw_text(
        pad + 10,
        y + 8,
        "AGENT STATED REASON (UNTRUSTED):",
        1,
        [148, 163, 184],
        w - pad - 10,
    );
    for (idx, line) in reason_lines.iter().enumerate() {
        canvas.draw_text(
            pad + 10,
            y + 22 + (idx as i32) * 18,
            line,
            2,
            [203, 213, 225],
            w - pad - 10,
        );
    }

    // Bottom action bar
    let btn_h = 40;
    let btn_y = h - btn_h - 18;

    // Deny button (left, always active immediately)
    let deny_w = 148;
    let deny_box = PromptHitBox {
        x: pad,
        y: btn_y,
        w: deny_w,
        h: btn_h,
        action: PromptAction::Deny,
    };
    let deny_hover = deny_box.contains(cursor.0, cursor.1);
    canvas.fill_rounded_rect(
        deny_box.x,
        deny_box.y,
        deny_box.w,
        deny_box.h,
        6,
        if deny_hover {
            [153, 27, 27]
        } else {
            [51, 24, 30]
        },
        255,
    );
    canvas.stroke_rect(
        deny_box.x,
        deny_box.y,
        deny_box.w,
        deny_box.h,
        [248, 113, 113],
        190,
    );
    let deny_lbl = "[Esc] DENY";
    let deny_tw = PixelCanvas::text_width(deny_lbl, 2);
    canvas.draw_text(
        deny_box.x + (deny_box.w - deny_tw) / 2,
        deny_box.y + 13,
        deny_lbl,
        2,
        [254, 226, 226],
        w,
    );
    hitboxes.push(deny_box);

    // Allow button (right, armed after 500ms cooldown)
    let allow_lbl = if !armed {
        "ARMING..."
    } else if has_rw {
        "[Y] ALLOW RW"
    } else {
        "[Y] ALLOW"
    };
    let allow_w = if has_rw { 180 } else { 188 };
    let allow_box = PromptHitBox {
        x: w - pad - allow_w,
        y: btn_y,
        w: allow_w,
        h: btn_h,
        action: PromptAction::Allow,
    };
    let allow_hover = armed && allow_box.contains(cursor.0, cursor.1);
    let (allow_bg, allow_border, allow_fg) = if !armed {
        ([30, 36, 48], [71, 85, 105], [148, 163, 184])
    } else if has_rw {
        (
            if allow_hover {
                [217, 119, 6]
            } else {
                [146, 64, 14]
            },
            [251, 191, 36],
            [255, 251, 235],
        )
    } else {
        (
            if allow_hover {
                [16, 185, 129]
            } else {
                [6, 95, 70]
            },
            [52, 211, 153],
            [236, 253, 245],
        )
    };
    canvas.fill_rounded_rect(
        allow_box.x,
        allow_box.y,
        allow_box.w,
        allow_box.h,
        6,
        allow_bg,
        255,
    );
    canvas.stroke_rect(
        allow_box.x,
        allow_box.y,
        allow_box.w,
        allow_box.h,
        allow_border,
        210,
    );
    let allow_tw = PixelCanvas::text_width(allow_lbl, 2);
    canvas.draw_text(
        allow_box.x + (allow_box.w - allow_tw) / 2,
        allow_box.y + 13,
        allow_lbl,
        2,
        allow_fg,
        w,
    );
    hitboxes.push(allow_box);

    // Optional middle button: Safe COW downgrade when any RW mount is requested
    if has_rw {
        let cow_w = 224;
        let cow_x = allow_box.x - cow_w - 10;
        let cow_box = PromptHitBox {
            x: cow_x,
            y: btn_y,
            w: cow_w,
            h: btn_h,
            action: PromptAction::AllowCow,
        };
        let cow_hover = armed && cow_box.contains(cursor.0, cursor.1);
        let (cow_bg, cow_border, cow_fg) = if !armed {
            ([30, 36, 48], [71, 85, 105], [148, 163, 184])
        } else {
            (
                if cow_hover {
                    [16, 185, 129]
                } else {
                    [6, 95, 70]
                },
                [52, 211, 153],
                [236, 253, 245],
            )
        };
        canvas.fill_rounded_rect(cow_box.x, cow_box.y, cow_box.w, cow_box.h, 6, cow_bg, 255);
        canvas.stroke_rect(cow_box.x, cow_box.y, cow_box.w, cow_box.h, cow_border, 210);
        let cow_lbl = if armed { "[C] SAFE COW" } else { "ARMING..." };
        let cow_tw = PixelCanvas::text_width(cow_lbl, 2);
        canvas.draw_text(
            cow_box.x + (cow_box.w - cow_tw) / 2,
            cow_box.y + 13,
            cow_lbl,
            2,
            cow_fg,
            w,
        );
        hitboxes.push(cow_box);
    }

    // Timeout progress bar along the bottom edge
    let frac = (1.0 - (elapsed_ms as f32 / total_ms.max(1) as f32)).clamp(0.0, 1.0);
    let bar_w = ((w - 4) as f32 * frac).round() as i32;
    canvas.fill_rect(2, h - 6, w - 4, 4, [24, 30, 44]);
    if bar_w > 0 {
        canvas.fill_rect(2, h - 6, bar_w, 4, accent);
    }

    hitboxes
}

/// Minimal `0x00RRGGBB` pixel canvas for the lightweight host approval overlay.
struct PixelCanvas<'a> {
    buf: &'a mut [u32],
    width: u32,
    height: u32,
}

#[inline]
const fn pack_rgb(rgb: [u8; 3]) -> u32 {
    ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | (rgb[2] as u32)
}

impl<'a> PixelCanvas<'a> {
    fn new(buf: &'a mut [u32], width: u32, height: u32) -> Self {
        Self { buf, width, height }
    }

    fn clear(&mut self, rgb: [u8; 3]) {
        self.buf.fill(pack_rgb(rgb));
    }

    #[inline]
    fn set_px(&mut self, x: i32, y: i32, rgb: [u8; 3]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = y as usize * self.width as usize + x as usize;
        if let Some(slot) = self.buf.get_mut(idx) {
            *slot = pack_rgb(rgb);
        }
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
        if alpha == 0 || x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        if alpha == 255 {
            self.set_px(x, y, rgb);
            return;
        }
        let idx = y as usize * self.width as usize + x as usize;
        let Some(slot) = self.buf.get_mut(idx) else {
            return;
        };
        let bg = *slot;
        let br = (bg >> 16) & 0xFF;
        let bgc = (bg >> 8) & 0xFF;
        let bb = bg & 0xFF;
        let a = u32::from(alpha);
        let inv = 255 - a;
        let r = (u32::from(rgb[0]) * a + br * inv) / 255;
        let g = (u32::from(rgb[1]) * a + bgc * inv) / 255;
        let b = (u32::from(rgb[2]) * a + bb * inv) / 255;
        *slot = (r << 16) | (g << 8) | b;
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3]) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).min(self.width as i32).max(0) as usize;
        let y1 = (y + h).min(self.height as i32).max(0) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let color = pack_rgb(rgb);
        let stride = self.width as usize;
        for row in y0..y1 {
            let start = row * stride + x0;
            let end = row * stride + x1;
            self.buf[start..end].fill(color);
        }
    }

    fn fill_rect_alpha(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3], alpha: u8) {
        if w <= 0 || h <= 0 || alpha == 0 {
            return;
        }
        if alpha == 255 {
            self.fill_rect(x, y, w, h, rgb);
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_px(px, py, rgb, alpha);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        radius: i32,
        rgb: [u8; 3],
        alpha: u8,
    ) {
        if w <= 0 || h <= 0 || alpha == 0 {
            return;
        }
        let r = radius.min(w / 2).min(h / 2).max(0);
        if r == 0 {
            self.fill_rect_alpha(x, y, w, h, rgb, alpha);
            return;
        }
        self.fill_rect_alpha(x + r, y, w - 2 * r, r, rgb, alpha);
        self.fill_rect_alpha(x, y + r, w, h - 2 * r, rgb, alpha);
        self.fill_rect_alpha(x + r, y + h - r, w - 2 * r, r, rgb, alpha);

        let r2 = r * r;
        for dy in 0..r {
            let oy = r - dy;
            for dx in 0..r {
                let ox = r - dx;
                if ox * ox + oy * oy <= r2 {
                    self.blend_px(x + dx, y + dy, rgb, alpha);
                    self.blend_px(x + w - 1 - dx, y + dy, rgb, alpha);
                    self.blend_px(x + dx, y + h - 1 - dy, rgb, alpha);
                    self.blend_px(x + w - 1 - dx, y + h - 1 - dy, rgb, alpha);
                }
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3], alpha: u8) {
        if w <= 1 || h <= 1 {
            return;
        }
        self.fill_rect_alpha(x, y, w, 1, rgb, alpha);
        self.fill_rect_alpha(x, y + h - 1, w, 1, rgb, alpha);
        self.fill_rect_alpha(x, y + 1, 1, h - 2, rgb, alpha);
        self.fill_rect_alpha(x + w - 1, y + 1, 1, h - 2, rgb, alpha);
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, rgb: [u8; 3], alpha: u8) {
        let r_ceil = radius.ceil() as i32 + 1;
        let ix = cx.round() as i32;
        let iy = cy.round() as i32;
        for dy in -r_ceil..=r_ceil {
            for dx in -r_ceil..=r_ceil {
                let d = ((ix + dx) as f32 - cx).hypot((iy + dy) as f32 - cy);
                if d <= radius + 0.8 {
                    let cov = (radius + 0.8 - d).clamp(0.0, 1.0);
                    self.blend_px(ix + dx, iy + dy, rgb, (alpha as f32 * cov) as u8);
                }
            }
        }
    }

    fn text_width(text: &str, scale: i32) -> i32 {
        let count = text.chars().count() as i32;
        if count == 0 {
            0
        } else {
            count * (6 * scale) - scale
        }
    }

    fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, rgb: [u8; 3], max_x: i32) {
        let scale = scale.max(1);
        let mut cx = x;
        let advance = 6 * scale;
        for ch in text.chars() {
            if cx + 5 * scale > max_x {
                break;
            }
            let glyph = glyph_5x7(ch);
            for (row_idx, &bits) in glyph.iter().enumerate() {
                if bits == 0 {
                    continue;
                }
                let py = y + row_idx as i32 * scale;
                for col in 0..5 {
                    if (bits >> (4 - col)) & 1 == 1 {
                        self.fill_rect(cx + col * scale, py, scale, scale, rgb);
                    }
                }
            }
            cx += advance;
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x0A, 0x04, 0x1F, 0x04, 0x0A, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        ';' => [0x00, 0x0C, 0x0C, 0x00, 0x04, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '`' => [0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x08, 0x1E, 0x08, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x11],
        'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1E, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        '…' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x15, 0x00],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x00, 0x04, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbox_core::MountSpec;

    #[test]
    fn prompt_card_renders_and_exposes_buttons_including_cow_downgrade() {
        let spec = AccessPromptSpec {
            request_id: "deadbeef".into(),
            session_id: "s-123456".into(),
            reason: "Open project workspace directory with network access".into(),
            net: true,
            mounts: vec![MountSpec::new("/tmp/workspace-profile", MountMode::Rw).unwrap()],
            type_file: None,
            timeout_secs: 60,
        };
        let h = compute_card_height(&spec);
        let mut buf = vec![0u32; (CARD_W * h) as usize];
        let mut canvas = PixelCanvas::new(&mut buf, CARD_W, h);
        let hits = draw_prompt_card(&mut canvas, &spec, (0, 0), true, 59, 600, 60_000);
        assert!(hits.iter().any(|b| b.action == PromptAction::Cancel));
        assert!(hits.iter().any(|b| b.action == PromptAction::Deny));
        assert!(hits.iter().any(|b| b.action == PromptAction::Allow));
        assert!(hits.iter().any(|b| b.action == PromptAction::AllowCow));
        assert!(buf.iter().any(|&px| px != 0));
    }

    #[test]
    fn prompt_actions_map_cancel_deny_and_arming_guard() {
        assert_eq!(
            decision_for_action(PromptAction::Cancel, false),
            Some(AccessPromptDecision::Cancel)
        );
        assert_eq!(
            decision_for_action(PromptAction::Deny, false),
            Some(AccessPromptDecision::Deny)
        );
        assert_eq!(decision_for_action(PromptAction::Allow, false), None);
        assert_eq!(decision_for_action(PromptAction::AllowCow, false), None);
        assert_eq!(
            decision_for_action(PromptAction::Allow, true),
            Some(AccessPromptDecision::Allow)
        );
        assert_eq!(
            decision_for_action(PromptAction::AllowCow, true),
            Some(AccessPromptDecision::AllowCow)
        );
    }

    #[test]
    fn xkb_keymap_decodes_non_qwerty_layouts_and_blocks_enter_on_rw() {
        // QWERTZ layout: evdev 21 (<AD06>, keycode 29) is 'z', evdev 44 (<AB01>, keycode 52) is 'y'.
        let qwertz = r#"
xkb_keymap {
xkb_keycodes "evdev" {
    <ESC> = 9;
    <AD01> = 24;
    <AD06> = 29;
    <RTRN> = 36;
    <AB01> = 52;
    <AB03> = 54;
    <AB06> = 57;
    <KPEN> = 104;
};
xkb_symbols "pc+de" {
    key <ESC>  { [ Escape ] };
    key <RTRN> { [ Return ] };
    key <KPEN> { [ KP_Enter ] };
    key <AD01> { [ q, Q ] };
    key <AD06> {
        type= "ALPHABETIC",
        symbols[Group1]= [ z, Z ],
        symbols[Group2]= [ f, F ]
    };
    key <AB01> { [ y, Y ] };
    key <AB03> { [ c, C ] };
    key <AB06> { [ n, N ] };
};
};
"#;
        let km = XkbKeymap::parse(qwertz);

        // On QWERTZ, evdev 21 ('z' in group 0, 'f' in group 1) must NOT approve.
        assert_eq!(km.keysym_for_evdev(21, 0), Some("z"));
        assert_eq!(km.keysym_for_evdev(21, 1), Some("f"));
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(21, 0).unwrap(), true, true),
            None
        );
        // Evdev 44 ('y') approves when armed, blocked when unarmed.
        assert_eq!(km.keysym_for_evdev(44, 0), Some("y"));
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(44, 0).unwrap(), true, false),
            None
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(44, 0).unwrap(), true, true),
            Some(AccessPromptDecision::Allow)
        );

        // Escape, n, q work immediately even before arming.
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(1, 0).unwrap(), true, false),
            Some(AccessPromptDecision::Deny)
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(49, 0).unwrap(), false, false),
            Some(AccessPromptDecision::Deny)
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(16, 0).unwrap(), true, false),
            Some(AccessPromptDecision::Cancel)
        );

        // Bare Enter / KP_Enter approves RO/COW when armed, but NEVER approves RW.
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(28, 0).unwrap(), false, true),
            Some(AccessPromptDecision::Allow)
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(96, 0).unwrap(), false, true),
            Some(AccessPromptDecision::Allow)
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(28, 0).unwrap(), true, true),
            None
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(96, 0).unwrap(), true, true),
            None
        );

        // 'c' downgrades to COW only when RW is requested and armed.
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(46, 0).unwrap(), false, true),
            None
        );
        assert_eq!(
            decision_for_keysym(km.keysym_for_evdev(46, 0).unwrap(), true, true),
            Some(AccessPromptDecision::AllowCow)
        );
    }

    #[test]
    fn prompt_card_handles_remapped_target_height_and_arming_state() {
        let mut mount = MountSpec::new("/tmp/source-dir", MountMode::Ro).unwrap();
        mount.target = std::path::PathBuf::from("/tmp/remapped-target");
        let spec = AccessPromptSpec {
            request_id: "deadbeef".into(),
            session_id: "s-123456".into(),
            reason: "Remapped target test".into(),
            net: false,
            mounts: vec![mount],
            type_file: None,
            timeout_secs: 60,
        };
        let app = PromptApp::new(spec.clone());
        // Must not be armed before first frame is presented.
        assert!(!app.is_armed());
        let h = compute_card_height(&spec);
        let mut buf = vec![0u32; (CARD_W * h) as usize];
        let mut canvas = PixelCanvas::new(&mut buf, CARD_W, h);
        let hits = draw_prompt_card(&mut canvas, &spec, (0, 0), false, 60, 0, 60_000);
        assert!(hits.iter().any(|b| b.action == PromptAction::Allow));
    }
}
