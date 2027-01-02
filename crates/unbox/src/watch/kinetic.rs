//! Kinetic visual overlays: fading pointer comet trail, expanding click ripples,
//! active drag vectors, scroll bursts, changed-region corner glow, and crisp
//! vector pointer cursor rendered via `egui::Painter`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, pos2};

use super::camera::ViewportRect;

const MAX_TRAIL_NODES: usize = 48;
const MAX_RIPPLES: usize = 32;
const MAX_SCROLLS: usize = 32;
const TRAIL_TTL: Duration = Duration::from_millis(650);
const RIPPLE_DURATION: Duration = Duration::from_millis(720);
const SCROLL_DURATION: Duration = Duration::from_millis(550);
const REGION_DURATION: Duration = Duration::from_millis(850);
const KEY_PULSE_DURATION: Duration = Duration::from_millis(420);
const MAX_ACTIVE_DRAG_DURATION: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy)]
struct TrailNode {
    x: f32,
    y: f32,
    at: Instant,
    dragging: bool,
}

#[derive(Debug, Clone, Copy)]
struct ClickRipple {
    x: f32,
    y: f32,
    button: u8,
    born_at: Instant,
    duration: Duration,
    max_radius: f32,
}

#[derive(Debug, Clone, Copy)]
struct ActiveDrag {
    from_x: f32,
    from_y: f32,
    to_x: f32,
    to_y: f32,
    started_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct ScrollPulse {
    x: f32,
    y: f32,
    dx: i32,
    dy: i32,
    born_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct RegionPulse {
    rect: [f32; 4],
    color: [u8; 3],
    born_at: Instant,
    duration: Duration,
}

#[derive(Debug, Clone, Copy)]
struct KeyPulse {
    x: f32,
    y: f32,
    color: [u8; 3],
    born_at: Instant,
}

pub struct KineticOverlay {
    cursor_x: f32,
    cursor_y: f32,
    target_x: f32,
    target_y: f32,
    initialized: bool,
    trail: VecDeque<TrailNode>,
    ripples: Vec<ClickRipple>,
    active_drag: Option<ActiveDrag>,
    scrolls: Vec<ScrollPulse>,
    regions: Vec<RegionPulse>,
    key_pulses: Vec<KeyPulse>,
}

impl Default for KineticOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl KineticOverlay {
    pub fn new() -> Self {
        Self {
            cursor_x: 0.0,
            cursor_y: 0.0,
            target_x: 0.0,
            target_y: 0.0,
            initialized: false,
            trail: VecDeque::with_capacity(MAX_TRAIL_NODES),
            ripples: Vec::new(),
            active_drag: None,
            scrolls: Vec::new(),
            regions: Vec::new(),
            key_pulses: Vec::new(),
        }
    }

    pub fn reset(&mut self, pointer: [i32; 2]) {
        self.cursor_x = pointer[0] as f32;
        self.cursor_y = pointer[1] as f32;
        self.target_x = self.cursor_x;
        self.target_y = self.cursor_y;
        self.initialized = true;
        self.trail.clear();
        self.ripples.clear();
        self.active_drag = None;
        self.scrolls.clear();
        self.regions.clear();
        self.key_pulses.clear();
    }

    pub fn set_pointer(&mut self, x: i32, y: i32, now: Instant) {
        let fx = x as f32;
        let fy = y as f32;
        if !self.initialized {
            self.cursor_x = fx;
            self.cursor_y = fy;
            self.target_x = fx;
            self.target_y = fy;
            self.initialized = true;
            return;
        }
        let moved = (fx - self.target_x).hypot(fy - self.target_y);
        if moved < 0.5 {
            return;
        }
        let dragging = self.active_drag.is_some();
        if moved > 24.0 {
            let steps = ((moved / 24.0).ceil() as usize).clamp(2, 10);
            for i in 1..steps {
                let t = i as f32 / steps as f32;
                self.push_trail(
                    self.target_x + (fx - self.target_x) * t,
                    self.target_y + (fy - self.target_y) * t,
                    now,
                    dragging,
                );
            }
        }
        self.target_x = fx;
        self.target_y = fy;
        self.push_trail(fx, fy, now, dragging);
    }

    pub fn on_click(&mut self, x: i32, y: i32, button: u8, count: u32, now: Instant) {
        self.set_pointer(x, y, now);
        let fx = x as f32;
        let fy = y as f32;
        let waves = count.clamp(1, 3);
        for i in 0..waves {
            let stagger = Duration::from_millis(u64::from(i) * 85);
            self.push_ripple(ClickRipple {
                x: fx,
                y: fy,
                button,
                born_at: now + stagger,
                duration: RIPPLE_DURATION,
                max_radius: 40.0 + i as f32 * 10.0,
            });
        }
        if waves == 1 {
            self.push_ripple(ClickRipple {
                x: fx,
                y: fy,
                button,
                born_at: now + Duration::from_millis(55),
                duration: Duration::from_millis(520),
                max_radius: 26.0,
            });
        }
    }

    pub fn on_drag_start(
        &mut self,
        x: i32,
        y: i32,
        to_x: i32,
        to_y: i32,
        button: u8,
        now: Instant,
    ) {
        self.set_pointer(x, y, now);
        self.active_drag = Some(ActiveDrag {
            from_x: x as f32,
            from_y: y as f32,
            to_x: to_x as f32,
            to_y: to_y as f32,
            started_at: now,
        });
        self.push_ripple(ClickRipple {
            x: x as f32,
            y: y as f32,
            button,
            born_at: now,
            duration: Duration::from_millis(580),
            max_radius: 32.0,
        });
    }

    pub fn on_drag_end(&mut self, to: [i32; 2], button: u8, now: Instant) {
        self.set_pointer(to[0], to[1], now);
        self.active_drag = None;
        self.push_ripple(ClickRipple {
            x: to[0] as f32,
            y: to[1] as f32,
            button,
            born_at: now,
            duration: Duration::from_millis(540),
            max_radius: 28.0,
        });
    }

    pub fn on_scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32, now: Instant) {
        self.set_pointer(x, y, now);
        if self.scrolls.len() >= MAX_SCROLLS {
            self.scrolls.remove(0);
        }
        self.scrolls.push(ScrollPulse {
            x: x as f32,
            y: y as f32,
            dx,
            dy,
            born_at: now,
        });
    }

    pub fn on_region(&mut self, bbox: [u32; 4], is_popup: bool, now: Instant) {
        if bbox[2] == 0 || bbox[3] == 0 {
            return;
        }
        let color = if is_popup {
            [168, 85, 247]
        } else {
            [0, 229, 255]
        };
        self.regions.push(RegionPulse {
            rect: [
                bbox[0] as f32,
                bbox[1] as f32,
                bbox[2] as f32,
                bbox[3] as f32,
            ],
            color,
            born_at: now,
            duration: REGION_DURATION,
        });
        if self.regions.len() > 8 {
            self.regions.remove(0);
        }
    }

    pub fn on_key_activity(&mut self, is_hotkey: bool, now: Instant) {
        if !self.initialized {
            return;
        }
        let color = if is_hotkey {
            [244, 114, 182]
        } else {
            [52, 211, 153]
        };
        self.key_pulses.push(KeyPulse {
            x: self.target_x,
            y: self.target_y,
            color,
            born_at: now,
        });
        if self.key_pulses.len() > 8 {
            self.key_pulses.remove(0);
        }
    }

    pub fn step(&mut self, dt_secs: f32, now: Instant) {
        let dt = dt_secs.clamp(0.001, 0.05);
        if self.initialized {
            let alpha = 1.0 - (-26.0 * dt).exp();
            self.cursor_x += (self.target_x - self.cursor_x) * alpha;
            self.cursor_y += (self.target_y - self.cursor_y) * alpha;
        }

        while let Some(front) = self.trail.front() {
            if now.saturating_duration_since(front.at) > TRAIL_TTL {
                self.trail.pop_front();
            } else {
                break;
            }
        }
        self.ripples
            .retain(|r| now < r.born_at || now.saturating_duration_since(r.born_at) < r.duration);
        self.scrolls
            .retain(|s| now.saturating_duration_since(s.born_at) < SCROLL_DURATION);
        self.regions
            .retain(|r| now.saturating_duration_since(r.born_at) < r.duration);
        self.key_pulses
            .retain(|k| now.saturating_duration_since(k.born_at) < KEY_PULSE_DURATION);
        if let Some(drag) = self.active_drag
            && now.saturating_duration_since(drag.started_at) >= MAX_ACTIVE_DRAG_DURATION
        {
            self.active_drag = None;
        }
    }

    pub fn is_animating(&self) -> bool {
        let cursor_moving =
            (self.target_x - self.cursor_x).abs() + (self.target_y - self.cursor_y).abs() > 0.3;
        cursor_moving
            || !self.trail.is_empty()
            || !self.ripples.is_empty()
            || self.active_drag.is_some()
            || !self.scrolls.is_empty()
            || !self.regions.is_empty()
            || !self.key_pulses.is_empty()
    }

    /// Paint crisp vector kinetic overlays clipped cleanly to `canvas_rect`.
    pub fn paint(
        &self,
        painter: &Painter,
        canvas_rect: Rect,
        viewport: ViewportRect,
        show_trails: bool,
        now: Instant,
    ) {
        if canvas_rect.width() < 4.0
            || canvas_rect.height() < 4.0
            || viewport.w <= 0.0
            || viewport.h <= 0.0
        {
            return;
        }
        let painter = painter.with_clip_rect(canvas_rect);
        let sx = canvas_rect.width() / viewport.w;
        let sy = canvas_rect.height() / viewport.h;
        let scale = sx.min(sy);
        let to_screen = |dx: f32, dy: f32| -> Pos2 {
            pos2(
                canvas_rect.min.x + (dx - viewport.x) * sx,
                canvas_rect.min.y + (dy - viewport.y) * sy,
            )
        };

        if show_trails {
            // 1. Changed-box / popup corner-bracket glow pulses
            for reg in &self.regions {
                let t = now.saturating_duration_since(reg.born_at).as_secs_f32()
                    / reg.duration.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let alpha = ((1.0 - t).powi(2) * 215.0) as u8;
                let p0 = to_screen(reg.rect[0], reg.rect[1]);
                let p1 = to_screen(reg.rect[0] + reg.rect[2], reg.rect[1] + reg.rect[3]);
                paint_corner_brackets(&painter, p0, p1, rgba(reg.color, alpha));
            }

            // 2. Active drag vector line + ghost destination marker
            if let Some(drag) = self.active_drag {
                let from = to_screen(drag.from_x, drag.from_y);
                let curr = to_screen(self.cursor_x, self.cursor_y);
                let dest = to_screen(drag.to_x, drag.to_y);
                let phase =
                    (now.saturating_duration_since(drag.started_at).as_secs_f32() * 24.0) % 12.0;
                paint_dashed_line(
                    &painter,
                    from,
                    curr,
                    Stroke::new(2.0, rgba([245, 158, 11], 220)),
                    phase,
                );
                painter.circle_stroke(
                    dest,
                    (8.0 * scale).clamp(4.0, 14.0),
                    Stroke::new(1.5, rgba([236, 72, 153], 170)),
                );
                painter.circle_filled(
                    from,
                    (3.5 * scale).clamp(2.0, 6.0),
                    rgba([245, 158, 11], 225),
                );
            }

            // 3. Fading pointer motion comet trail
            if self.trail.len() >= 2 {
                for i in 1..self.trail.len() {
                    let prev = self.trail[i - 1];
                    let curr = self.trail[i];
                    let age = now.saturating_duration_since(curr.at).as_secs_f32()
                        / TRAIL_TTL.as_secs_f32();
                    if age >= 1.0 {
                        continue;
                    }
                    let life = (1.0 - age).powf(1.6);
                    let pos_frac = i as f32 / self.trail.len() as f32;
                    let p0 = to_screen(prev.x, prev.y);
                    let p1 = to_screen(curr.x, curr.y);
                    let rgb = if curr.dragging {
                        lerp_rgb([236, 72, 153], [251, 191, 36], pos_frac)
                    } else {
                        lerp_rgb([59, 130, 246], [0, 245, 212], pos_frac)
                    };
                    let width = ((1.8 + 4.4 * pos_frac) * scale.clamp(0.5, 1.5)).clamp(1.2, 7.0);
                    let alpha = (life * (65.0 + 175.0 * pos_frac)) as u8;
                    let col = rgba(rgb, alpha);
                    painter.line_segment([p0, p1], Stroke::new(width, col));
                    painter.circle_filled(p1, width * 0.5, col);
                }
            }

            // 4. Expanding click ripples
            for ripple in &self.ripples {
                if now < ripple.born_at {
                    continue;
                }
                let t = now.saturating_duration_since(ripple.born_at).as_secs_f32()
                    / ripple.duration.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let ease = 1.0 - (1.0 - t).powi(3);
                let radius = (4.0 + ripple.max_radius * ease) * scale.clamp(0.4, 1.8);
                let alpha = ((1.0 - t).powi(2) * 245.0) as u8;
                let rgb = match ripple.button {
                    1 => [0, 245, 212],
                    3 => [255, 183, 3],
                    2 => [168, 85, 247],
                    _ => [96, 165, 250],
                };
                let center = to_screen(ripple.x, ripple.y);
                let thickness = (2.4 * (1.0 - t * 0.5) * scale.clamp(0.6, 1.5)).max(1.1);
                painter.circle_stroke(center, radius, Stroke::new(thickness, rgba(rgb, alpha)));
                if t < 0.25 {
                    let flash_alpha = ((1.0 - t / 0.25) * 110.0) as u8;
                    painter.circle_filled(center, (radius * 0.45).max(2.0), rgba(rgb, flash_alpha));
                }
            }

            // 5. Scroll directional pulses
            for scroll in &self.scrolls {
                let t = now.saturating_duration_since(scroll.born_at).as_secs_f32()
                    / SCROLL_DURATION.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let origin = to_screen(scroll.x, scroll.y);
                let drift = (6.0 + 26.0 * t) * scale.clamp(0.45, 1.6);
                let pt = pos2(
                    origin.x + (scroll.dx as f32).signum() * drift,
                    origin.y + (scroll.dy as f32).signum() * drift,
                );
                let alpha = ((1.0 - t).powi(2) * 235.0) as u8;
                painter.circle_filled(
                    pt,
                    (3.4 * scale).clamp(1.8, 5.0),
                    rgba([56, 189, 248], alpha),
                );
            }

            // 6. Key/hotkey activity cursor halo
            for kp in &self.key_pulses {
                let t = now.saturating_duration_since(kp.born_at).as_secs_f32()
                    / KEY_PULSE_DURATION.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let center = to_screen(kp.x, kp.y);
                let radius = (8.0 + 18.0 * t) * scale.clamp(0.4, 1.6);
                let alpha = ((1.0 - t).powi(2) * 195.0) as u8;
                painter.circle_stroke(center, radius, Stroke::new(1.5, rgba(kp.color, alpha)));
            }
        }

        // 7. Crisp vector cursor arrow with cyan hotspot tip
        if self.initialized {
            let tip = to_screen(self.cursor_x, self.cursor_y);
            paint_cursor_arrow(&painter, tip);
        }
    }

    fn push_trail(&mut self, x: f32, y: f32, at: Instant, dragging: bool) {
        if self.trail.len() >= MAX_TRAIL_NODES {
            self.trail.pop_front();
        }
        self.trail.push_back(TrailNode { x, y, at, dragging });
    }

    fn push_ripple(&mut self, ripple: ClickRipple) {
        if self.ripples.len() >= MAX_RIPPLES {
            self.ripples.remove(0);
        }
        self.ripples.push(ripple);
    }
}

#[inline]
fn rgba(rgb: [u8; 3], alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], alpha)
}

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t) as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t) as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t) as u8,
    ]
}

