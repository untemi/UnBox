//! Pure-Rust pixel canvas, crisp 5x7 ASCII bitmap font, and Skydive GUI HUD
//! renderer for the native desktop `unbox watch` window.
//!
//! Mirrors the exact sleek dark palette, session pills, live action ticker,
//! interactive session picker, and standby screen of `hud.rs` at full native
//! pixel resolution, and returns clickable hitboxes for mouse interaction.

use std::time::Instant;

use image::RgbaImage;
use unbox_core::RegisteredSession;

use super::camera::ViewportRect;
use super::hud::{ActionTicker, short_session_label};

pub const TOP_BAR_H: u32 = 38;
pub const TICKER_H: u32 = 72;
pub const FOOTER_H: u32 = 28;
pub const BOTTOM_HUD_H: u32 = TICKER_H + FOOTER_H;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    SelectSession(usize),
    ToggleFollow,
    ToggleTrails,
    TogglePause,
    TogglePicker,
    ClosePicker,
}

#[derive(Debug, Clone, Copy)]
pub struct HitBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: UiAction,
}

impl HitBox {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Fast `0x00RRGGBB` pixel canvas backed directly by a `softbuffer` slice.
pub struct PixelCanvas<'a> {
    pub buf: &'a mut [u32],
    pub width: u32,
    pub height: u32,
}

#[inline]
pub const fn pack_rgb(rgb: [u8; 3]) -> u32 {
    ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | (rgb[2] as u32)
}

impl<'a> PixelCanvas<'a> {
    pub fn new(buf: &'a mut [u32], width: u32, height: u32) -> Self {
        Self { buf, width, height }
    }

    pub fn clear(&mut self, rgb: [u8; 3]) {
        self.buf.fill(pack_rgb(rgb));
    }

    #[inline]
    pub fn set_px(&mut self, x: i32, y: i32, rgb: [u8; 3]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = y as usize * self.width as usize + x as usize;
        if let Some(slot) = self.buf.get_mut(idx) {
            *slot = pack_rgb(rgb);
        }
    }

