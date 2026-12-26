//! Pure-Rust terminal graphics renderers:
//! - Kitty Graphics Protocol (fast PNG APC chunks with in-place replacement)
//! - Sixel Graphics Protocol (216-color quantized palette + RLE bands)
//! - 24-bit TrueColor Unicode half-block (`▀`) fallback (works in any modern terminal)
//!
//! Includes sub-pixel bilinear viewport cropping/scaling so kinetic follow-cam
//! glides and zooms remain smooth without integer-crop jitter.

use std::fmt::Write as _;
use std::io::Cursor;

use base64::Engine as _;
use clap::ValueEnum;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, RgbaImage};

use super::camera::ViewportRect;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GraphicsProtocol {
    #[default]
    Auto,
    Kitty,
    Sixel,
    Halfblock,
}

impl GraphicsProtocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Kitty => "KITTY",
            Self::Sixel => "SIXEL",
            Self::Halfblock => "24BIT",
        }
    }
}

/// Auto-detect the best supported terminal graphics protocol from environment
/// variables, falling back cleanly to 24-bit TrueColor Unicode half-blocks.
pub fn resolve_protocol(requested: GraphicsProtocol) -> GraphicsProtocol {
    if requested != GraphicsProtocol::Auto {
        return requested;
    }
    detect_protocol_from(
        std::env::var("TERM").ok().as_deref(),
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var_os("KITTY_WINDOW_ID").is_some(),
        std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some(),
    )
}

pub fn detect_protocol_from(
    term: Option<&str>,
    term_program: Option<&str>,
    has_kitty_window: bool,
    in_multiplexer: bool,
) -> GraphicsProtocol {
    // Terminal multiplexers often swallow raw APC/DCS graphics escapes unless
    // explicitly configured, so default safely to crisp 24-bit half-blocks.
    if in_multiplexer {
        return GraphicsProtocol::Halfblock;
    }
    let term_l = term.unwrap_or("").to_ascii_lowercase();
    let prog_l = term_program.unwrap_or("").to_ascii_lowercase();

    if has_kitty_window
        || term_l.contains("kitty")
        || prog_l == "ghostty"
        || prog_l == "wezterm"
        || prog_l == "konsole"
    {
        return GraphicsProtocol::Kitty;
    }
    if term_l.contains("sixel")
        || term_l.starts_with("foot")
        || prog_l == "foot"
        || prog_l == "mlterm"
        || prog_l == "contour"
    {
        return GraphicsProtocol::Sixel;
    }
    GraphicsProtocol::Halfblock
}