fn paint_corner_brackets(painter: &Painter, p0: Pos2, p1: Pos2, color: Color32) {
    let w = (p1.x - p0.x).max(1.0);
    let h = (p1.y - p0.y).max(1.0);
    let arm = (w.min(h) * 0.25).clamp(5.0, 20.0).min(w).min(h);
    let stroke = Stroke::new(2.0, color);

    // Top-left
    painter.line_segment([p0, pos2(p0.x + arm, p0.y)], stroke);
    painter.line_segment([p0, pos2(p0.x, p0.y + arm)], stroke);
    // Top-right
    painter.line_segment([pos2(p1.x, p0.y), pos2(p1.x - arm, p0.y)], stroke);
    painter.line_segment([pos2(p1.x, p0.y), pos2(p1.x, p0.y + arm)], stroke);
    // Bottom-left
    painter.line_segment([pos2(p0.x, p1.y), pos2(p0.x + arm, p1.y)], stroke);
    painter.line_segment([pos2(p0.x, p1.y), pos2(p0.x, p1.y - arm)], stroke);
    // Bottom-right
    painter.line_segment([p1, pos2(p1.x - arm, p1.y)], stroke);
    painter.line_segment([p1, pos2(p1.x, p1.y - arm)], stroke);
}

fn paint_dashed_line(painter: &Painter, from: Pos2, to: Pos2, stroke: Stroke, phase: f32) {
    let delta = to - from;
    let dist = delta.length();
    if dist < 1.0 {
        return;
    }
    let dir = delta / dist;
    let dash = 7.0;
    let period = 12.0;
    let mut pos = -(phase % period);
    while pos < dist {
        let a = pos.max(0.0);
        let b = (pos + dash).min(dist);
        if b > a {
            painter.line_segment([from + dir * a, from + dir * b], stroke);
        }
        pos += period;
    }
}

