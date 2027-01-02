//! Kinetic spring-damped "Skydive" follow-cam.
//!
//! Smoothly glides and zooms into the active agent region (pointer clicks,
//! drags, typing, localized `changed_box` diffs, or newly opened popups),
//! executes a subtle pull-up swoop arc when jumping far across the desktop,
//! and glides smoothly back out to full desktop overview when idle.

use std::time::{Duration, Instant};

/// Floating-point viewport rectangle in desktop pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl ViewportRect {
    pub fn full(w: u32, h: u32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: w.max(1) as f32,
            h: h.max(1) as f32,
        }
    }
}

pub struct SkydiveCamera {
    pub enabled: bool,
    src_w: f32,
    src_h: f32,
    cx: f32,
    cy: f32,
    zoom: f32,
    vx: f32,
    vy: f32,
    vz: f32,
    target_cx: f32,
    target_cy: f32,
    target_zoom: f32,
    final_zoom: f32,
    swoop_until: Option<Instant>,
    last_activity: Instant,
    idle_pullback: Duration,
}

impl SkydiveCamera {
    pub const MIN_ZOOM: f32 = 1.0;
    pub const MAX_ZOOM: f32 = 2.6;

    pub fn new(width: u32, height: u32, enabled: bool) -> Self {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        let now = Instant::now();
        Self {
            enabled,
            src_w: w,
            src_h: h,
            cx: w * 0.5,
            cy: h * 0.5,
            zoom: 1.0,
            vx: 0.0,
            vy: 0.0,
            vz: 0.0,
            target_cx: w * 0.5,
            target_cy: h * 0.5,
            target_zoom: 1.0,
            final_zoom: 1.0,
            swoop_until: None,
            last_activity: now,
            idle_pullback: Duration::from_millis(2800),
        }
    }

    pub fn set_desktop_size(&mut self, width: u32, height: u32) {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        if (self.src_w - w).abs() < 0.5 && (self.src_h - h).abs() < 0.5 {
            return;
        }
        let old_w = self.src_w.max(1.0);
        let old_h = self.src_h.max(1.0);
        let rx = self.cx / old_w;
        let ry = self.cy / old_h;
        let trx = self.target_cx / old_w;
        let try_ = self.target_cy / old_h;
        self.src_w = w;
        self.src_h = h;
        let (tx, ty) = self.clamp_center(trx * w, try_ * h, self.target_zoom);
        self.target_cx = tx;
        self.target_cy = ty;
        let (cx, cy) = self.clamp_center(rx * w, ry * h, self.zoom);
        self.cx = cx;
        self.cy = cy;
    }

    pub fn set_enabled(&mut self, enabled: bool, now: Instant) {
        self.enabled = enabled;
        self.swoop_until = None;
        if !enabled {
            self.return_to_overview();
        } else {
            self.last_activity = now;
        }
    }

    pub fn current_zoom(&self) -> f32 {
        self.zoom
    }

    pub fn return_to_overview(&mut self) {
        self.target_cx = self.src_w * 0.5;
        self.target_cy = self.src_h * 0.5;
        self.target_zoom = 1.0;
        self.final_zoom = 1.0;
        self.swoop_until = None;
    }

    /// Focus on a point of interest (cursor click, scroll, type) with a desired
    /// zoom factor. Triggers a subtle Skydive pull-up swoop arc when leaping
    /// far across the desktop while zoomed in.
    pub fn focus_point(&mut self, x: f32, y: f32, desired_zoom: f32, now: Instant) {
        self.last_activity = now;
        if !self.enabled {
            return;
        }
        let z = desired_zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        let (clamped_x, clamped_y) = self.clamp_center(x, y, z);
        let dist = ((clamped_x - self.cx).powi(2) + (clamped_y - self.cy).powi(2)).sqrt();
        let long_jump = dist > self.src_w * 0.38 && self.zoom > 1.35;

        self.target_cx = clamped_x;
        self.target_cy = clamped_y;
        self.final_zoom = z;

        if long_jump {
            // Pull up briefly toward overview while gliding across the canvas,
            // then dive smoothly into the new target.
            self.target_zoom = 1.18f32.min(z);
            self.swoop_until = Some(now + Duration::from_millis(220));
        } else {
            self.target_zoom = z;
            self.swoop_until = None;
        }
    }

