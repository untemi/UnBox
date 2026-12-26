//! Kinetic visual overlays: fading pointer comet trail, expanding click ripples,
//! active drag vectors, scroll bursts, changed-region corner glow, and crisp
//! pointer cursor composited in pure Rust onto the preview framebuffer.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use image::{Rgba, RgbaImage};

use super::camera::ViewportRect;
use super::gui_ui::PixelCanvas;

trait BlendTarget {
    fn target_size(&self) -> (u32, u32);
    fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8);
}

impl BlendTarget for RgbaImage {
    fn target_size(&self) -> (u32, u32) {
        (self.width(), self.height())
    }

    fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
        if alpha == 0 || x < 0 || y < 0 || x >= self.width() as i32 || y >= self.height() as i32 {
            return;
        }
        let dst = self.get_pixel_mut(x as u32, y as u32);
        let a = u32::from(alpha);
        let inv = 255 - a;
        dst[0] = ((u32::from(rgb[0]) * a + u32::from(dst[0]) * inv) / 255) as u8;
        dst[1] = ((u32::from(rgb[1]) * a + u32::from(dst[1]) * inv) / 255) as u8;
        dst[2] = ((u32::from(rgb[2]) * a + u32::from(dst[2]) * inv) / 255) as u8;
        dst[3] = 255;
    }
}

struct ClippedCanvas<'a, 'b> {
    canvas: &'a mut PixelCanvas<'b>,
    ox: i32,
    oy: i32,
    w: u32,
    h: u32,
}

impl BlendTarget for ClippedCanvas<'_, '_> {
    fn target_size(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        self.canvas.blend_px(self.ox + x, self.oy + y, rgb, alpha);
    }
}

