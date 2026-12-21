//! Pure-Rust screenshot processing, overlays, and PNG/JPEG encoding.
//!
//! Replaces `grim`, ImageMagick `convert`, and ImageMagick `import`.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use sha2::{Digest, Sha256};
use unbox_core::{Error, ImageFormat, Rect, Result, SampleColor};

/// Compute the tight bounding box `[x, y, width, height]` of differing pixels
/// between two RGBA8 frames of the same dimensions, or `None` if identical.
pub fn diff_rgba_bbox(before: &[u8], after: &[u8], width: u32, height: u32) -> Option<[u32; 4]> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w.checked_mul(4)?;
    let total_bytes = row_bytes.checked_mul(h)?;
    if before.len() != after.len() || before.len() < total_bytes {
        return None;
    }
    if w == 0 || h == 0 {
        return None;
    }
    let before = &before[..total_bytes];
    let after = &after[..total_bytes];
    if before == after {
        return None;
    }

    // Scan top-down for the first differing row (min_y).
    let mut min_y = 0usize;
    while min_y < h {
        let s = min_y * row_bytes;
        let e = s + row_bytes;
        if before[s..e] != after[s..e] {
            break;
        }
        min_y += 1;
    }
    if min_y == h {
        return None;
    }

    // Scan bottom-up for the last differing row (max_y).
    let mut max_y = h - 1;
    while max_y > min_y {
        let s = max_y * row_bytes;
        let e = s + row_bytes;
        if before[s..e] != after[s..e] {
            break;
        }
        max_y -= 1;
    }

    // Narrow [min_x, max_x] across differing rows in [min_y..=max_y].
    let mut min_x = w;
    let mut max_x = 0usize;
    for y in min_y..=max_y {
        let s = y * row_bytes;
        let b_row = &before[s..s + row_bytes];
        let a_row = &after[s..s + row_bytes];
        if b_row == a_row {
            continue;
        }
        // Left edge: scan only 0..min_x forward.
        if min_x > 0 {
            let left_end = min_x * 4;
            for (x, (bp, ap)) in b_row[..left_end]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(a_row[..left_end].as_chunks::<4>().0.iter())
                .enumerate()
            {
                if bp != ap {
                    min_x = x;
                    if x > max_x {
                        max_x = x;
                    }
                    break;
                }
            }
        }
        // Right edge: scan only (max_x + 1)..w backward.
        if max_x + 1 < w {
            let right_start = (max_x + 1) * 4;
            for (offset, (bp, ap)) in b_row[right_start..]
                .as_chunks::<4>()
                .0
                .iter()
                .rev()
                .zip(a_row[right_start..].as_chunks::<4>().0.iter().rev())
                .enumerate()
            {
                if bp != ap {
                    let x = w - 1 - offset;
                    max_x = x;
                    if x < min_x {
                        min_x = x;
                    }
                    break;
                }
            }
        }
        if min_x == 0 && max_x + 1 == w {
            break;
        }
    }

    Some([
        min_x as u32,
        min_y as u32,
        (max_x - min_x + 1) as u32,
        (max_y - min_y + 1) as u32,
    ])
}

/// Sample RGB hex colors from an RGBA8 buffer at the requested `[x, y]` points.
pub fn sample_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    points: &[[i32; 2]],
) -> Result<Vec<SampleColor>> {
    let mut out = Vec::with_capacity(points.len());
    for &[x, y] in points {
        if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
            return Err(Error::InvalidArgument(format!(
                "sample point [{x}, {y}] outside image {width}x{height}"
            )));
        }
        let idx = (y as usize * width as usize + x as usize) * 4;
        let r = rgba[idx];
        let g = rgba[idx + 1];
        let b = rgba[idx + 2];
        out.push(SampleColor {
            x,
            y,
            hex: format!("#{r:02X}{g:02X}{b:02X}"),
            rgb: [r, g, b],
        });
    }
    Ok(out)
}

pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