    /// Frame a rectangular area of interest (e.g. `changed_box` or popup bounds)
    /// with comfortable breathing room, or pull back to overview if the change
    /// spans most of the desktop.
    pub fn focus_region(&mut self, x: f32, y: f32, w: f32, h: f32, now: Instant) {
        self.last_activity = now;
        if !self.enabled || w <= 0.0 || h <= 0.0 {
            return;
        }
        let area_ratio = (w * h) / (self.src_w * self.src_h).max(1.0);
        if area_ratio > 0.58 || w > self.src_w * 0.85 || h > self.src_h * 0.85 {
            self.return_to_overview();
            return;
        }

        // Pad the region so surrounding UI labels and buttons stay visible.
        let pad_w = (w * 1.9).max(self.src_w / Self::MAX_ZOOM);
        let pad_h = (h * 1.9).max(self.src_h / Self::MAX_ZOOM);
        let zx = self.src_w / pad_w;
        let zy = self.src_h / pad_h;
        let desired_zoom = zx.min(zy).clamp(1.25, Self::MAX_ZOOM);
        let center_x = x + w * 0.5;
        let center_y = y + h * 0.5;
        self.focus_point(center_x, center_y, desired_zoom, now);
    }

    /// Advance the critically damped spring simulation by `dt_secs`.
    pub fn step(&mut self, dt_secs: f32, now: Instant) {
        let dt = dt_secs.clamp(0.001, 0.05);

        if !self.enabled || now.saturating_duration_since(self.last_activity) >= self.idle_pullback
        {
            self.return_to_overview();
        } else if let Some(until) = self.swoop_until
            && now >= until
        {
            self.target_zoom = self.final_zoom;
            self.swoop_until = None;
        }

        // Critically damped spring: a = omega^2 * (target - pos) - 2 * omega * vel
        let omega_pos = 10.5f32;
        let omega_zoom = 7.5f32;

        let ax = omega_pos * omega_pos * (self.target_cx - self.cx) - 2.0 * omega_pos * self.vx;
        let ay = omega_pos * omega_pos * (self.target_cy - self.cy) - 2.0 * omega_pos * self.vy;
        let az =
            omega_zoom * omega_zoom * (self.target_zoom - self.zoom) - 2.0 * omega_zoom * self.vz;

        self.vx += ax * dt;
        self.vy += ay * dt;
        self.vz += az * dt;

        self.cx += self.vx * dt;
        self.cy += self.vy * dt;
        self.zoom = (self.zoom + self.vz * dt).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);