    #[inline]
    pub fn blend_px(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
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

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3]) {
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

    pub fn fill_rect_alpha(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3], alpha: u8) {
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
    pub fn fill_rounded_rect(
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
        // Fast slice fill for the center horizontal band and top/bottom inner bands;
        // only evaluate circle equations on the 4 small `r x r` corners.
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

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: [u8; 3], alpha: u8) {
        if w <= 1 || h <= 1 {
            return;
        }
        self.fill_rect_alpha(x, y, w, 1, rgb, alpha);
        self.fill_rect_alpha(x, y + h - 1, w, 1, rgb, alpha);
        self.fill_rect_alpha(x, y + 1, 1, h - 2, rgb, alpha);
        self.fill_rect_alpha(x + w - 1, y + 1, 1, h - 2, rgb, alpha);
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, rgb: [u8; 3], alpha: u8) {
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

    /// Blit an `RgbaImage` directly into the framebuffer at `(dst_x, dst_y)`.
    #[allow(dead_code)]
    pub fn blit_rgba(&mut self, dst_x: i32, dst_y: i32, img: &RgbaImage) {
        self.blit_viewport_rgba(
            dst_x,
            dst_y,
            img.width(),
            img.height(),
            img.as_raw(),
            img.width(),
            img.height(),
            ViewportRect::full(img.width(), img.height()),
        );
    }

    /// Single-pass zero-allocation RGBA viewport blit straight into `softbuffer`
    /// (`0x00RRGGBB`):
    /// - 1:1 full-frame fast path: direct row slice conversion (~0.25 ms @ 720p)
    /// - Resized full-frame fast path: fixed-point 16.16 nearest sampling
    /// - Skydive zoomed viewport: fixed-point 8.8 integer bilinear interpolation
    #[allow(clippy::too_many_arguments)]
    pub fn blit_viewport_rgba(
        &mut self,
        dst_x: i32,
        dst_y: i32,
        fit_w: u32,
        fit_h: u32,
        src_rgba: &[u8],
        src_w: u32,
        src_h: u32,
        viewport: ViewportRect,
    ) {
        if fit_w == 0
            || fit_h == 0
            || src_w == 0
            || src_h == 0
            || src_rgba.len() < src_w as usize * src_h as usize * 4
        {
            return;
        }
        let cw = self.width as i32;
        let ch = self.height as i32;
        let out_x0 = (-dst_x).max(0) as u32;
        let out_y0 = (-dst_y).max(0) as u32;
        let out_x1 = fit_w.min((cw - dst_x).max(0) as u32);
        let out_y1 = fit_h.min((ch - dst_y).max(0) as u32);
        if out_x0 >= out_x1 || out_y0 >= out_y1 {
            return;
        }

        let is_full_frame = viewport.x.abs() < 0.01
            && viewport.y.abs() < 0.01
            && (viewport.w - src_w as f32).abs() < 0.5
            && (viewport.h - src_h as f32).abs() < 0.5;
        let src_stride = src_w as usize * 4;
        let dst_stride = self.width as usize;

        // Fast path 1: 1:1 native full-frame RGBA -> 0x00RRGGBB conversion.
        if is_full_frame && fit_w == src_w && fit_h == src_h {
            let x_start = out_x0 as usize;
            let x_len = (out_x1 - out_x0) as usize;
            for oy in out_y0..out_y1 {
                let dy = (dst_y + oy as i32) as usize;
                let src_row = &src_rgba[oy as usize * src_stride + x_start * 4
                    ..oy as usize * src_stride + (x_start + x_len) * 4];
                let dst_off = dy * dst_stride + (dst_x + out_x0 as i32) as usize;
                let dst_row = &mut self.buf[dst_off..dst_off + x_len];
                for (dst_px, src_px) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
                    *dst_px = ((u32::from(src_px[0])) << 16)
                        | ((u32::from(src_px[1])) << 8)
                        | u32::from(src_px[2]);
                }
            }
            return;
        }

        // Fast path 2: fixed-point 16.16 nearest scaling for resized full frames.
        if is_full_frame {
            let step_x = ((src_w as u64) << 16) / (fit_w as u64);
            let step_y = ((src_h as u64) << 16) / (fit_h as u64);
            let max_sx = (src_w - 1) as u64;
            let max_sy = (src_h - 1) as u64;
            let x_len = (out_x1 - out_x0) as usize;
            for oy in out_y0..out_y1 {
                let sy = (((oy as u64) * step_y + (step_y >> 1)) >> 16).min(max_sy) as usize;
                let src_row = &src_rgba[sy * src_stride..(sy + 1) * src_stride];
                let dy = (dst_y + oy as i32) as usize;
                let dst_off = dy * dst_stride + (dst_x + out_x0 as i32) as usize;
                let dst_row = &mut self.buf[dst_off..dst_off + x_len];
                let mut x_fp = (out_x0 as u64) * step_x + (step_x >> 1);
                for dst_px in dst_row.iter_mut() {
                    let sx = (x_fp >> 16).min(max_sx) as usize;
                    let off = sx * 4;
                    *dst_px = ((u32::from(src_row[off])) << 16)
                        | ((u32::from(src_row[off + 1])) << 8)
                        | u32::from(src_row[off + 2]);
                    x_fp += step_x;
                }
            }
            return;
        }

        // Smooth Skydive zoom/pan path: fixed-point 8.8 integer bilinear directly into softbuffer.
        let sw_max = ((src_w - 1) as i64) << 8;
        let sh_max = ((src_h - 1) as i64) << 8;
        let step_x = ((viewport.w as f64 / fit_w as f64) * 256.0).round() as i64;
        let step_y = ((viewport.h as f64 / fit_h as f64) * 256.0).round() as i64;
        let start_x = ((viewport.x as f64) * 256.0).round() as i64 + (step_x >> 1) - 128;
        let start_y = ((viewport.y as f64) * 256.0).round() as i64 + (step_y >> 1) - 128;
        let x_len = (out_x1 - out_x0) as usize;
        let max_x_idx = (src_w - 1) as usize;
        let max_y_idx = (src_h - 1) as usize;

        for oy in out_y0..out_y1 {
            let sy_fp = (start_y + (oy as i64) * step_y).clamp(0, sh_max);
            let y0 = (sy_fp >> 8) as usize;
            let y1 = (y0 + 1).min(max_y_idx);
            let fy = (sy_fp & 0xFF) as u32;
            let inv_fy = 256 - fy;
            let row0 = &src_rgba[y0 * src_stride..(y0 + 1) * src_stride];
            let row1 = &src_rgba[y1 * src_stride..(y1 + 1) * src_stride];

            let dy = (dst_y + oy as i32) as usize;
            let dst_off = dy * dst_stride + (dst_x + out_x0 as i32) as usize;
            let dst_row = &mut self.buf[dst_off..dst_off + x_len];
            let mut sx_fp = start_x + (out_x0 as i64) * step_x;
            for dst_px in dst_row.iter_mut() {
                let c_sx = sx_fp.clamp(0, sw_max);
                let x0 = (c_sx >> 8) as usize;
                let x1 = (x0 + 1).min(max_x_idx);
                let fx = (c_sx & 0xFF) as u32;
                let inv_fx = 256 - fx;

                let w00 = inv_fx * inv_fy;
                let w10 = fx * inv_fy;
                let w01 = inv_fx * fy;
                let w11 = fx * fy;

                let o0 = x0 * 4;
                let o1 = x1 * 4;
                let r = (u32::from(row0[o0]) * w00
                    + u32::from(row0[o1]) * w10
                    + u32::from(row1[o0]) * w01
                    + u32::from(row1[o1]) * w11)
                    >> 16;
                let g = (u32::from(row0[o0 + 1]) * w00
                    + u32::from(row0[o1 + 1]) * w10
                    + u32::from(row1[o0 + 1]) * w01
                    + u32::from(row1[o1 + 1]) * w11)
                    >> 16;
                let b = (u32::from(row0[o0 + 2]) * w00
                    + u32::from(row0[o1 + 2]) * w10
                    + u32::from(row1[o0 + 2]) * w01
                    + u32::from(row1[o1 + 2]) * w11)
                    >> 16;
                *dst_px = (r << 16) | (g << 8) | b;
                sx_fp += step_x;
            }
        }
    }

    /// Measure text width in pixels for the built-in 5x7 monospace font at `scale`.
    pub fn text_width(text: &str, scale: i32) -> i32 {
        let count = text.chars().count() as i32;
        if count == 0 {
            0
        } else {
            count * (6 * scale) - scale
        }
    }

    /// Draw crisp ASCII text using the built-in 5x7 bitmap font, clipped at `max_x`.
    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, rgb: [u8; 3], max_x: i32) {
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

pub struct GuiHudState<'a> {
    pub sessions: &'a [RegisteredSession],
    pub active_idx: usize,
    pub session_id: &'a str,
    pub src_w: u32,
    pub src_h: u32,
    pub renderer: &'a str,
    pub fps: f32,
    pub windows: usize,
    pub pointer: [i32; 2],
    pub zoom: f32,
    pub follow_enabled: bool,
    pub trails_enabled: bool,
    pub paused: bool,
    pub ticker: &'a ActionTicker,
    pub started_at: Instant,
}