/// Crop, optionally scale, optionally draw coordinate grid/crosshair, and encode
/// RGBA framebuffer bytes to PNG or JPEG in pure Rust.
#[allow(clippy::too_many_arguments)]
pub fn process_rgba(
    rgba: Vec<u8>,
    src_width: u32,
    src_height: u32,
    region: Option<Rect>,
    scale: f32,
    format: ImageFormat,
    quality: u8,
    grid: u32,
    mark: Option<[i32; 2]>,
) -> Result<EncodedImage> {
    if !(0.1..=4.0).contains(&scale) || !scale.is_finite() {
        return Err(Error::InvalidArgument(
            "scale must be between 0.1 and 4.0".into(),
        ));
    }
    if !(1..=100).contains(&quality) {
        return Err(Error::InvalidArgument(
            "quality must be between 1 and 100".into(),
        ));
    }

    let mut img = RgbaImage::from_raw(src_width, src_height, rgba)
        .ok_or_else(|| Error::Protocol("framebuffer size mismatch".into()))?;

    if let Some(r) = region {
        if r.x < 0
            || r.y < 0
            || r.width == 0
            || r.height == 0
            || r.x as u32 + r.width > src_width
            || r.y as u32 + r.height > src_height
        {
            return Err(Error::InvalidArgument(format!(
                "region [{}, {}, {}, {}] outside image {}x{}",
                r.x, r.y, r.width, r.height, src_width, src_height
            )));
        }
        img = image::imageops::crop_imm(&img, r.x as u32, r.y as u32, r.width, r.height).to_image();
    }

    if (scale - 1.0).abs() > f32::EPSILON {
        if grid > 0 || mark.is_some() {
            return Err(Error::InvalidArgument(
                "grid and mark require scale=1".into(),
            ));
        }
        let nw = ((img.width() as f32) * scale).round().max(1.0) as u32;
        let nh = ((img.height() as f32) * scale).round().max(1.0) as u32;
        img = image::imageops::resize(&img, nw, nh, FilterType::Triangle);
    }

    if grid > 0 {
        draw_grid(&mut img, grid.max(20));
    }
    if let Some([mx, my]) = mark {
        if mx < 0 || my < 0 || mx >= img.width() as i32 || my >= img.height() as i32 {
            return Err(Error::InvalidArgument(
                "mark coordinates must be inside the image".into(),
            ));
        }
        draw_mark(&mut img, mx, my);
    }

    let width = img.width();
    let height = img.height();
    let bytes = encode(&img, format, quality)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));

    Ok(EncodedImage {
        bytes,
        width,
        height,
        sha256: digest[..16].to_string(),
    })
}

fn encode(img: &RgbaImage, format: ImageFormat, quality: u8) -> Result<Vec<u8>> {
    let w = img.width();
    let h = img.height();
    let pixels = w as usize * h as usize;
    match format {
        ImageFormat::Png => {
            let mut out = Cursor::new(Vec::with_capacity(pixels.clamp(4096, 2 * 1024 * 1024)));
            let encoder =
                PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::Sub);
            encoder
                .write_image(img.as_raw(), w, h, ExtendedColorType::Rgba8)
                .map_err(|err| Error::Protocol(format!("png encode failed: {err}")))?;
            Ok(out.into_inner())
        }
        ImageFormat::Jpeg => {
            let mut rgb = Vec::with_capacity(pixels * 3);
            for px in img.as_raw().as_chunks::<4>().0 {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
            }
            let mut out = Cursor::new(Vec::with_capacity((pixels / 4).max(4096)));
            let mut encoder = JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
            encoder
                .encode(&rgb, w, h, ExtendedColorType::Rgb8)
                .map_err(|err| Error::Protocol(format!("jpeg encode failed: {err}")))?;
            Ok(out.into_inner())
        }
    }
}

fn blend_pixel(img: &mut RgbaImage, x: i32, y: i32, color: Rgba<u8>) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let dst = img.get_pixel_mut(x as u32, y as u32);
    let a = color[3] as f32 / 255.0;
    let inv = 1.0 - a;
    dst[0] = (color[0] as f32 * a + dst[0] as f32 * inv) as u8;
    dst[1] = (color[1] as f32 * a + dst[1] as f32 * inv) as u8;
    dst[2] = (color[2] as f32 * a + dst[2] as f32 * inv) as u8;
    dst[3] = 255;
}

fn draw_grid(img: &mut RgbaImage, step: u32) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    let line = Rgba([255, 59, 48, 155]);
    let sub_line = Rgba([255, 255, 255, 70]);
    let label_bg = Rgba([0, 0, 0, 185]);
    let label_fg = Rgba([255, 214, 10, 255]);

    // Draw a subtle dashed half-step sub-grid when step >= 40 so dense UI
    // controls are easy to measure without cluttering the image.
    if step >= 40 {
        let half = (step / 2) as i32;
        let step_i = step as i32;
        for x in (half..w).step_by(half as usize) {
            if x % step_i == 0 {
                continue;
            }
            for y in 0..h {
                if (y / 4) % 2 == 0 {
                    blend_pixel(img, x, y, sub_line);
                }
            }
        }
        for y in (half..h).step_by(half as usize) {
            if y % step_i == 0 {
                continue;
            }
            for x in 0..w {
                if (x / 4) % 2 == 0 {
                    blend_pixel(img, x, y, sub_line);
                }
            }
        }
    }

    for x in (step as i32..w).step_by(step as usize) {
        for y in 0..h {
            blend_pixel(img, x, y, line);
        }
        draw_label(img, x + 2, 2, &x.to_string(), label_fg, label_bg);
    }
    for y in (step as i32..h).step_by(step as usize) {
        for x in 0..w {
            blend_pixel(img, x, y, line);
        }
        draw_label(img, 2, y + 2, &y.to_string(), label_fg, label_bg);
    }
}