/// Sample `src` over `viewport` into a reusable `dst` buffer (`out_w x out_h`).
/// Uses a zero-math memcpy fast path for 1:1 full frames, fast fixed-point
/// 16.16 nearest sampling when scaling full frames, and sub-pixel bilinear
/// interpolation only when Skydive zoom/crop is active.
pub fn sample_viewport_into(
    src: &RgbaImage,
    viewport: ViewportRect,
    out_w: u32,
    out_h: u32,
    dst: &mut RgbaImage,
) {
    let out_w = out_w.max(1);
    let out_h = out_h.max(1);
    if dst.width() != out_w || dst.height() != out_h {
        *dst = RgbaImage::new(out_w, out_h);
    }
    let sw = src.width();
    let sh = src.height();
    if sw == 0 || sh == 0 {
        return;
    }

    let is_full_frame = viewport.x.abs() < 0.01
        && viewport.y.abs() < 0.01
        && (viewport.w - sw as f32).abs() < 0.5
        && (viewport.h - sh as f32).abs() < 0.5;

    // Fast path 1: 1:1 full-frame memcpy (~0.15ms vs ~28ms float bilinear).
    if is_full_frame && out_w == sw && out_h == sh {
        dst.as_mut().copy_from_slice(src.as_raw());
        return;
    }

    let raw = src.as_raw();
    let dst_raw = dst.as_mut();
    let stride = sw as usize * 4;
    let dst_stride = out_w as usize * 4;

    // Fast path 2: fixed-point 16.16 nearest scaling for non-zoomed window resize.
    if is_full_frame {
        let step_x = ((sw as u64) << 16) / (out_w as u64);
        let step_y = ((sh as u64) << 16) / (out_h as u64);
        let max_sx = (sw - 1) as u64;
        let max_sy = (sh - 1) as u64;
        for y in 0..out_h as usize {
            let sy = (((y as u64) * step_y + (step_y >> 1)) >> 16).min(max_sy) as usize;
            let src_row = &raw[sy * stride..(sy + 1) * stride];
            let dst_row = &mut dst_raw[y * dst_stride..(y + 1) * dst_stride];
            let mut x_fp = step_x >> 1;
            for dst_px in dst_row.as_chunks_mut::<4>().0 {
                let sx = (x_fp >> 16).min(max_sx) as usize;
                let off = sx * 4;
                dst_px.copy_from_slice(&src_row[off..off + 4]);
                x_fp += step_x;
            }
        }
        return;
    }

    // Sub-pixel bilinear path for smooth Skydive camera pan/zoom.
    let max_x = (sw - 1) as f32;
    let max_y = (sh - 1) as f32;
    let step_x = viewport.w / out_w as f32;
    let step_y = viewport.h / out_h as f32;

    for y in 0..out_h {
        let sy = (viewport.y + (y as f32 + 0.5) * step_y - 0.5).clamp(0.0, max_y);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh as usize - 1);
        let fy = sy - y0 as f32;
        let inv_fy = 1.0 - fy;
        let row0 = y0 * stride;
        let row1 = y1 * stride;
        let dst_row = y as usize * dst_stride;

        for x in 0..out_w {
            let sx = (viewport.x + (x as f32 + 0.5) * step_x - 0.5).clamp(0.0, max_x);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw as usize - 1);
            let fx = sx - x0 as f32;
            let inv_fx = 1.0 - fx;

            let i00 = row0 + x0 * 4;
            let i10 = row0 + x1 * 4;
            let i01 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;

            let w00 = inv_fx * inv_fy;
            let w10 = fx * inv_fy;
            let w01 = inv_fx * fy;
            let w11 = fx * fy;

            let di = dst_row + x as usize * 4;
            dst_raw[di] = (raw[i00] as f32 * w00
                + raw[i10] as f32 * w10
                + raw[i01] as f32 * w01
                + raw[i11] as f32 * w11) as u8;
            dst_raw[di + 1] = (raw[i00 + 1] as f32 * w00
                + raw[i10 + 1] as f32 * w10
                + raw[i01 + 1] as f32 * w01
                + raw[i11 + 1] as f32 * w11) as u8;
            dst_raw[di + 2] = (raw[i00 + 2] as f32 * w00
                + raw[i10 + 2] as f32 * w10
                + raw[i01 + 2] as f32 * w01
                + raw[i11 + 2] as f32 * w11) as u8;
            dst_raw[di + 3] = 255;
        }
    }
}

/// Sub-pixel bilinear crop and scale from `src` over `viewport` into `(out_w, out_h)`.
/// Keeps slow camera pans/zooms silky smooth with zero integer-pixel snapping.
pub fn sample_viewport(
    src: &RgbaImage,
    viewport: ViewportRect,
    out_w: u32,
    out_h: u32,
) -> RgbaImage {
    let mut dst = RgbaImage::new(out_w.max(1), out_h.max(1));
    sample_viewport_into(src, viewport, out_w, out_h, &mut dst);
    dst
}