/// Render the top HUD status bar and return clickable hitboxes for session tabs
/// and quick-toggle pills.
pub fn render_top_bar(
    canvas: &mut PixelCanvas<'_>,
    state: &GuiHudState<'_>,
    hits: &mut Vec<HitBox>,
) {
    let w = canvas.width as i32;
    let h = TOP_BAR_H as i32;
    canvas.fill_rect(0, 0, w, h, [16, 20, 28]);
    canvas.fill_rect(0, h - 1, w, 1, [30, 41, 59]);

    let scale = 2;
    let text_y = (h - 7 * scale) / 2;

    // Right-side clickable quick toggle pills (laid out right-to-left)
    let mut right_x = w - 10;
    let mut push_right_pill = |canvas: &mut PixelCanvas<'_>,
                               hits: &mut Vec<HitBox>,
                               label: &str,
                               active: bool,
                               accent: [u8; 3],
                               action: UiAction| {
        let tw = PixelCanvas::text_width(label, scale);
        let pw = tw + 16;
        let px = right_x - pw;
        if px < 220 {
            return;
        }
        let bg = if active { [30, 41, 59] } else { [22, 27, 38] };
        let fg = if active { accent } else { [100, 116, 139] };
        canvas.fill_rounded_rect(px, 6, pw, h - 12, 5, bg, 255);
        if active {
            canvas.fill_rect(px + 4, h - 8, pw - 8, 2, accent);
        }
        canvas.draw_text(px + 8, text_y, label, scale, fg, px + pw);
        hits.push(HitBox {
            x: px,
            y: 4,
            w: pw,
            h: h - 8,
            action,
        });
        right_x = px - 8;
    };

    push_right_pill(
        canvas,
        hits,
        &format!("SESSIONS({})", state.sessions.len()),
        false,
        [56, 189, 248],
        UiAction::TogglePicker,
    );
    push_right_pill(
        canvas,
        hits,
        "TRAILS",
        state.trails_enabled,
        [0, 245, 212],
        UiAction::ToggleTrails,
    );
    let follow_lbl = if state.follow_enabled {
        format!("SKY {:.1}x", state.zoom)
    } else {
        "FOLLOW".to_string()
    };
    push_right_pill(
        canvas,
        hits,
        &follow_lbl,
        state.follow_enabled,
        [192, 132, 252],
        UiAction::ToggleFollow,
    );

    let max_left_x = right_x - 8;
    let mut x = 12;

    // Live / Paused pulsing badge (clickable to pause/resume)
    let status_lbl = if state.paused { "PAUSED" } else { "LIVE" };
    let status_color = if state.paused {
        [251, 191, 36]
    } else {
        [0, 245, 212]
    };
    let status_w = PixelCanvas::text_width(status_lbl, scale) + 28;
    canvas.fill_rounded_rect(x, 6, status_w, h - 12, 5, [22, 30, 44], 255);
    let dot_alpha = if state.paused {
        220
    } else if (state.started_at.elapsed().as_millis() / 550).is_multiple_of(2) {
        255
    } else {
        90
    };
    canvas.fill_circle(
        (x + 11) as f32,
        (h / 2) as f32,
        4.0,
        status_color,
        dot_alpha,
    );
    canvas.draw_text(x + 20, text_y, status_lbl, scale, status_color, max_left_x);
    hits.push(HitBox {
        x,
        y: 4,
        w: status_w,
        h: h - 8,
        action: UiAction::TogglePause,
    });
    x += status_w + 10;

    // Session tabs (clickable)
    if state.sessions.len() > 1 {
        for (i, reg) in state.sessions.iter().take(9).enumerate() {
            let lbl = format!(
                "[{}]{}",
                i + 1,
                short_session_label(reg.state.display_name())
            );
            let pw = PixelCanvas::text_width(&lbl, scale) + 14;
            if x + pw > max_left_x {
                break;
            }
            let active = i == state.active_idx;
            let bg = if active { [30, 41, 59] } else { [20, 25, 35] };
            let fg = if active {
                [56, 189, 248]
            } else {
                [120, 136, 158]
            };
            canvas.fill_rounded_rect(x, 6, pw, h - 12, 5, bg, 255);
            if active {
                canvas.fill_rect(x + 4, h - 8, pw - 8, 2, [56, 189, 248]);
            }
            canvas.draw_text(x + 7, text_y, &lbl, scale, fg, max_left_x);
            hits.push(HitBox {
                x,
                y: 4,
                w: pw,
                h: h - 8,
                action: UiAction::SelectSession(i),
            });
            x += pw + 6;
        }
    } else {
        let lbl = short_session_label(state.session_id);
        let tw = PixelCanvas::text_width(&lbl, scale);
        if x + tw < max_left_x {
            canvas.draw_text(x, text_y, &lbl, scale, [248, 250, 252], max_left_x);
            x += tw + 12;
        }
    }

    // Telemetry strip
    let ren_is_gles = state.renderer.eq_ignore_ascii_case("gles");
    let ren_lbl = if ren_is_gles { "GLES" } else { "PIXMAN" };
    let ren_color = if ren_is_gles {
        [56, 189, 248]
    } else {
        [251, 191, 36]
    };
    let info1 = format!("| {}x{} ", state.src_w, state.src_h);
    let w1 = PixelCanvas::text_width(&info1, scale);
    if x + w1 < max_left_x {
        canvas.draw_text(x, text_y, &info1, scale, [148, 163, 184], max_left_x);
        x += w1 + 4;
    }
    let wr = PixelCanvas::text_width(ren_lbl, scale);
    if x + wr < max_left_x {
        canvas.draw_text(x, text_y, ren_lbl, scale, ren_color, max_left_x);
        x += wr + 8;
    }
    let info2 = format!(
        "| {:>4.1}fps | W:{} | ({},{})",
        state.fps, state.windows, state.pointer[0], state.pointer[1]
    );
    if x + 40 < max_left_x {
        canvas.draw_text(x, text_y, &info2, scale, [203, 213, 225], max_left_x);
    }
}

