//! Always-on-top native Linux desktop approval overlay (`unbox internal-prompt`)
//! for human-approved runtime access requests.
//!
//! Runs strictly on the host desktop (`WAYLAND_DISPLAY` / `DISPLAY`) outside
//! UnBox's headless compositor so sandboxed apps and MCP input tools can never
//! see, focus, or click the prompt. Includes a 500ms arming cooldown before
//! Allow buttons activate to prevent accidental keypress/clickjacking approval,
//! and auto-denies on timeout or window close.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use unbox_core::{AccessPromptDecision, AccessPromptResult, AccessPromptSpec, MountMode};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId, WindowLevel};

use crate::watch::gui_ui::PixelCanvas;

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
            last_render: now - Duration::from_secs(1),
            decision: None,
        }
    }

    fn is_armed(&self) -> bool {
        self.opened_at.elapsed() >= Duration::from_millis(ARMING_MS)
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
        let _ = buffer.present();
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
                        if self.is_armed() {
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
    let mounts_h = if spec.mounts.is_empty() {
        0
    } else {
        26 + (spec.mounts.len() as u32) * 44
    };
    let reason_h = 30 + reason_lines * 18 + 14;
    // header (52) + padding (18) + capabilities + reason + footer buttons (72) + progress (6)
    (52 + 18 + net_h + mounts_h + 14 + reason_h + 76).clamp(280, 680)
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
    } else if spec.net {
        [251, 191, 36] // amber for outbound net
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
            canvas.fill_rounded_rect(pad, y, inner_w, 38, 6, [22, 27, 40], 255);
            canvas.stroke_rect(pad, y, inner_w, 38, border_rgb, 140);
            canvas.fill_rounded_rect(pad + 8, y + 8, 48, 22, 4, badge_bg, 255);
            let bw = PixelCanvas::text_width(badge, 2);
            canvas.draw_text(pad + 8 + (48 - bw) / 2, y + 12, badge, 2, badge_fg, w);

            let display_path = truncate_path_mid(&m.source.display().to_string(), 42);
            canvas.draw_text(
                pad + 66,
                y + 6,
                &display_path,
                2,
                [241, 245, 249],
                w - pad - 8,
            );
            canvas.draw_text(pad + 66, y + 25, note, 1, [148, 163, 184], w - pad - 8);
            y += 44;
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
}