/// Render an `RgbaImage` using 24-bit TrueColor Unicode upper half-blocks (`▀`).
/// Every terminal row encodes 2 vertical pixels (foreground = top, background = bottom).
pub fn render_halfblock(img: &RgbaImage, top_row: u16, left_col: u16, out: &mut String) {
    let w = img.width() as usize;
    let h = img.height() as usize;
    let raw = img.as_raw();
    let rows = h.div_ceil(2);

    for row in 0..rows {
        let _ = write!(out, "\x1b[{};{}H", top_row + row as u16, left_col);
        let y_top = row * 2;
        let y_bot = (y_top + 1).min(h.saturating_sub(1));
        let top_off = y_top * w * 4;
        let bot_off = y_bot * w * 4;

        let mut last_fg: Option<[u8; 3]> = None;
        let mut last_bg: Option<[u8; 3]> = None;

        for x in 0..w {
            let ti = top_off + x * 4;
            let bi = bot_off + x * 4;
            let fg = [raw[ti], raw[ti + 1], raw[ti + 2]];
            let bg = [raw[bi], raw[bi + 1], raw[bi + 2]];

            if fg == bg {
                if last_bg != Some(bg) {
                    let _ = write!(out, "\x1b[48;2;{};{};{}m", bg[0], bg[1], bg[2]);
                    last_bg = Some(bg);
                }
                out.push(' ');
            } else {
                if last_fg != Some(fg) {
                    let _ = write!(out, "\x1b[38;2;{};{};{}m", fg[0], fg[1], fg[2]);
                    last_fg = Some(fg);
                }
                if last_bg != Some(bg) {
                    let _ = write!(out, "\x1b[48;2;{};{};{}m", bg[0], bg[1], bg[2]);
                    last_bg = Some(bg);
                }
                out.push('▀');
            }
        }
        out.push_str("\x1b[0m");
    }
}

/// Render an `RgbaImage` via Kitty Graphics Protocol (fast PNG, chunked APC,
/// in-place image ID 1 replacement with `q=2` quiet mode).
pub fn render_kitty(
    img: &RgbaImage,
    top_row: u16,
    left_col: u16,
    cols: u16,
    rows: u16,
    out: &mut String,
) {
    let w = img.width();
    let h = img.height();
    let mut png_bytes = Cursor::new(Vec::with_capacity(
        (w as usize * h as usize).clamp(4096, 512 * 1024),
    ));
    let encoder =
        PngEncoder::new_with_quality(&mut png_bytes, CompressionType::Fast, PngFilterType::Sub);
    if encoder
        .write_image(img.as_raw(), w, h, ExtendedColorType::Rgba8)
        .is_err()
    {
        return;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(png_bytes.into_inner());
    let _ = write!(out, "\x1b[{top_row};{left_col}H");

    const CHUNK_SIZE: usize = 4096;
    let total = encoded.len();
    let mut offset = 0;
    let mut first = true;
    while offset < total {
        let end = (offset + CHUNK_SIZE).min(total);
        let more = if end < total { 1 } else { 0 };
        let chunk = &encoded[offset..end];
        if first {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,i=1,q=2,C=1,c={cols},r={rows},m={more};{chunk}\x1b\\"
            );
            first = false;
        } else {
            let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
        }
        offset = end;
    }
}

/// Clear any active Kitty graphics placements cleanly.
pub fn clear_kitty(out: &mut String) {
    out.push_str("\x1b_Ga=d,d=A,q=2\x1b\\");
}