/// Render the bottom 3-line live action ticker + footer hotkey legend.
pub fn render_bottom_hud(canvas: &mut PixelCanvas<'_>, state: &GuiHudState<'_>) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let total_bot = BOTTOM_HUD_H as i32;
    if h < TOP_BAR_H as i32 + total_bot + 40 {
        return;
    }

    let ticker_top = h - total_bot;
    let footer_top = h - FOOTER_H as i32;

    canvas.fill_rect(0, ticker_top, w, TICKER_H as i32, [13, 17, 23]);
    canvas.fill_rect(0, ticker_top, w, 1, [30, 41, 59]);

    let scale = 2;
    let recent = state.ticker.recent(3);
    let row_h = 22;
    if recent.is_empty() {
        canvas.draw_text(
            14,
            ticker_top + 9,
            "waiting for agent actions...",
            scale,
            [71, 85, 105],
            w - 12,
        );
    } else {
        for (i, entry) in recent.iter().enumerate() {
            let ry = ticker_top + 6 + i as i32 * row_h;
            let ts = &entry.elapsed_label;
            canvas.draw_text(14, ry, ts, scale, [100, 116, 139], w - 12);
            let badge_x = 14 + PixelCanvas::text_width(ts, scale) + 12;
            let badge_text = format!("{:<6}", entry.badge);
            canvas.draw_text(badge_x, ry, &badge_text, scale, entry.color, w - 12);
            let detail_x = badge_x + PixelCanvas::text_width("WWWWWW", scale) + 12;
            canvas.draw_text(detail_x, ry, &entry.detail, scale, [226, 232, 240], w - 12);
        }
    }

    // Hotkey footer
    canvas.fill_rect(0, footer_top, w, FOOTER_H as i32, [20, 25, 36]);
    canvas.fill_rect(0, footer_top, w, 1, [30, 41, 59]);
    let f_state = if state.follow_enabled { "ON" } else { "OFF" };
    let c_state = if state.trails_enabled { "ON" } else { "OFF" };
    let p_state = if state.paused { "resume" } else { "pause" };
    let footer = format!(
        "[f] follow:{f_state}   [c] trails:{c_state}   [o] hud   [p] {p_state}   [Tab/1-9] session ({})   [l] picker   [q/Esc] quit",
        state.sessions.len()
    );
    let fy = footer_top + (FOOTER_H as i32 - 7 * scale) / 2;
    canvas.draw_text(14, fy, &footer, scale, [148, 163, 184], w - 12);
}