const MAX_TRAIL_NODES: usize = 48;
const TRAIL_TTL: Duration = Duration::from_millis(650);
const RIPPLE_DURATION: Duration = Duration::from_millis(720);
const SCROLL_DURATION: Duration = Duration::from_millis(550);
const REGION_DURATION: Duration = Duration::from_millis(850);
const KEY_PULSE_DURATION: Duration = Duration::from_millis(420);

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
        // Insert intermediate breadcrumb points on fast teleports so the comet
        // tail reads as a continuous kinetic streak instead of disconnected dots.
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
            self.ripples.push(ClickRipple {
                x: fx,
                y: fy,
                button,
                born_at: now + stagger,
                duration: RIPPLE_DURATION,
                max_radius: 40.0 + i as f32 * 10.0,
            });
        }
        // Subtle crisp inner flash ring on single click
        if waves == 1 {
            self.ripples.push(ClickRipple {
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
        self.ripples.push(ClickRipple {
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
        self.ripples.push(ClickRipple {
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
            [168, 85, 247] // vivid violet for popup open
        } else {
            [0, 229, 255] // electric cyan for changed region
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
            [244, 114, 182] // pink/magenta for hotkeys
        } else {
            [52, 211, 153] // emerald for typing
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

    /// Composite active kinetic overlays directly onto an `RgbaImage` (TUI path).
    pub fn composite_onto(
        &self,
        dst: &mut RgbaImage,
        viewport: ViewportRect,
        show_trails: bool,
        now: Instant,
    ) {
        self.composite_into(dst, viewport, show_trails, now);
    }

    /// Composite active kinetic overlays directly onto a `PixelCanvas` viewport
    /// rectangle with zero intermediate image allocation (native GUI fast path).
    #[allow(clippy::too_many_arguments)]
    pub fn composite_onto_canvas(
        &self,
        canvas: &mut PixelCanvas<'_>,
        dst_x: i32,
        dst_y: i32,
        w: u32,
        h: u32,
        viewport: ViewportRect,
        show_trails: bool,
        now: Instant,
    ) {
        let mut clipped = ClippedCanvas {
            canvas,
            ox: dst_x,
            oy: dst_y,
            w,
            h,
        };
        self.composite_into(&mut clipped, viewport, show_trails, now);
    }

    fn composite_into<T: BlendTarget>(
        &self,
        dst: &mut T,
        viewport: ViewportRect,
        show_trails: bool,
        now: Instant,
    ) {
        let (dw, dh) = dst.target_size();
        let out_w = dw as f32;
        let out_h = dh as f32;
        if out_w < 4.0 || out_h < 4.0 || viewport.w <= 0.0 || viewport.h <= 0.0 {
            return;
        }
        let sx = out_w / viewport.w;
        let sy = out_h / viewport.h;
        let scale = sx.min(sy);
        let to_canvas =
            |dx: f32, dy: f32| -> (f32, f32) { ((dx - viewport.x) * sx, (dy - viewport.y) * sy) };

        if show_trails {
            // 1. Changed-box / popup corner-bracket glow pulses
            for reg in &self.regions {
                let t = now.saturating_duration_since(reg.born_at).as_secs_f32()
                    / reg.duration.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let alpha = (1.0 - t).powi(2);
                let (x0, y0) = to_canvas(reg.rect[0], reg.rect[1]);
                let (x1, y1) = to_canvas(reg.rect[0] + reg.rect[2], reg.rect[1] + reg.rect[3]);
                draw_corner_brackets(dst, x0, y0, x1, y1, reg.color, (alpha * 210.0) as u8);
            }

            // 2. Active drag vector line + ghost destination marker
            if let Some(drag) = self.active_drag {
                let (fx, fy) = to_canvas(drag.from_x, drag.from_y);
                let (cx, cy) = to_canvas(self.cursor_x, self.cursor_y);
                let (tx, ty) = to_canvas(drag.to_x, drag.to_y);
                let phase =
                    (now.saturating_duration_since(drag.started_at).as_secs_f32() * 18.0) % 12.0;
                draw_dashed_line(dst, fx, fy, cx, cy, [245, 158, 11], 220, phase);
                draw_ring(
                    dst,
                    tx,
                    ty,
                    (8.0 * scale).clamp(3.0, 12.0),
                    [236, 72, 153],
                    150,
                    1.3,
                );
                draw_disc(
                    dst,
                    fx,
                    fy,
                    (3.5 * scale).clamp(1.5, 5.0),
                    [245, 158, 11],
                    220,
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
                    let (x0, y0) = to_canvas(prev.x, prev.y);
                    let (x1, y1) = to_canvas(curr.x, curr.y);
                    let color = if curr.dragging {
                        lerp_rgb([236, 72, 153], [251, 191, 36], pos_frac)
                    } else {
                        lerp_rgb([59, 130, 246], [0, 245, 212], pos_frac)
                    };
                    let radius = ((1.2 + 2.8 * pos_frac) * scale.clamp(0.45, 1.4)).clamp(0.8, 4.5);
                    let alpha = (life * (65.0 + 170.0 * pos_frac)) as u8;
                    draw_thick_segment(dst, x0, y0, x1, y1, radius, color, alpha);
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
                // Cubic ease-out expansion, quadratic fade-out
                let ease = 1.0 - (1.0 - t).powi(3);
                let radius = (4.0 + ripple.max_radius * ease) * scale.clamp(0.35, 1.8);
                let alpha = ((1.0 - t).powi(2) * 245.0) as u8;
                let color = match ripple.button {
                    1 => [0, 245, 212],  // left: bright cyan-mint
                    3 => [255, 183, 3],  // right: warm amber
                    2 => [168, 85, 247], // middle: violet
                    _ => [96, 165, 250], // extra: sky blue
                };
                let (cx, cy) = to_canvas(ripple.x, ripple.y);
                let thickness = (2.2 * (1.0 - t * 0.5) * scale.clamp(0.5, 1.5)).max(1.0);
                draw_ring(dst, cx, cy, radius, color, alpha, thickness);
                if t < 0.25 {
                    let flash_alpha = ((1.0 - t / 0.25) * 110.0) as u8;
                    draw_disc(dst, cx, cy, (radius * 0.45).max(1.5), color, flash_alpha);
                }
            }

            // 5. Scroll directional pulses
            for scroll in &self.scrolls {
                let t = now.saturating_duration_since(scroll.born_at).as_secs_f32()
                    / SCROLL_DURATION.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let (cx, cy) = to_canvas(scroll.x, scroll.y);
                let drift = (6.0 + 26.0 * t) * scale.clamp(0.4, 1.6);
                let vx = (scroll.dx as f32).signum();
                let vy = (scroll.dy as f32).signum();
                let px = cx + vx * drift;
                let py = cy + vy * drift;
                let alpha = ((1.0 - t).powi(2) * 235.0) as u8;
                draw_disc(
                    dst,
                    px,
                    py,
                    (3.2 * scale).clamp(1.2, 4.5),
                    [56, 189, 248],
                    alpha,
                );
            }

            // 6. Key/hotkey activity cursor halo
            for kp in &self.key_pulses {
                let t = now.saturating_duration_since(kp.born_at).as_secs_f32()
                    / KEY_PULSE_DURATION.as_secs_f32();
                if !(0.0..1.0).contains(&t) {
                    continue;
                }
                let (cx, cy) = to_canvas(kp.x, kp.y);
                let radius = (8.0 + 18.0 * t) * scale.clamp(0.35, 1.6);
                let alpha = ((1.0 - t).powi(2) * 190.0) as u8;
                draw_ring(dst, cx, cy, radius, kp.color, alpha, 1.3);
            }
        }

        // 7. Crisp live cursor arrow (or high-contrast reticle on small half-block canvases)
        if self.initialized {
            let (cx, cy) = to_canvas(self.cursor_x, self.cursor_y);
            if dw >= 240 && dh >= 140 {
                draw_cursor_arrow(dst, cx.round() as i32, cy.round() as i32);
            } else {
                draw_compact_cursor(dst, cx.round() as i32, cy.round() as i32);
            }
        }
    }

    fn push_trail(&mut self, x: f32, y: f32, at: Instant, dragging: bool) {
        if self.trail.len() >= MAX_TRAIL_NODES {
            self.trail.pop_front();
        }
        self.trail.push_back(TrailNode { x, y, at, dragging });
    }
}

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t) as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t) as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t) as u8,
    ]
}

fn draw_disc<T: BlendTarget>(img: &mut T, cx: f32, cy: f32, radius: f32, rgb: [u8; 3], alpha: u8) {
    let r_ceil = radius.ceil() as i32 + 1;
    let ix = cx.round() as i32;
    let iy = cy.round() as i32;
    for dy in -r_ceil..=r_ceil {
        for dx in -r_ceil..=r_ceil {
            let px = (ix + dx) as f32;
            let py = (iy + dy) as f32;
            let d = (px - cx).hypot(py - cy);
            if d <= radius + 0.8 {
                let cov = (radius + 0.8 - d).clamp(0.0, 1.0);
                img.blend_px(ix + dx, iy + dy, rgb, (alpha as f32 * cov) as u8);
            }
        }
    }
}

fn draw_ring<T: BlendTarget>(
    img: &mut T,
    cx: f32,
    cy: f32,
    radius: f32,
    rgb: [u8; 3],
    alpha: u8,
    thickness: f32,
) {
    let (tw, th) = img.target_size();
    let half_t = (thickness * 0.5).max(0.5);
    let outer = (radius + half_t + 1.0).ceil() as i32;
    let ix = cx.round() as i32;
    let iy = cy.round() as i32;
    for dy in -outer..=outer {
        let y = iy + dy;
        if y < 0 || y >= th as i32 {
            continue;
        }
        for dx in -outer..=outer {
            let x = ix + dx;
            if x < 0 || x >= tw as i32 {
                continue;
            }
            let d = (x as f32 - cx).hypot(y as f32 - cy);
            let dist_to_ring = (d - radius).abs();
            if dist_to_ring <= half_t + 0.8 {
                let cov = (half_t + 0.8 - dist_to_ring).clamp(0.0, 1.0);
                img.blend_px(x, y, rgb, (alpha as f32 * cov) as u8);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_thick_segment<T: BlendTarget>(
    img: &mut T,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    rgb: [u8; 3],
    alpha: u8,
) {
    let dist = (x1 - x0).hypot(y1 - y0);
    let steps = (dist / (radius * 0.6).max(0.8)).ceil().max(1.0) as usize;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let x = x0 + (x1 - x0) * t;
        let y = y0 + (y1 - y0) * t;
        draw_disc(img, x, y, radius, rgb, alpha);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dashed_line<T: BlendTarget>(
    img: &mut T,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: [u8; 3],
    alpha: u8,
    phase: f32,
) {
    let dist = (x1 - x0).hypot(y1 - y0);
    if dist < 1.0 {
        return;
    }
    let steps = dist.ceil() as usize;
    for i in 0..=steps {
        let pos = (i as f32 + phase) % 12.0;
        if pos > 7.0 {
            continue;
        }
        let t = i as f32 / steps as f32;
        let x = (x0 + (x1 - x0) * t).round() as i32;
        let y = (y0 + (y1 - y0) * t).round() as i32;
        img.blend_px(x, y, rgb, alpha);
        img.blend_px(x + 1, y, rgb, alpha / 2);
        img.blend_px(x, y + 1, rgb, alpha / 2);
    }
}

fn draw_corner_brackets<T: BlendTarget>(
    img: &mut T,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: [u8; 3],
    alpha: u8,
) {
    let ix0 = x0.round() as i32;
    let iy0 = y0.round() as i32;
    let ix1 = x1.round() as i32;
    let iy1 = y1.round() as i32;
    let w = (ix1 - ix0).max(1);
    let h = (iy1 - iy0).max(1);
    let arm = ((w.min(h) / 4).clamp(4, 18)).min(w).min(h);

    for d in 0..=arm {
        // Top-left
        img.blend_px(ix0 + d, iy0, rgb, alpha);
        img.blend_px(ix0, iy0 + d, rgb, alpha);
        // Top-right
        img.blend_px(ix1 - d, iy0, rgb, alpha);
        img.blend_px(ix1, iy0 + d, rgb, alpha);
        // Bottom-left
        img.blend_px(ix0 + d, iy1, rgb, alpha);
        img.blend_px(ix0, iy1 - d, rgb, alpha);
        // Bottom-right
        img.blend_px(ix1 - d, iy1, rgb, alpha);
        img.blend_px(ix1, iy1 - d, rgb, alpha);
    }
}

const CURSOR_ARROW: &[&[u8]] = &[
    &[3, 1],
    &[1, 2, 1],
    &[1, 2, 2, 1],
    &[1, 2, 2, 2, 1],
    &[1, 2, 2, 2, 2, 1],
    &[1, 2, 2, 2, 2, 2, 1],
    &[1, 2, 2, 2, 2, 2, 2, 1],
    &[1, 2, 2, 2, 2, 2, 2, 2, 1],
    &[1, 2, 2, 2, 2, 2, 2, 2, 2, 1],
    &[1, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1],
    &[1, 2, 2, 1, 2, 2, 1],
    &[1, 2, 1, 0, 1, 2, 2, 1],
    &[1, 1, 0, 0, 1, 2, 2, 1],
    &[1, 0, 0, 0, 0, 1, 2, 2, 1],
    &[0, 0, 0, 0, 0, 1, 2, 2, 1],
    &[0, 0, 0, 0, 0, 0, 1, 1],
];

fn draw_cursor_arrow<T: BlendTarget>(img: &mut T, px: i32, py: i32) {
    for (dy, row) in CURSOR_ARROW.iter().enumerate() {
        for (dx, &kind) in row.iter().enumerate() {
            let color = match kind {
                1 => Rgba([10, 14, 22, 255]),
                2 => Rgba([255, 255, 255, 255]),
                3 => Rgba([0, 245, 212, 255]),
                _ => continue,
            };
            img.blend_px(
                px + dx as i32,
                py + dy as i32,
                [color[0], color[1], color[2]],
                color[3],
            );
        }
    }
}

fn draw_compact_cursor<T: BlendTarget>(img: &mut T, px: i32, py: i32) {
    // High-contrast 3px reticle + bright cyan hotspot for lower-res half-block canvases
    for &(dx, dy) in &[(-1, 0), (1, 0), (0, -1), (0, 1)] {
        img.blend_px(px + dx, py + dy, [12, 16, 24], 220);
    }
    img.blend_px(px, py, [0, 245, 212], 255);
    img.blend_px(px + 1, py + 1, [255, 255, 255], 235);
    img.blend_px(px + 1, py + 2, [255, 255, 255], 190);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinetic_overlay_renders_trail_ripples_and_cursor() {
        let t0 = Instant::now();
        let mut overlay = KineticOverlay::new();
        overlay.reset([20, 20]);
        overlay.set_pointer(120, 100, t0);
        overlay.on_click(120, 100, 1, 1, t0);
        overlay.on_region([90, 80, 60, 40], false, t0);
        overlay.step(0.05, t0 + Duration::from_millis(80));
        assert!(overlay.is_animating());

        let mut img = RgbaImage::from_pixel(320, 200, Rgba([16, 18, 24, 255]));
        overlay.composite_onto(
            &mut img,
            ViewportRect::full(320, 200),
            true,
            t0 + Duration::from_millis(80),
        );

        // Verify pixels changed due to comet trail, click ripple, corner brackets, and cursor
        let changed = img
            .pixels()
            .filter(|p| p.0[0] != 16 || p.0[1] != 18 || p.0[2] != 24)
            .count();
        assert!(
            changed > 40,
            "expected rich kinetic overlay pixels, got {changed}"
        );

        // After TTL expires, animations settle to idle
        let t_later = t0 + Duration::from_secs(2);
        for _ in 0..30 {
            overlay.step(0.05, t_later);
        }
        assert!(!overlay.is_animating());
    }
}