/// Render an `RgbaImage` via pure-Rust Sixel Graphics Protocol using a crisp
/// 6x6x6 color cube (216 colors) with active-palette pruning and RLE bands.
pub fn render_sixel(img: &RgbaImage, top_row: u16, left_col: u16, out: &mut String) {
    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 {
        return;
    }
    let raw = img.as_raw();

    // Map each pixel to a 6x6x6 cube index (0..216) and track active palette entries.
    let mut indices = vec![0u8; w * h];
    let mut used = [false; 216];
    for (idx, px) in raw.as_chunks::<4>().0.iter().enumerate() {
        let r = ((u16::from(px[0]) * 5 + 127) / 255) as u8;
        let g = ((u16::from(px[1]) * 5 + 127) / 255) as u8;
        let b = ((u16::from(px[2]) * 5 + 127) / 255) as u8;
        let ci = r * 36 + g * 6 + b;
        indices[idx] = ci;
        used[ci as usize] = true;
    }

    let _ = write!(out, "\x1b[{top_row};{left_col}H\x1bP0;1;0q\"1;1;{w};{h}");

    // Emit palette definitions only for colors present in this frame.
    for (ci, &is_used) in used.iter().enumerate() {
        if !is_used {
            continue;
        }
        let r = (ci / 36) * 20;
        let g = ((ci / 6) % 6) * 20;
        let b = (ci % 6) * 20;
        let _ = write!(out, "#{ci};2;{r};{g};{b}");
    }

    // Encode horizontal bands of 6 vertical pixels.
    let mut band_colors = [false; 216];
    let mut line_bits = vec![0u8; w];
    for band_y in (0..h).step_by(6) {
        let band_h = (h - band_y).min(6);
        band_colors.fill(false);
        for dy in 0..band_h {
            let row_off = (band_y + dy) * w;
            for x in 0..w {
                band_colors[indices[row_off + x] as usize] = true;
            }
        }

        let mut first_color_in_band = true;
        for (ci, &present) in band_colors.iter().enumerate() {
            if !present {
                continue;
            }
            if !first_color_in_band {
                out.push('$'); // carriage return within same 6px band
            }
            first_color_in_band = false;
            let _ = write!(out, "#{ci}");

            line_bits.fill(0);
            for dy in 0..band_h {
                let bit = 1u8 << dy;
                let row_off = (band_y + dy) * w;
                for x in 0..w {
                    if indices[row_off + x] as usize == ci {
                        line_bits[x] |= bit;
                    }
                }
            }

            // RLE encode sixel characters ('?' + 6-bit mask)
            let mut x = 0;
            while x < w {
                let ch = (line_bits[x] + 63) as char;
                let mut run = 1usize;
                while x + run < w && line_bits[x + run] == line_bits[x] {
                    run += 1;
                }
                if run >= 4 {
                    let _ = write!(out, "!{run}{ch}");
                } else {
                    for _ in 0..run {
                        out.push(ch);
                    }
                }
                x += run;
            }
        }
        if band_y + 6 < h {
            out.push('-'); // graphics newline to next 6px band
        }
    }
    out.push_str("\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn protocol_auto_detection_handles_kitty_sixel_multiplexer_and_fallback() {
        assert_eq!(
            detect_protocol_from(Some("xterm-kitty"), None, true, false),
            GraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_protocol_from(Some("xterm-256color"), Some("ghostty"), false, false),
            GraphicsProtocol::Kitty
        );
        assert_eq!(
            detect_protocol_from(Some("foot"), None, false, false),
            GraphicsProtocol::Sixel
        );
        assert_eq!(
            detect_protocol_from(Some("xterm-kitty"), None, true, true),
            GraphicsProtocol::Halfblock
        );
        assert_eq!(
            detect_protocol_from(Some("xterm-256color"), Some("Alacritty"), false, false),
            GraphicsProtocol::Halfblock
        );
    }

    #[test]
    fn halfblock_kitty_and_sixel_renderers_produce_valid_escape_sequences() {
        let mut img = RgbaImage::from_pixel(16, 12, Rgba([20, 40, 80, 255]));
        for y in 0..6 {
            for x in 0..8 {
                img.put_pixel(x, y, Rgba([255, 80, 30, 255]));
            }
        }

        let mut hb = String::new();
        render_halfblock(&img, 2, 1, &mut hb);
        assert!(hb.contains("\x1b[2;1H"));
        assert!(hb.contains("\x1b[38;2;") || hb.contains("\x1b[48;2;"));
        assert!(hb.ends_with("\x1b[0m"));

        let mut kt = String::new();
        render_kitty(&img, 2, 1, 16, 6, &mut kt);
        assert!(kt.contains("\x1b_Ga=T,f=100,i=1,q=2,C=1,c=16,r=6,m=0;"));
        assert!(kt.ends_with("\x1b\\"));

        let mut sx = String::new();
        render_sixel(&img, 2, 1, &mut sx);
        assert!(sx.contains("\x1bP0;1;0q\"1;1;16;12"));
        assert!(sx.ends_with("\x1b\\"));
    }

    #[test]
    fn sample_viewport_bilinear_crop_preserves_colors_and_dimensions() {
        let mut src = RgbaImage::from_pixel(40, 20, Rgba([10, 20, 30, 255]));
        for y in 10..20 {
            for x in 20..40 {
                src.put_pixel(x, y, Rgba([200, 100, 50, 255]));
            }
        }
        let cropped = sample_viewport(
            &src,
            ViewportRect {
                x: 20.0,
                y: 10.0,
                w: 20.0,
                h: 10.0,
            },
            10,
            5,
        );
        assert_eq!(cropped.dimensions(), (10, 5));
        assert_eq!(cropped.get_pixel(5, 2), &Rgba([200, 100, 50, 255]));
    }
}