/// Render a centered interactive session picker modal over a dimmed backdrop.
pub fn render_session_picker(
    canvas: &mut PixelCanvas<'_>,
    sessions: &[RegisteredSession],
    selected: usize,
    active_idx: usize,
    hits: &mut Vec<HitBox>,
) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    canvas.fill_rect_alpha(0, 0, w, h, [4, 7, 12], 180);

    let scale = 2;
    let row_h = 30;
    let max_items = ((h - 180) / row_h).clamp(1, 10) as usize;
    let visible = sessions.len().clamp(1, max_items);
    let box_w = (w - 80).clamp(420, 860);
    let box_h = 48 + visible as i32 * row_h + 38;
    let bx = (w - box_w) / 2;
    let by = (h - box_h) / 2;

    canvas.fill_rounded_rect(bx, by, box_w, box_h, 10, [18, 24, 36], 250);
    canvas.stroke_rect(bx, by, box_w, box_h, [56, 189, 248], 220);

    let title = format!("Active UnBox Sessions ({})", sessions.len());
    canvas.draw_text(
        bx + 18,
        by + 15,
        &title,
        scale,
        [248, 250, 252],
        bx + box_w - 18,
    );
    canvas.fill_rect(bx + 1, by + 40, box_w - 2, 1, [51, 65, 85]);

    if sessions.is_empty() {
        canvas.draw_text(
            bx + 18,
            by + 52,
            "No active UnBox sessions found.",
            scale,
            [148, 163, 184],
            bx + box_w - 18,
        );
    } else {
        for (i, reg) in sessions.iter().take(max_items).enumerate() {
            let ry = by + 46 + i as i32 * row_h;
            let is_sel = i == selected;
            let is_act = i == active_idx;
            if is_sel {
                canvas.fill_rounded_rect(bx + 10, ry, box_w - 20, row_h - 4, 5, [30, 58, 95], 255);
            }
            if is_act {
                canvas.fill_circle(
                    (bx + 22) as f32,
                    (ry + (row_h - 4) / 2) as f32,
                    4.0,
                    [0, 245, 212],
                    255,
                );
            }
            let gpu = if reg.state.policy.gpu { "GPU" } else { "CPU" };
            let line = format!(
                "[{}] {}  {}  {}  pid:{}  {}",
                i + 1,
                short_session_label(reg.state.display_name()),
                reg.state.resolution,
                gpu,
                reg.state.daemon_pid,
                reg.state.paths.base.display()
            );
            let fg = if is_sel {
                [248, 250, 252]
            } else {
                [203, 213, 225]
            };
            canvas.draw_text(bx + 34, ry + 6, &line, scale, fg, bx + box_w - 18);
            hits.push(HitBox {
                x: bx + 10,
                y: ry,
                w: box_w - 20,
                h: row_h - 4,
                action: UiAction::SelectSession(i),
            });
        }
    }

    let hint_y = by + box_h - 26;
    canvas.fill_rect(bx + 1, hint_y - 8, box_w - 2, 1, [35, 48, 68]);
    canvas.draw_text(
        bx + 18,
        hint_y,
        "[Up/Down] select   [Click/Enter/1-9] switch   [Esc/l] close   [q] quit",
        scale,
        [100, 116, 139],
        bx + box_w - 18,
    );

    // Fallback close hitbox for clicking outside the modal card
    hits.push(HitBox {
        x: 0,
        y: 0,
        w,
        h,
        action: UiAction::ClosePicker,
    });
}