        let (clamped_x, clamped_y) = self.clamp_center(self.cx, self.cy, self.zoom);
        self.cx = clamped_x;
        self.cy = clamped_y;
    }

    /// True if the camera is currently moving, zooming, swooping, or waiting
    /// to glide back out after idle timeout.
    pub fn is_animating(&self, now: Instant) -> bool {
        let pos_err = (self.target_cx - self.cx).abs() + (self.target_cy - self.cy).abs();
        let zoom_err = (self.target_zoom - self.zoom).abs();
        let vel = self.vx.abs() + self.vy.abs() + self.vz.abs() * 100.0;
        if pos_err > 0.4 || zoom_err > 0.004 || vel > 0.8 {
            return true;
        }
        if self.swoop_until.is_some() {
            return true;
        }
        if self.enabled
            && self.zoom > 1.01
            && now.saturating_duration_since(self.last_activity) < self.idle_pullback
        {
            return true;
        }
        false
    }

    /// Compute the active viewport rectangle in desktop pixel coordinates.
    pub fn viewport(&self) -> ViewportRect {
        let z = self.zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        let vw = (self.src_w / z).clamp(1.0, self.src_w);
        let vh = (self.src_h / z).clamp(1.0, self.src_h);
        let x = (self.cx - vw * 0.5).clamp(0.0, (self.src_w - vw).max(0.0));
        let y = (self.cy - vh * 0.5).clamp(0.0, (self.src_h - vh).max(0.0));
        ViewportRect { x, y, w: vw, h: vh }
    }

    fn clamp_center(&self, cx: f32, cy: f32, zoom: f32) -> (f32, f32) {
        let z = zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        let half_w = (self.src_w / z) * 0.5;
        let half_h = (self.src_h / z) * 0.5;
        let x = cx.clamp(half_w, (self.src_w - half_w).max(half_w));
        let y = cy.clamp(half_h, (self.src_h - half_h).max(half_h));
        (x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skydive_camera_glides_in_and_pulls_back_when_idle() {
        let t0 = Instant::now();
        let mut cam = SkydiveCamera::new(1280, 720, true);
        assert_eq!(cam.viewport(), ViewportRect::full(1280, 720));

        // Focus on a small control in top-left corner; viewport stays inside desktop bounds
        cam.focus_point(120.0, 90.0, 2.2, t0);
        for i in 1..=60 {
            cam.step(1.0 / 60.0, t0 + Duration::from_millis(i * 16));
        }
        let vp = cam.viewport();
        assert!(
            cam.current_zoom() > 2.0,
            "expected zoomed in, got {}",
            cam.current_zoom()
        );
        assert!(vp.x >= 0.0 && vp.y >= 0.0);
        assert!(vp.x + vp.w <= 1280.1 && vp.y + vp.h <= 720.1);

        // After idle pullback window, glides smoothly back to 1.0x full overview
        let idle_t = t0 + Duration::from_secs(4);
        for i in 0..90 {
            cam.step(1.0 / 60.0, idle_t + Duration::from_millis(i * 16));
        }
        assert!(
            (cam.current_zoom() - 1.0).abs() < 0.02,
            "expected pull-back to 1.0x, got {}",
            cam.current_zoom()
        );
    }

    #[test]
    fn skydive_camera_swoops_on_long_cross_screen_jump() {
        let t0 = Instant::now();
        let mut cam = SkydiveCamera::new(1280, 720, true);
        cam.focus_point(100.0, 100.0, 2.2, t0);
        for i in 1..=50 {
            cam.step(1.0 / 60.0, t0 + Duration::from_millis(i * 16));
        }
        let t_jump = t0 + Duration::from_millis(900);
        cam.focus_point(1180.0, 620.0, 2.2, t_jump);
        // Should enter swoop arc immediately
        assert!(cam.swoop_until.is_some());
        for i in 1..=10 {
            cam.step(1.0 / 60.0, t_jump + Duration::from_millis(i * 16));
        }
        assert!(
            cam.current_zoom() < 2.15,
            "camera should pull up during swoop"
        );
        for i in 11..=90 {
            cam.step(1.0 / 60.0, t_jump + Duration::from_millis(i * 16));
        }
        assert!(
            cam.current_zoom() > 2.0,
            "camera should dive back into target"
        );
    }

    #[test]
    fn skydive_camera_set_desktop_size_clamps_target_and_settles() {
        let t0 = Instant::now();
        let mut cam = SkydiveCamera::new(1920, 1080, true);
        cam.focus_point(1800.0, 950.0, 2.0, t0);
        for i in 1..=60 {
            cam.step(1.0 / 60.0, t0 + Duration::from_millis(i * 16));
        }
        cam.set_desktop_size(800, 600);
        let half_w = 800.0 / (2.0 * cam.target_zoom);
        let half_h = 600.0 / (2.0 * cam.target_zoom);
        assert!(
            cam.target_cx <= 800.0 - half_w + 0.01 && cam.target_cx >= half_w - 0.01,
            "target_cx {} outside valid clamp bounds",
            cam.target_cx
        );
        assert!(
            cam.target_cy <= 600.0 - half_h + 0.01 && cam.target_cy >= half_h - 0.01,
            "target_cy {} outside valid clamp bounds",
            cam.target_cy
        );
        // Disable follow and confirm camera converges cleanly without pinning at edge.
        cam.set_enabled(false, t0 + Duration::from_secs(1));
        for i in 1..=90 {
            cam.step(
                1.0 / 60.0,
                t0 + Duration::from_secs(1) + Duration::from_millis(i * 16),
            );
        }
        assert!(!cam.is_animating(t0 + Duration::from_secs(3)));
    }
}