fn draw_mark(img: &mut RgbaImage, cx: i32, cy: i32) {
    let red = Rgba([255, 59, 48, 255]);
    let yellow = Rgba([255, 214, 10, 255]);
    let bg = Rgba([0, 0, 0, 200]);

    for d in -14..=14 {
        blend_pixel(img, cx + d, cy, red);
        blend_pixel(img, cx, cy + d, red);
    }
    // Draw small circle around (cx, cy) with radius 10
    for angle in 0..72 {
        let rad = (angle as f32) * std::f32::consts::TAU / 72.0;
        let px = cx + (rad.cos() * 10.0).round() as i32;
        let py = cy + (rad.sin() * 10.0).round() as i32;
        blend_pixel(img, px, py, red);
    }
    draw_label(
        img,
        cx + 14,
        (cy - 12).max(2),
        &format!("{cx},{cy}"),
        yellow,
        bg,
    );
}

/// Tiny built-in 3x5 bitmap font for digits and `,` (zero font dependencies).
fn glyph(ch: char) -> [u8; 5] {
    match ch {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        ',' => [0b000, 0b000, 0b000, 0b010, 0b100],
        _ => [0; 5],
    }
}

fn draw_label(img: &mut RgbaImage, x: i32, y: i32, text: &str, fg: Rgba<u8>, bg: Rgba<u8>) {
    let total_w = (text.len() as i32) * 4 + 2;
    for dy in 0..7 {
        for dx in 0..total_w {
            blend_pixel(img, x + dx, y + dy, bg);
        }
    }
    let mut cursor = x + 1;
    for ch in text.chars() {
        let rows = glyph(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..3 {
                if (bits >> (2 - rx)) & 1 == 1 {
                    blend_pixel(img, cursor + rx, y + 1 + ry as i32, fg);
                }
            }
        }
        cursor += 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_bbox_finds_changed_region_and_none_when_equal() {
        let a = vec![10u8; 4 * 10 * 10];
        let mut b = a.clone();
        assert_eq!(diff_rgba_bbox(&a, &b, 10, 10), None);
        // Flip pixels at (2, 3) and (6, 7)
        b[(3 * 10 + 2) * 4] = 250;
        b[(7 * 10 + 6) * 4 + 1] = 200;
        assert_eq!(diff_rgba_bbox(&a, &b, 10, 10), Some([2, 3, 5, 5]));
    }

    #[test]
    fn diff_bbox_edge_narrowing_and_boundaries() {
        let set_px = |buf: &mut [u8], w: usize, x: usize, y: usize, v: u8| {
            buf[(y * w + x) * 4] = v;
        };

        // Zero dimensions
        assert_eq!(diff_rgba_bbox(&[], &[], 0, 10), None);
        assert_eq!(diff_rgba_bbox(&[], &[], 10, 0), None);

        // Single corner pixel at (0, 0) and (9, 9)
        let a = vec![0u8; 4 * 10 * 10];
        let mut b = a.clone();
        set_px(&mut b, 10, 0, 0, 1);
        assert_eq!(diff_rgba_bbox(&a, &b, 10, 10), Some([0, 0, 1, 1]));

        let mut c = a.clone();
        set_px(&mut c, 10, 9, 9, 1);
        assert_eq!(diff_rgba_bbox(&a, &c, 10, 10), Some([9, 9, 1, 1]));

        // Full-width span on interior row while top/bottom differing rows are narrower
        let mut d = a.clone();
        set_px(&mut d, 10, 5, 1, 1);
        set_px(&mut d, 10, 0, 4, 1);
        set_px(&mut d, 10, 9, 4, 1);
        set_px(&mut d, 10, 4, 8, 1);
        assert_eq!(diff_rgba_bbox(&a, &d, 10, 10), Some([0, 1, 10, 8]));

        // Narrow right/left updates across separate rows
        let mut e = a.clone();
        set_px(&mut e, 10, 4, 2, 1);
        set_px(&mut e, 10, 2, 3, 1);
        set_px(&mut e, 10, 7, 5, 1);
        set_px(&mut e, 10, 5, 6, 1);
        assert_eq!(diff_rgba_bbox(&a, &e, 10, 10), Some([2, 2, 6, 5]));
    }

    #[test]
    fn encode_png_and_jpeg_produce_valid_headers() {
        let img = RgbaImage::from_pixel(4, 4, Rgba([12, 34, 56, 255]));
        let png = encode(&img, ImageFormat::Png, 85).expect("png encode");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let jpg = encode(&img, ImageFormat::Jpeg, 85).expect("jpeg encode");
        assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]));
    }

    #[test]
    fn sample_rgba_returns_exact_hex() {
        let mut buf = vec![0u8; 4 * 4 * 4];
        let idx = (2 * 4 + 1) * 4;
        buf[idx] = 0xFF;
        buf[idx + 1] = 0xCC;
        buf[idx + 2] = 0x08;
        buf[idx + 3] = 0xFF;
        let res = sample_rgba(&buf, 4, 4, &[[1, 2]]).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].hex, "#FFCC08");
        assert_eq!(res[0].rgb, [255, 204, 8]);
    }
}