/// Render an animated standby screen when no UnBox sessions are running yet.
pub fn render_waiting_screen(canvas: &mut PixelCanvas<'_>, started_at: Instant) {
    canvas.clear([10, 13, 19]);
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.44;

    // Animated orbital cyan spinner
    let phase = started_at.elapsed().as_secs_f32() * 3.6;
    for i in 0..10 {
        let angle = phase - i as f32 * 0.42;
        let ox = cx + angle.cos() * 26.0;
        let oy = cy + angle.sin() * 26.0;
        let life = 1.0 - i as f32 / 10.0;
        let alpha = (life * life * 240.0) as u8;
        let r = 2.0 + life * 3.0;
        canvas.fill_circle(ox, oy, r, [0, 245, 212], alpha);
    }

    let scale = 2;
    let msg = "Waiting for an UnBox session to start...";
    let sub = "Run `unbox start` or launch an MCP agent. Press [q] to quit.";
    let mw = PixelCanvas::text_width(msg, scale);
    let sw = PixelCanvas::text_width(sub, scale);
    canvas.draw_text(
        (w - mw) / 2,
        cy as i32 + 48,
        msg,
        scale,
        [0, 245, 212],
        w - 16,
    );
    canvas.draw_text(
        (w - sw) / 2,
        cy as i32 + 76,
        sub,
        scale,
        [148, 163, 184],
        w - 16,
    );
}