fn paint_cursor_arrow(painter: &Painter, tip: Pos2) {
    let outline = Stroke::new(1.5, Color32::from_rgb(10, 14, 22));
    // Split the concave arrow into two convex triangles for clean GPU rasterization.
    let p_tip = tip;
    let p_left = pos2(tip.x, tip.y + 15.0);
    let p_notch = pos2(tip.x + 4.2, tip.y + 11.2);
    let p_right = pos2(tip.x + 10.5, tip.y + 10.5);
    let p_tail_l = pos2(tip.x + 6.8, tip.y + 16.5);
    let p_tail_r = pos2(tip.x + 9.2, tip.y + 15.5);

    painter.add(Shape::convex_polygon(
        vec![p_tip, p_left, p_notch],
        Color32::WHITE,
        Stroke::NONE,
    ));
    painter.add(Shape::convex_polygon(
        vec![p_tip, p_notch, p_right],
        Color32::WHITE,
        Stroke::NONE,
    ));
    painter.add(Shape::convex_polygon(
        vec![p_notch, p_tail_l, p_tail_r, pos2(tip.x + 6.5, tip.y + 10.8)],
        Color32::WHITE,
        Stroke::NONE,
    ));

    // Crisp perimeter outline
    let border = [
        p_tip,
        p_left,
        p_notch,
        p_tail_l,
        p_tail_r,
        pos2(tip.x + 6.5, tip.y + 10.8),
        p_right,
        p_tip,
    ];
    for seg in border.windows(2) {
        painter.line_segment([seg[0], seg[1]], outline);
    }

    // Bright cyan-mint hotspot dot at tip
    painter.circle_filled(p_tip, 1.8, Color32::from_rgb(0, 245, 212));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinetic_overlay_tracks_trails_ripples_and_settles_to_idle() {
        let t0 = Instant::now();
        let mut overlay = KineticOverlay::new();
        overlay.reset([20, 20]);
        overlay.set_pointer(120, 100, t0);
        overlay.on_click(120, 100, 1, 1, t0);
        overlay.on_region([90, 80, 60, 40], false, t0);
        overlay.step(0.05, t0 + Duration::from_millis(80));
        assert!(overlay.is_animating());

        let t_later = t0 + Duration::from_secs(2);
        for _ in 0..30 {
            overlay.step(0.05, t_later);
        }
        assert!(!overlay.is_animating());
    }

    #[test]
    fn kinetic_overlay_caps_ripples_and_scrolls_without_step() {
        let t0 = Instant::now();
        let mut overlay = KineticOverlay::new();
        overlay.reset([20, 20]);
        for i in 0..100 {
            overlay.on_click(20 + i, 20, 1, 3, t0);
            overlay.on_scroll(20 + i, 20, 0, -1, t0);
        }
        assert!(overlay.ripples.len() <= MAX_RIPPLES);
        assert!(overlay.scrolls.len() <= MAX_SCROLLS);
    }

    #[test]
    fn kinetic_overlay_expires_stale_active_drag() {
        let t0 = Instant::now();
        let mut overlay = KineticOverlay::new();
        overlay.reset([20, 20]);
        overlay.on_drag_start(20, 20, 200, 120, 1, t0);
        assert!(overlay.is_animating());

        overlay.step(0.05, t0 + Duration::from_secs(2));
        assert!(overlay.active_drag.is_some());

        overlay.step(
            0.05,
            t0 + MAX_ACTIVE_DRAG_DURATION + Duration::from_millis(10),
        );
        assert!(overlay.active_drag.is_none());
        assert!(!overlay.is_animating());
    }
}