/// Crisp 5x7 monochrome bitmap font covering all printable ASCII (0x20..=0x7E).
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
    use std::path::Path;
    use unbox_core::{
        AgentEvent, AgentEventKind, Resolution, SandboxPolicy, SessionPaths, SessionState,
    };

    #[test]
    fn gui_hud_and_picker_render_pixels_and_hitboxes() {
        let mut buf = vec![0u32; 960 * 600];
        let mut canvas = PixelCanvas::new(&mut buf, 960, 600);
        let reg = RegisteredSession {
            state: SessionState {
                session_id: "s-gui123456-7".into(),
                name: None,
                boot_id: "b".into(),
                daemon_pid: 100,
                daemon_start: 1,
                resolution: Resolution::DEFAULT,
                policy: SandboxPolicy::default(),
                paths: SessionPaths::for_session(Path::new("/tmp/unbox-gui"), "s-gui123456-7"),
            },
            started_at_ms: 10,
        };
        let mut ticker = ActionTicker::default();
        ticker.push_event(&AgentEvent {
            seq: 1,
            ts_ms: 1200,
            event: AgentEventKind::Click {
                x: 200,
                y: 100,
                button: 1,
                count: 1,
            },
        });
        let state = GuiHudState {
            sessions: std::slice::from_ref(&reg),
            active_idx: 0,
            session_id: &reg.state.session_id,
            src_w: 1280,
            src_h: 720,
            renderer: "gles",
            fps: 24.0,
            windows: 1,
            pointer: [200, 100],
            zoom: 1.5,
            follow_enabled: true,
            trails_enabled: true,
            paused: false,
            ticker: &ticker,
            started_at: Instant::now(),
        };
        let mut hits = Vec::new();
        render_top_bar(&mut canvas, &state, &mut hits);
        render_bottom_hud(&mut canvas, &state);
        assert!(hits.iter().any(|h| h.action == UiAction::ToggleFollow));
        assert!(hits.iter().any(|h| h.action == UiAction::TogglePicker));

        let mut picker_hits = Vec::new();
        render_session_picker(
            &mut canvas,
            std::slice::from_ref(&reg),
            0,
            0,
            &mut picker_hits,
        );
        assert!(
            picker_hits
                .iter()
                .any(|h| h.action == UiAction::SelectSession(0))
        );
        assert!(buf.iter().any(|&p| p != 0));
    }
}
