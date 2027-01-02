//! Pure-Rust screenshot processing, overlays, and PNG/JPEG encoding.
//!
//! Replaces `grim`, ImageMagick `convert`, and ImageMagick `import`.

use std::io::Cursor;

use gamut_core::{Dimensions, EncodeImage, ImageRef, Rgb8};
use gamut_jpeg::{ChromaSubsampling, JpegEncoder as GamutJpegEncoder, Process, ProgressiveScript};
use gamut_webp::{Effort, WebpEncoder};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use sha2::{Digest, Sha256};
use unbox_core::{ColorMatch, Error, ImageFormat, Rect, RegionCropMeta, Result, SampleColor};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffStats {
    pub bbox: [u32; 4],
    pub changed_pixels: u64,
    pub changed_pct: f64,
}

/// Compute tight bounding box, changed pixel count, and changed percentage
/// between two RGBA8 frames, ignoring sub-threshold per-channel noise
/// (`<= channel_tol`, useful for GPU dithering/AA jitter).
pub fn diff_rgba_stats(
    before: &[u8],
    after: &[u8],
    width: u32,
    height: u32,
    channel_tol: u8,
) -> Option<DiffStats> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w.checked_mul(4)?;
    let total_bytes = row_bytes.checked_mul(h)?;
    if before.len() != after.len() || before.len() < total_bytes || w == 0 || h == 0 {
        return None;
    }
    let before = &before[..total_bytes];
    let after = &after[..total_bytes];
    if before == after {
        return None;
    }

    let mut min_x = w;
    let mut max_x = 0usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    let mut changed_pixels = 0u64;

    for y in 0..h {
        let s = y * row_bytes;
        let b_row = &before[s..s + row_bytes];
        let a_row = &after[s..s + row_bytes];
        if b_row == a_row {
            continue;
        }
        let mut row_hit = false;
        for (x, (bp, ap)) in b_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(a_row.as_chunks::<4>().0.iter())
            .enumerate()
        {
            let diff = if channel_tol == 0 {
                bp != ap
            } else {
                bp[0].abs_diff(ap[0]) > channel_tol
                    || bp[1].abs_diff(ap[1]) > channel_tol
                    || bp[2].abs_diff(ap[2]) > channel_tol
                    || bp[3].abs_diff(ap[3]) > channel_tol
            };
            if diff {
                changed_pixels += 1;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                row_hit = true;
            }
        }
        if row_hit {
            if y < min_y {
                min_y = y;
            }
            max_y = y;
        }
    }

    if changed_pixels == 0 {
        return None;
    }
    let total_pixels = (w as u64) * (h as u64);
    let pct = ((changed_pixels as f64 * 100.0 / total_pixels as f64) * 100.0).round() / 100.0;
    Some(DiffStats {
        bbox: [
            min_x as u32,
            min_y as u32,
            (max_x - min_x + 1) as u32,
            (max_y - min_y + 1) as u32,
        ],
        changed_pixels,
        changed_pct: pct,
    })
}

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
    let total_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| Error::Protocol("framebuffer size mismatch".into()))?;
    if rgba.len() < total_bytes {
        return Err(Error::Protocol("framebuffer size mismatch".into()));
    }
    let mut out = Vec::with_capacity(points.len());
    for &[x, y] in points {
        if x < 0 || y < 0 || (x as u32) >= width || (y as u32) >= height {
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

/// Parse `#RRGGBB` or `RRGGBB` into `[r, g, b]`.
pub fn parse_hex_rgb(raw: &str) -> Result<[u8; 3]> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidArgument(format!(
            "invalid hex color '{raw}'; expected '#RRGGBB'"
        )));
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(0);
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(0);
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(0);
    Ok([r, g, b])
}

/// Pure-Rust O(1)-memory single-pass color search over an RGBA8 buffer.
/// Returns match count, percentage, screen-absolute bounding box, and centroid.
pub fn find_color_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    origin: [i32; 2],
    raw_hex: &str,
    tolerance: u8,
) -> Result<ColorMatch> {
    let [tr, tg, tb] = parse_hex_rgb(raw_hex)?;
    let norm_hex = format!("#{tr:02X}{tg:02X}{tb:02X}");
    let Some(total_pixels) = (width as usize).checked_mul(height as usize) else {
        return Ok(ColorMatch {
            hex: norm_hex,
            tolerance,
            found: false,
            count: 0,
            pct: 0.0,
            bbox: None,
            centroid: None,
        });
    };
    let Some(total_bytes) = total_pixels.checked_mul(4) else {
        return Ok(ColorMatch {
            hex: norm_hex,
            tolerance,
            found: false,
            count: 0,
            pct: 0.0,
            bbox: None,
            centroid: None,
        });
    };
    if total_pixels == 0 || rgba.len() < total_bytes {
        return Ok(ColorMatch {
            hex: norm_hex,
            tolerance,
            found: false,
            count: 0,
            pct: 0.0,
            bbox: None,
            centroid: None,
        });
    }

    let mut count = 0u64;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut sum_x = 0u64;
    let mut sum_y = 0u64;

    let w = width as usize;
    for y in 0..height as usize {
        let row = &rgba[y * w * 4..(y + 1) * w * 4];
        for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
            if px[0].abs_diff(tr) <= tolerance
                && px[1].abs_diff(tg) <= tolerance
                && px[2].abs_diff(tb) <= tolerance
            {
                let ux = x as u32;
                let uy = y as u32;
                count += 1;
                if ux < min_x {
                    min_x = ux;
                }
                if ux > max_x {
                    max_x = ux;
                }
                if uy < min_y {
                    min_y = uy;
                }
                if uy > max_y {
                    max_y = uy;
                }
                sum_x += ux as u64;
                sum_y += uy as u64;
            }
        }
    }

    if count == 0 {
        return Ok(ColorMatch {
            hex: norm_hex,
            tolerance,
            found: false,
            count: 0,
            pct: 0.0,
            bbox: None,
            centroid: None,
        });
    }

    let pct = ((count as f64 / total_pixels as f64) * 10_000.0).round() / 100.0;
    let bx = (i64::from(origin[0]) + i64::from(min_x)).clamp(0, i64::from(u32::MAX)) as u32;
    let by = (i64::from(origin[1]) + i64::from(min_y)).clamp(0, i64::from(u32::MAX)) as u32;
    let bbox = [bx, by, max_x - min_x + 1, max_y - min_y + 1];
    let cx = (i64::from(origin[0]) + (sum_x / count) as i64).clamp(0, i64::from(u32::MAX)) as u32;
    let cy = (i64::from(origin[1]) + (sum_y / count) as i64).clamp(0, i64::from(u32::MAX)) as u32;

    Ok(ColorMatch {
        hex: norm_hex,
        tolerance,
        found: true,
        count,
        pct,
        bbox: Some(bbox),
        centroid: Some([cx, cy]),
    })
}

/// Maximum regions allowed in a single multi-region contact-sheet capture.
pub const MAX_MULTI_REGIONS: usize = 8;
/// Hard output pixel cap on a stitched contact sheet (prevents OOM).
const MAX_CONTACT_SHEET_PIXELS: u64 = 3840 * 2160;
/// Maximum allowed coordinate grid spacing in pixels.
pub const MAX_GRID_STEP: u32 = 4096;

/// Crop 1..=8 screen regions from a single RGBA framebuffer, draw optional
/// screen-aligned coordinate grids on each tile, and stitch them into a single
/// labeled contact-sheet image with bounded memory.
#[allow(clippy::too_many_arguments)]
pub fn process_regions_rgba(
    rgba: &[u8],
    src_width: u32,
    src_height: u32,
    regions: &[Rect],
    scale: f32,
    format: ImageFormat,
    quality: u8,
    grid: u32,
) -> Result<(EncodedImage, Vec<RegionCropMeta>)> {
    if regions.is_empty() || regions.len() > MAX_MULTI_REGIONS {
        return Err(Error::InvalidArgument(format!(
            "regions must contain between 1 and {MAX_MULTI_REGIONS} rectangles"
        )));
    }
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
    if grid > MAX_GRID_STEP {
        return Err(Error::InvalidArgument(format!(
            "grid step must be at most {MAX_GRID_STEP}"
        )));
    }

    const PAD: u32 = 8;
    const HEADER_H: u32 = 16;
    const MAX_ROW_W: u32 = 2048;

    // Validate all region bounds and compute contact-sheet layout + pixel cap
    // BEFORE allocating or resizing any tile images to prevent OOM.
    let mut scaled_dims: Vec<(u32, u32)> = Vec::with_capacity(regions.len());
    let mut placements: Vec<(u32, u32)> = Vec::with_capacity(regions.len());
    let mut cur_x = PAD;
    let mut cur_y = PAD;
    let mut row_h = 0u32;
    let mut total_w = 0u32;
    for (idx, r) in regions.iter().enumerate() {
        if r.x < 0
            || r.y < 0
            || r.width == 0
            || r.height == 0
            || (r.x as u32)
                .checked_add(r.width)
                .is_none_or(|end| end > src_width)
            || (r.y as u32)
                .checked_add(r.height)
                .is_none_or(|end| end > src_height)
        {
            return Err(Error::InvalidArgument(format!(
                "regions[{idx}] [{}, {}, {}, {}] outside image {src_width}x{src_height}",
                r.x, r.y, r.width, r.height
            )));
        }
        let (tw, th) = if (scale - 1.0).abs() > f32::EPSILON {
            (
                ((r.width as f32) * scale).round().max(1.0) as u32,
                ((r.height as f32) * scale).round().max(1.0) as u32,
            )
        } else {
            (r.width, r.height)
        };
        scaled_dims.push((tw, th));
        let cell_w = tw.max(120);
        let cell_h = HEADER_H.saturating_add(th);
        if cur_x > PAD && cur_x.saturating_add(cell_w).saturating_add(PAD) > MAX_ROW_W {
            cur_y = cur_y.saturating_add(row_h.saturating_add(PAD));
            cur_x = PAD;
            row_h = 0;
        }
        placements.push((cur_x, cur_y));
        cur_x = cur_x.saturating_add(cell_w.saturating_add(PAD));
        total_w = total_w.max(cur_x);
        row_h = row_h.max(cell_h);
    }
    let total_h = cur_y.saturating_add(row_h.saturating_add(PAD));
    if (total_w as u64).saturating_mul(total_h as u64) > MAX_CONTACT_SHEET_PIXELS {
        return Err(Error::InvalidArgument(format!(
            "combined regions canvas {total_w}x{total_h} exceeds 3840x2160 pixel limit; reduce scale or region sizes"
        )));
    }

    let src_img = RgbaImage::from_raw(src_width, src_height, rgba.to_vec())
        .ok_or_else(|| Error::Protocol("framebuffer size mismatch".into()))?;

    let mut sheet = RgbaImage::from_pixel(total_w, total_h, Rgba([16, 20, 28, 255]));
    let mut metas = Vec::with_capacity(regions.len());
    for (idx, ((r, (nw, nh)), (px, py))) in
        regions.iter().zip(scaled_dims).zip(placements).enumerate()
    {
        let mut tile =
            image::imageops::crop_imm(&src_img, r.x as u32, r.y as u32, r.width, r.height)
                .to_image();
        let tile_hash = format!("{:x}", Sha256::digest(tile.as_raw()))[..16].to_string();
        if (scale - 1.0).abs() > f32::EPSILON {
            tile = image::imageops::resize(&tile, nw, nh, FilterType::Triangle);
        }
        if grid > 0 {
            draw_grid(
                &mut tile,
                grid.max(20),
                r.x,
                r.y,
                r.width as i32,
                r.height as i32,
                scale,
            );
        }
        let label = format!("{idx}:{},{} {}x{}", r.x, r.y, r.width, r.height);
        draw_label(
            &mut sheet,
            px as i32,
            py as i32 + 2,
            &label,
            Rgba([0, 245, 212, 255]),
            Rgba([22, 30, 44, 240]),
            1,
        );
        let img_y = py + HEADER_H;
        image::imageops::overlay(&mut sheet, &tile, px as i64, img_y as i64);
        metas.push(RegionCropMeta {
            index: idx,
            rect: [r.x, r.y, r.width as i32, r.height as i32],
            tile_origin: [px, img_y],
            width: tile.width(),
            height: tile.height(),
            sha256: tile_hash,
        });
    }

    let bytes = encode(&sheet, format, quality)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    Ok((
        EncodedImage {
            bytes,
            width: sheet.width(),
            height: sheet.height(),
            sha256: digest[..16].to_string(),
        },
        metas,
    ))
}

pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy)]
pub struct CursorOverlay {
    /// Cursor position in the cropped (pre-scale) image coordinate space.
    pub x: i32,
    pub y: i32,
    /// True screen-space coordinate displayed on edge guide badges.
    pub label_x: i32,
    pub label_y: i32,
}

/// Crop, optionally scale, optionally draw coordinate grid, cursor crosshair,
/// and mark overlays, and encode RGBA framebuffer bytes to PNG or JPEG.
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
    cursor: Option<CursorOverlay>,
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
    if grid > MAX_GRID_STEP {
        return Err(Error::InvalidArgument(format!(
            "grid step must be at most {MAX_GRID_STEP}"
        )));
    }

    let mut img = RgbaImage::from_raw(src_width, src_height, rgba)
        .ok_or_else(|| Error::Protocol("framebuffer size mismatch".into()))?;

    if let Some([mx, my]) = mark
        && (mx < 0 || my < 0 || (mx as u32) >= src_width || (my as u32) >= src_height)
    {
        return Err(Error::InvalidArgument(format!(
            "mark [{mx}, {my}] outside image {src_width}x{src_height}"
        )));
    }

    if let Some(r) = region {
        if r.x < 0
            || r.y < 0
            || r.width == 0
            || r.height == 0
            || (r.x as u32)
                .checked_add(r.width)
                .is_none_or(|end| end > src_width)
            || (r.y as u32)
                .checked_add(r.height)
                .is_none_or(|end| end > src_height)
        {
            return Err(Error::InvalidArgument(format!(
                "region [{}, {}, {}, {}] outside image {}x{}",
                r.x, r.y, r.width, r.height, src_width, src_height
            )));
        }
        img = image::imageops::crop_imm(&img, r.x as u32, r.y as u32, r.width, r.height).to_image();
    }

    let pre_scale_w = img.width() as i32;
    let pre_scale_h = img.height() as i32;

    if (scale - 1.0).abs() > f32::EPSILON {
        let nw = ((img.width() as f32) * scale).round().max(1.0) as u32;
        let nh = ((img.height() as f32) * scale).round().max(1.0) as u32;
        let filter = if scale < 1.0 {
            FilterType::CatmullRom
        } else {
            FilterType::Triangle
        };
        img = image::imageops::resize(&img, nw, nh, filter);
    }

    let (ox, oy) = region.map(|r| (r.x, r.y)).unwrap_or((0, 0));
    if grid > 0 {
        draw_grid(
            &mut img,
            grid.max(20),
            ox,
            oy,
            pre_scale_w,
            pre_scale_h,
            scale,
        );
    }
    if let Some(cur) = cursor
        && cur.x >= 0
        && cur.y >= 0
        && cur.x < pre_scale_w
        && cur.y < pre_scale_h
    {
        let px = ((cur.x as f32) * scale)
            .round()
            .clamp(0.0, img.width().saturating_sub(1) as f32) as i32;
        let py = ((cur.y as f32) * scale)
            .round()
            .clamp(0.0, img.height().saturating_sub(1) as f32) as i32;
        draw_cursor(&mut img, px, py, cur.label_x, cur.label_y);
    }
    if let Some([mx, my]) = mark {
        let local_x = mx - ox;
        let local_y = my - oy;
        if local_x >= 0 && local_y >= 0 && local_x < pre_scale_w && local_y < pre_scale_h {
            let px = ((local_x as f32) * scale)
                .round()
                .clamp(0.0, img.width().saturating_sub(1) as f32) as i32;
            let py = ((local_y as f32) * scale)
                .round()
                .clamp(0.0, img.height().saturating_sub(1) as f32) as i32;
            draw_mark(&mut img, px, py, mx, my);
        }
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
            encode_rgb_jpeg(&rgb, w, h, quality)
        }
    }
}

fn encode_rgb_jpeg(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>> {
    let pixels = w as usize * h as usize;
    let mut out = Cursor::new(Vec::with_capacity((pixels / 4).max(4096)));
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
    encoder
        .encode(rgb, w, h, ExtendedColorType::Rgb8)
        .map_err(|err| Error::Protocol(format!("jpeg encode failed: {err}")))?;
    Ok(out.into_inner())
}

fn encode_rgb_jpeg_progressive(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>> {
    let dims = Dimensions::new(w, h)
        .map_err(|err| Error::Protocol(format!("invalid preview dimensions: {err}")))?;
    let image = ImageRef::<Rgb8>::new(rgb, dims)
        .map_err(|err| Error::Protocol(format!("invalid preview image buffer: {err}")))?;
    GamutJpegEncoder::new()
        .with_quality(quality.clamp(1, 100))
        .with_subsampling(ChromaSubsampling::Cs420)
        .with_process(Process::Progressive(ProgressiveScript::Mozjpeg))
        .encode_to_vec(image)
        .map_err(|err| Error::Protocol(format!("progressive jpeg encode failed: {err}")))
}

fn encode_rgb_webp_lossy(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>> {
    let dims = Dimensions::new(w, h)
        .map_err(|err| Error::Protocol(format!("invalid preview dimensions: {err}")))?;
    let image = ImageRef::<Rgb8>::new(rgb, dims)
        .map_err(|err| Error::Protocol(format!("invalid preview image buffer: {err}")))?;
    WebpEncoder::lossy(quality.clamp(0, 100))
        .with_effort(Effort::Default)
        .encode_to_vec(image)
        .map_err(|err| Error::Protocol(format!("webp encode failed: {err}")))
}

fn label_scale_for_dims(w: u32, h: u32) -> i32 {
    if w.min(h) >= 500 { 2 } else { 1 }
}

fn grid_label_scale(w: u32, h: u32, scaled_step_px: f32) -> i32 {
    if w.min(h) >= 500 && scaled_step_px >= 64.0 {
        2
    } else {
        1
    }
}

fn label_width(text: &str, scale: i32) -> i32 {
    let s = scale.max(1);
    (text.len() as i32) * 4 * s + 2 * s
}

fn label_height(scale: i32) -> i32 {
    7 * scale.max(1)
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

fn draw_grid(
    img: &mut RgbaImage,
    step: u32,
    origin_x: i32,
    origin_y: i32,
    src_w: i32,
    src_h: i32,
    scale: f32,
) {
    if step == 0 || step > MAX_GRID_STEP || src_w <= 0 || src_h <= 0 {
        return;
    }
    let w = img.width() as i32;
    let h = img.height() as i32;
    let scaled_step_px = step as f32 * scale;
    let label_scale = grid_label_scale(img.width(), img.height(), scaled_step_px);
    let label_h = label_height(label_scale);
    let label_gap = 2 * label_scale;
    let step_i = i64::from(step);
    let origin_x64 = i64::from(origin_x);
    let origin_y64 = i64::from(origin_y);
    let end_x64 = origin_x64 + i64::from(src_w);
    let end_y64 = origin_y64 + i64::from(src_h);
    let line = Rgba([255, 59, 48, 105]);
    let sub_line = Rgba([255, 255, 255, 48]);
    let label_bg = Rgba([0, 0, 0, 185]);
    let label_fg = Rgba([255, 214, 10, 255]);

    // Align grid lines to exact multiples of `step` in true screen coordinates
    // so cropped and scaled captures (including `after: "thumbnail"`) display
    // directly clickable screen coordinates without manual origin/scale math.
    let first_multiple = |start: i64, stride: i64| -> i64 {
        let rem = start.rem_euclid(stride);
        if rem == 0 {
            start
        } else {
            start + (stride - rem)
        }
    };

    // Draw a subtle dashed half-step sub-grid only when scaled step spacing is
    // wide enough; compact thumbnails skip it to avoid cluttering busy UIs.
    if step >= 40 && scaled_step_px >= 64.0 {
        let half = i64::from(step / 2);
        let mut wx = first_multiple(origin_x64, half);
        while wx < end_x64 {
            if wx.rem_euclid(step_i) != 0 {
                let x = ((wx - origin_x64) as f32 * scale).round() as i32;
                for y in 0..h {
                    if (y / 4) % 2 == 0 {
                        blend_pixel(img, x, y, sub_line);
                    }
                }
            }
            wx += half;
        }
        let mut wy = first_multiple(origin_y64, half);
        while wy < end_y64 {
            if wy.rem_euclid(step_i) != 0 {
                let y = ((wy - origin_y64) as f32 * scale).round() as i32;
                for x in 0..w {
                    if (x / 4) % 2 == 0 {
                        blend_pixel(img, x, y, sub_line);
                    }
                }
            }
            wy += half;
        }
    }

    let mut last_x_label_end: Option<i32> = None;
    let mut top_left_x_occupied = false;
    let mut wx = first_multiple(origin_x64, step_i);
    if wx == 0 {
        wx = step_i;
    }
    while wx < end_x64 {
        let x = ((wx - origin_x64) as f32 * scale).round() as i32;
        for y in 0..h {
            blend_pixel(img, x, y, line);
        }
        let txt = wx.to_string();
        let lx = x + 2;
        let lw = label_width(&txt, label_scale);
        let collides = last_x_label_end.is_some_and(|prev_end| lx < prev_end + label_gap);
        if !collides && lx < w {
            draw_label(img, lx, 2, &txt, label_fg, label_bg, label_scale);
            last_x_label_end = Some(lx + lw);
            if lx < 2 + label_width("9999", label_scale) {
                top_left_x_occupied = true;
            }
        }
        wx += step_i;
    }

    let mut last_y_label_end: Option<i32> = if top_left_x_occupied {
        Some(2 + label_h)
    } else {
        None
    };
    let mut wy = first_multiple(origin_y64, step_i);
    if wy == 0 {
        wy = step_i;
    }
    while wy < end_y64 {
        let y = ((wy - origin_y64) as f32 * scale).round() as i32;
        for x in 0..w {
            blend_pixel(img, x, y, line);
        }
        let txt = wy.to_string();
        let ly = y + 2;
        let collides = last_y_label_end.is_some_and(|prev_end| ly < prev_end + label_gap);
        if !collides && ly < h {
            draw_label(img, 2, ly, &txt, label_fg, label_bg, label_scale);
            last_y_label_end = Some(ly + label_h);
        }
        wy += step_i;
    }
}

/// Classic pointer arrow bitmap anchored at hotspot (0, 0):
/// 0 = transparent, 1 = black outline, 2 = crisp white fill, 3 = red hotspot tip.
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

/// Draw a high-contrast pointer cursor at `(px, py)` with translucent cyan
/// full-screen alignment hairlines (leaving a 14px clearance gap around the
/// target so UI text and icons under the tip stay completely readable) and
/// compact coordinate badges on the top/left edges.
fn draw_cursor(img: &mut RgbaImage, px: i32, py: i32, label_x: i32, label_y: i32) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    let guide = Rgba([0, 229, 255, 130]);
    let shadow = Rgba([0, 0, 0, 50]);
    let gap = 14;

    // Horizontal alignment hairline with open gap around the hotspot.
    for x in 0..w {
        if (x - px).abs() <= gap {
            continue;
        }
        blend_pixel(img, x, py, guide);
        blend_pixel(img, x, py + 1, shadow);
    }
    // Vertical alignment hairline with open gap around the hotspot.
    for y in 0..h {
        if (y - py).abs() <= gap {
            continue;
        }
        blend_pixel(img, px, y, guide);
        blend_pixel(img, px + 1, y, shadow);
    }

    // Compact edge coordinate badges when the image is large enough.
    if w >= 80 && h >= 60 {
        let label_scale = label_scale_for_dims(img.width(), img.height());
        let fg = Rgba([0, 229, 255, 255]);
        let bg = Rgba([0, 0, 0, 195]);
        let x_txt = label_x.to_string();
        let x_badge_w = (x_txt.len() as i32) * 4 * label_scale + 2 * label_scale;
        let x_badge_x = if px + 2 + x_badge_w < w {
            px + 2
        } else {
            (px - x_badge_w - 2).max(2)
        };
        draw_label(img, x_badge_x, 2, &x_txt, fg, bg, label_scale);

        let y_txt = label_y.to_string();
        let badge_h = 7 * label_scale;
        let y_badge_y = if py + 2 + badge_h < h {
            py + 2
        } else {
            (py - badge_h - 2).max(2)
        };
        draw_label(img, 2, y_badge_y, &y_txt, fg, bg, label_scale);
    }

    // Crisp classic pointer arrow anchored at (px, py).
    let black = Rgba([0, 0, 0, 255]);
    let white = Rgba([255, 255, 255, 255]);
    let tip = Rgba([255, 59, 48, 255]);
    for (dy, row) in CURSOR_ARROW.iter().enumerate() {
        for (dx, &px_kind) in row.iter().enumerate() {
            let color = match px_kind {
                1 => black,
                2 => white,
                3 => tip,
                _ => continue,
            };
            blend_pixel(img, px + dx as i32, py + dy as i32, color);
        }
    }
}

fn draw_mark(img: &mut RgbaImage, cx: i32, cy: i32, label_x: i32, label_y: i32) {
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
    let label_scale = label_scale_for_dims(img.width(), img.height());
    let label_txt = format!("{label_x},{label_y}");
    let lw = label_width(&label_txt, label_scale);
    let lx = if cx + 14 + lw < img.width() as i32 {
        cx + 14
    } else {
        (cx - 14 - lw).max(2)
    };
    draw_label(
        img,
        lx,
        (cy - 6 * label_scale - 6).max(2),
        &label_txt,
        yellow,
        bg,
        label_scale,
    );
}

const PREVIEW_SCALES: &[(f32, u8)] = &[
    (1.0, 28),
    (0.85, 26),
    (0.75, 24),
    (0.65, 22),
    (0.55, 20),
    (0.50, 18),
    (0.45, 18),
    (0.40, 16),
    (0.35, 14),
    (0.30, 14),
    (0.25, 12),
    (0.20, 12),
    (0.15, 10),
    (0.12, 10),
    (0.10, 10),
];

fn encode_inline_preview_with<F>(
    rgba: &RgbaImage,
    max_bytes: usize,
    max_q: u8,
    encode_fn: F,
) -> Option<Vec<u8>>
where
    F: Fn(&[u8], u32, u32, u8) -> Result<Vec<u8>>,
{
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return None;
    }

    // Deduplicate target dimensions across the scale ladder (largest first).
    let mut candidates: Vec<(u32, u32, u8)> = Vec::with_capacity(PREVIEW_SCALES.len());
    for &(scale, min_q) in PREVIEW_SCALES {
        let (min_w, min_h) = if scale < 0.15 { (32, 18) } else { (64, 36) };
        let tw = ((w as f32 * scale).round() as u32).max(min_w).min(w);
        let th = ((h as f32 * scale).round() as u32).max(min_h).min(h);
        if let Some(last) = candidates.last_mut()
            && last.0 == tw
            && last.1 == th
        {
            last.2 = last.2.min(min_q);
            continue;
        }
        candidates.push((tw, th, min_q));
    }

    let make_rgb = |tw: u32, th: u32| -> Vec<u8> {
        let resized;
        let target = if tw == w && th == h {
            rgba
        } else {
            resized = image::imageops::resize(rgba, tw, th, FilterType::CatmullRom);
            &resized
        };
        let mut rgb = Vec::with_capacity(tw as usize * th as usize * 3);
        for px in target.as_raw().as_chunks::<4>().0 {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        rgb
    };

    // Binary-search the largest resolution whose `min_q` fits `max_bytes`
    // so full-size frames are never wasted on oversized codecs.
    struct WinningPreview {
        rgb: Vec<u8>,
        width: u32,
        height: u32,
        min_q: u8,
        bytes: Vec<u8>,
    }
    let mut lo = 0usize;
    let mut hi = candidates.len();
    let mut winning: Option<WinningPreview> = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (tw, th, min_q) = candidates[mid];
        let rgb = make_rgb(tw, th);
        match encode_fn(&rgb, tw, th, min_q) {
            Ok(bytes) if bytes.len() <= max_bytes => {
                winning = Some(WinningPreview {
                    rgb,
                    width: tw,
                    height: th,
                    min_q,
                    bytes,
                });
                hi = mid;
            }
            _ => {
                lo = mid + 1;
            }
        }
    }

    let WinningPreview {
        rgb,
        width: tw,
        height: th,
        min_q,
        bytes: mut best,
    } = winning?;
    let target_fill = max_bytes * 96 / 100;
    if best.len() >= target_fill {
        return Some(best);
    }

    let mut qlo = min_q + 1;
    let mut qhi = max_q;
    while qlo <= qhi {
        let mid = qlo + (qhi - qlo) / 2;
        match encode_fn(&rgb, tw, th, mid) {
            Ok(cand) if cand.len() <= max_bytes => {
                best = cand;
                if best.len() >= target_fill {
                    break;
                }
                qlo = mid + 1;
            }
            _ => {
                if mid == 0 {
                    break;
                }
                qhi = mid - 1;
            }
        }
    }
    Some(best)
}

/// Re-encode an already-encoded PNG/JPEG image into a compact lossy WebP (or
/// progressive JPEG fallback) preview that fits strictly within `max_bytes`,
/// leaving the full-resolution file saved on disk untouched.
///
/// Returns `(bytes, mime_type)`, or `None` if decoding fails or even the
/// smallest preview exceeds `max_bytes`.
pub fn encode_inline_preview(
    raw_image_bytes: &[u8],
    max_bytes: usize,
) -> Option<(Vec<u8>, &'static str)> {
    if max_bytes < 512 {
        return None;
    }
    if raw_image_bytes.len() <= max_bytes {
        let mime = if raw_image_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if raw_image_bytes.starts_with(b"RIFF") {
            "image/webp"
        } else {
            "image/jpeg"
        };
        return Some((raw_image_bytes.to_vec(), mime));
    }
    let decoded = image::load_from_memory(raw_image_bytes).ok()?;
    let rgba = decoded.to_rgba8();
    if let Some(webp) = encode_inline_preview_with(&rgba, max_bytes, 85, encode_rgb_webp_lossy) {
        return Some((webp, "image/webp"));
    }
    encode_inline_preview_with(&rgba, max_bytes, 82, encode_rgb_jpeg_progressive)
        .map(|jpg| (jpg, "image/jpeg"))
}

/// Re-encode an already-encoded PNG/JPEG image into a compact progressive JPEG
/// preview that fits strictly within `max_bytes` (for MCP hosts with small
/// inline media caps), leaving the full-resolution file saved on disk untouched.
///
/// Returns `None` if decoding fails or even the smallest preview exceeds `max_bytes`.
pub fn encode_inline_preview_jpeg(raw_image_bytes: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    if max_bytes < 512 {
        return None;
    }
    if raw_image_bytes.len() <= max_bytes && raw_image_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(raw_image_bytes.to_vec());
    }
    let decoded = image::load_from_memory(raw_image_bytes).ok()?;
    let rgba = decoded.to_rgba8();
    encode_inline_preview_with(&rgba, max_bytes, 82, encode_rgb_jpeg_progressive)
}

/// Tiny built-in 3x5 bitmap font for digits and label punctuation (zero font dependencies).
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
        ':' => [0b000, 0b010, 0b000, 0b010, 0b000],
        'x' => [0b000, 0b101, 0b010, 0b101, 0b000],
        '-' => [0b000, 0b000, 0b111, 0b000, 0b000],
        _ => [0; 5],
    }
}

fn draw_label(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    text: &str,
    fg: Rgba<u8>,
    bg: Rgba<u8>,
    scale: i32,
) {
    let s = scale.max(1);
    let total_w = (text.len() as i32) * 4 * s + 2 * s;
    let total_h = 7 * s;
    for dy in 0..total_h {
        for dx in 0..total_w {
            blend_pixel(img, x + dx, y + dy, bg);
        }
    }
    let mut cursor = x + s;
    for ch in text.chars() {
        let rows = glyph(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..3 {
                if (bits >> (2 - rx)) & 1 == 1 {
                    for sy in 0..s {
                        for sx in 0..s {
                            blend_pixel(img, cursor + rx * s + sx, y + s + ry as i32 * s + sy, fg);
                        }
                    }
                }
            }
        }
        cursor += 4 * s;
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

    #[test]
    fn cursor_overlay_draws_hotspot_hairlines_and_preserves_clearance_gap() {
        let mut img = RgbaImage::from_pixel(120, 100, Rgba([20, 20, 20, 255]));
        draw_cursor(&mut img, 60, 50, 60, 50);
        // Hotspot tip at (60, 50) is bright red
        assert_eq!(img.get_pixel(60, 50), &Rgba([255, 59, 48, 255]));
        // White interior pixel inside the arrow body at (62, 54)
        assert_eq!(img.get_pixel(62, 54), &Rgba([255, 255, 255, 255]));
        // Clearance gap 6px left of hotspot stays untouched dark background
        assert_eq!(img.get_pixel(54, 50), &Rgba([20, 20, 20, 255]));
        // Horizontal hairline well outside the 14px clearance gap is tinted cyan
        let line_px = img.get_pixel(20, 50);
        assert!(line_px[2] > 100 && line_px[1] > 100 && line_px[0] < 30);
    }

    #[test]
    fn diff_stats_ignores_subthreshold_noise_and_computes_pct() {
        let a = vec![100u8; 4 * 10 * 10];
        let mut b = a.clone();
        // +/- 3 noise in corners is ignored at tol=4
        b[0] = 103;
        b[(9 * 10 + 9) * 4] = 97;
        assert_eq!(diff_rgba_stats(&a, &b, 10, 10, 4), None);

        // Real 2x2 block change at (3, 4)..=(4, 5) = 4 pixels out of 100 = 4.0%
        for y in 4..=5 {
            for x in 3..=4 {
                b[(y * 10 + x) * 4] = 180;
            }
        }
        let stats = diff_rgba_stats(&a, &b, 10, 10, 4).unwrap();
        assert_eq!(stats.bbox, [3, 4, 2, 2]);
        assert_eq!(stats.changed_pixels, 4);
        assert!((stats.changed_pct - 4.0).abs() < f64::EPSILON);
    }

    #[test]
    fn scaled_capture_supports_screen_aligned_grid_and_mark() {
        let rgba = vec![20u8; 4 * 400 * 200];
        let enc = process_rgba(
            rgba.clone(),
            400,
            200,
            None,
            0.5,
            ImageFormat::Png,
            80,
            100,
            Some([200, 100]),
            None,
        )
        .expect("scaled grid and mark should succeed");
        assert_eq!(enc.width, 200);
        assert_eq!(enc.height, 100);

        let plain = process_rgba(
            rgba,
            400,
            200,
            None,
            0.5,
            ImageFormat::Png,
            80,
            0,
            None,
            None,
        )
        .expect("plain scaled capture");
        assert_ne!(
            enc.sha256, plain.sha256,
            "grid and mark overlays must render onto scaled output"
        );
    }

    #[test]
    fn grid_skips_subgrid_on_compact_thumbnails_and_draws_at_full_scale() {
        let mut thumb = RgbaImage::from_pixel(200, 100, Rgba([20, 20, 20, 255]));
        draw_grid(&mut thumb, 100, 0, 0, 400, 200, 0.5);
        // At scale=0.5, step=100 is 50px (<64px): half-step at x=25 (screen 50) is skipped.
        // Sample y=10 (screen 20) to stay off the major horizontal line at y=50 (screen 100).
        assert_eq!(thumb.get_pixel(25, 10), &Rgba([20, 20, 20, 255]));
        // Major line at x=50 (screen 100) is tinted red.
        let major_px = thumb.get_pixel(50, 10);
        assert!(major_px[0] > 80 && major_px[0] > major_px[1]);

        let mut full = RgbaImage::from_pixel(400, 200, Rgba([20, 20, 20, 255]));
        draw_grid(&mut full, 100, 0, 0, 400, 200, 1.0);
        // At scale=1.0, step=100 is 100px (>=64px): half-step dashed line at x=50 (y=0) is drawn.
        let sub_px = full.get_pixel(50, 0);
        assert!(sub_px[0] > 20 && sub_px[1] > 20 && sub_px[2] > 20);
    }

    #[test]
    fn inline_preview_jpeg_shrinks_large_capture_under_byte_cap() {
        let mut img = RgbaImage::new(640, 360);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let r = ((x * 7 + y * 13) % 256) as u8;
            let g = (((x * 11) ^ (y * 5)) % 256) as u8;
            let b = ((x * 3 + y * 17) % 256) as u8;
            *px = Rgba([r, g, b, 255]);
        }
        let full = encode(&img, ImageFormat::Png, 90).expect("encode full png");
        assert!(full.len() > 20_000, "test image should exceed 20KB");

        let preview = encode_inline_preview_jpeg(&full, 9_800).expect("preview should fit cap");
        assert!(preview.len() <= 9_800, "got {} bytes", preview.len());
        assert!(preview.starts_with(&[0xFF, 0xD8, 0xFF]));
        let decoded = image::load_from_memory(&preview).expect("decode preview");
        assert!(
            decoded.width() > 256 || preview.len() >= 8_000,
            "expected preview to preserve resolution or utilize byte budget ({}x{}, {} bytes)",
            decoded.width(),
            decoded.height(),
            preview.len()
        );
        assert!(encode_inline_preview_jpeg(&full, 100).is_none());

        // A slightly oversized crop stays at full 1.0x resolution via quality binary search.
        let mut crop = RgbaImage::new(320, 120);
        for (x, y, px) in crop.enumerate_pixels_mut() {
            let v = ((x * 3 + y * 5) % 256) as u8;
            *px = Rgba([v, v.wrapping_add(40), v.wrapping_add(80), 255]);
        }
        let crop_png = encode(&crop, ImageFormat::Png, 90).expect("encode crop png");
        if crop_png.len() > 9_800 {
            let crop_preview =
                encode_inline_preview_jpeg(&crop_png, 9_800).expect("crop preview should fit cap");
            assert!(crop_preview.len() <= 9_800);
            let crop_dec = image::load_from_memory(&crop_preview).expect("decode crop preview");
            assert_eq!((crop_dec.width(), crop_dec.height()), (320, 120));
        }

        let (webp_preview, mime) =
            encode_inline_preview(&full, 9_800).expect("inline preview should fit cap");
        assert_eq!(mime, "image/webp");
        assert!(
            webp_preview.len() <= 9_800,
            "got {} bytes",
            webp_preview.len()
        );
        assert!(webp_preview.starts_with(b"RIFF") && &webp_preview[8..12] == b"WEBP");
    }

    #[test]
    fn grid_labels_scale_2x_on_large_frames() {
        let mut small = RgbaImage::from_pixel(640, 360, Rgba([10, 10, 10, 255]));
        draw_grid(&mut small, 100, 0, 0, 640, 360, 1.0);
        // At 640x360, label_scale=1: badge height is 7px (y=2..9). y=12 is untouched background.
        assert_eq!(small.get_pixel(105, 12), &Rgba([10, 10, 10, 255]));

        let mut large = RgbaImage::from_pixel(1280, 720, Rgba([10, 10, 10, 255]));
        draw_grid(&mut large, 100, 0, 0, 1280, 720, 1.0);
        // At 1280x720, label_scale=2: badge height is 14px (y=2..16). y=12 is inside badge bg.
        assert_ne!(large.get_pixel(105, 12), &Rgba([10, 10, 10, 255]));
    }

    #[test]
    fn narrow_crops_and_tight_grids_stay_1x_and_skip_colliding_labels() {
        // 48x600 narrow vertical toolbar crop with grid: 20 must stay 1x (not 2x).
        let mut narrow = RgbaImage::from_pixel(48, 600, Rgba([10, 10, 10, 255]));
        draw_grid(&mut narrow, 20, 0, 0, 48, 600, 1.0);
        // Horizontal line at y=20 has a 1x label at y=22..29; y=32 must remain untouched background
        // (at 2x the label would extend down to y=36).
        assert_eq!(narrow.get_pixel(6, 32), &Rgba([10, 10, 10, 255]));
        assert_ne!(narrow.get_pixel(6, 25), &Rgba([10, 10, 10, 255]));

        // Large 1280x720 frame with tight grid: 20 also stays 1x.
        let mut tight = RgbaImage::from_pixel(1280, 720, Rgba([10, 10, 10, 255]));
        draw_grid(&mut tight, 20, 0, 0, 1280, 720, 1.0);
        assert_eq!(tight.get_pixel(25, 12), &Rgba([10, 10, 10, 255]));

        // Very tight scaled grid (step=20 at scale=0.25 => 5px spacing): second vertical label
        // collides with the first (width 10px + 2px gap) and is skipped rather than overlapping.
        let mut cramped = RgbaImage::from_pixel(100, 60, Rgba([10, 10, 10, 255]));
        draw_grid(&mut cramped, 20, 0, 0, 400, 240, 0.25);
        // Line 1 is at x=5 (label "20" occupies x=7..17); line 2 at x=10 would collide and is skipped;
        // line 3 at x=15 (lx=17 < 19) is also skipped; line 4 at x=20 (lx=22 >= 19) is drawn.
        // Between x=17 and x=21 at y=4 (except the red grid line at x=15/20), x=18 stays untouched bg!
        assert_eq!(cramped.get_pixel(18, 4), &Rgba([10, 10, 10, 255]));
    }

    #[test]
    fn region_capture_uses_screen_absolute_mark_coordinates() {
        let rgba = vec![20u8; 4 * 400 * 300];
        let region = Some(Rect {
            x: 100,
            y: 50,
            width: 120,
            height: 100,
        });
        // Mark at screen-absolute [160, 100] lands at crop-local (60, 50).
        let with_mark = process_rgba(
            rgba.clone(),
            400,
            300,
            region,
            1.0,
            ImageFormat::Png,
            80,
            0,
            Some([160, 100]),
            None,
        )
        .expect("screen-absolute mark inside region");
        let decoded = image::load_from_memory(&with_mark.bytes)
            .unwrap()
            .to_rgba8();
        // Crosshair center at crop-local (60, 50) is red.
        assert_eq!(decoded.get_pixel(60, 50), &Rgba([255, 59, 48, 255]));

        // Mark inside screen bounds [10, 10] but outside region [100, 50, 120, 100] succeeds
        // cleanly without drawing inside the crop.
        let outside_crop = process_rgba(
            rgba.clone(),
            400,
            300,
            region,
            1.0,
            ImageFormat::Png,
            80,
            0,
            Some([10, 10]),
            None,
        )
        .expect("screen-valid mark outside region should succeed");
        let plain = process_rgba(
            rgba.clone(),
            400,
            300,
            region,
            1.0,
            ImageFormat::Png,
            80,
            0,
            None,
            None,
        )
        .unwrap();
        assert_eq!(outside_crop.sha256, plain.sha256);

        // Mark outside full framebuffer bounds fails cleanly.
        assert!(
            process_rgba(
                rgba,
                400,
                300,
                region,
                1.0,
                ImageFormat::Png,
                80,
                0,
                Some([450, 100]),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn find_color_rgba_returns_bbox_centroid_and_respects_tolerance() {
        let mut buf = vec![0u8; 40 * 30 * 4];
        // Paint a 4x4 red square (#FF3B30) at local (10..14, 5..9) with +/-2 jitter.
        for y in 5..9 {
            for x in 10..14 {
                let idx = (y * 40 + x) * 4;
                buf[idx] = 0xFD;
                buf[idx + 1] = 0x3C;
                buf[idx + 2] = 0x32;
                buf[idx + 3] = 0xFF;
            }
        }
        // Strict tolerance 0 misses jittered pixels.
        let miss = find_color_rgba(&buf, 40, 30, [100, 200], "#FF3B30", 0).unwrap();
        assert!(!miss.found);
        assert_eq!(miss.count, 0);

        // Tolerance 4 finds all 16 pixels with screen-absolute bbox/centroid.
        let hit = find_color_rgba(&buf, 40, 30, [100, 200], "#FF3B30", 4).unwrap();
        assert!(hit.found);
        assert_eq!(hit.count, 16);
        assert_eq!(hit.bbox, Some([110, 205, 4, 4]));
        assert_eq!(hit.centroid, Some([111, 206]));
    }

    #[test]
    fn process_regions_rgba_stitches_bounded_contact_sheet_and_rejects_invalid() {
        let mut buf = vec![20u8; 320 * 240 * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let regions = vec![
            Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 80,
            },
            Rect {
                x: 160,
                y: 100,
                width: 120,
                height: 90,
            },
        ];
        let (encoded, metas) =
            process_regions_rgba(&buf, 320, 240, &regions, 1.0, ImageFormat::Png, 85, 50).unwrap();
        assert!(encoded.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].rect, [0, 0, 100, 80]);
        assert_eq!(metas[1].rect, [160, 100, 120, 90]);
        assert!(encoded.width >= 230);
        assert!(encoded.height >= 100);

        // More than MAX_MULTI_REGIONS is rejected cleanly.
        let too_many = vec![regions[0]; MAX_MULTI_REGIONS + 1];
        assert!(
            process_regions_rgba(&buf, 320, 240, &too_many, 1.0, ImageFormat::Png, 85, 0).is_err()
        );
        // Out-of-bounds region is rejected cleanly.
        let oob = vec![Rect {
            x: 300,
            y: 0,
            width: 50,
            height: 50,
        }];
        assert!(process_regions_rgba(&buf, 320, 240, &oob, 1.0, ImageFormat::Png, 85, 0).is_err());
    }

    #[test]
    fn rejects_grid_overflow_crop_u32_overflow_and_oversized_contact_sheet_before_alloc() {
        let rgba = vec![20u8; 4 * 160 * 120];
        // Huge grid values (including 2^31 and u32::MAX) must fail cleanly instead of panicking/hanging.
        for bad_grid in [MAX_GRID_STEP + 1, 2_147_483_648, u32::MAX] {
            assert!(
                process_rgba(
                    rgba.clone(),
                    160,
                    120,
                    None,
                    1.0,
                    ImageFormat::Png,
                    80,
                    bad_grid,
                    None,
                    None,
                )
                .is_err()
            );
            assert!(
                process_regions_rgba(
                    &rgba,
                    160,
                    120,
                    &[Rect {
                        x: 0,
                        y: 0,
                        width: 40,
                        height: 40,
                    }],
                    1.0,
                    ImageFormat::Png,
                    80,
                    bad_grid,
                )
                .is_err()
            );
        }

        // Unchecked u32 addition overflow in region bounds must be rejected.
        let overflow_rect = Rect {
            x: 100,
            y: 0,
            width: u32::MAX - 50,
            height: 10,
        };
        assert!(
            process_rgba(
                rgba.clone(),
                160,
                120,
                Some(overflow_rect),
                1.0,
                ImageFormat::Png,
                80,
                0,
                None,
                None,
            )
            .is_err()
        );
        assert!(
            process_regions_rgba(
                &rgba,
                160,
                120,
                &[overflow_rect],
                1.0,
                ImageFormat::Png,
                80,
                0,
            )
            .is_err()
        );

        // 8 huge regions at 4.0x scale exceed MAX_CONTACT_SHEET_PIXELS and must fail
        // immediately in pre-check without allocating the source image or tiles.
        let huge_regions = vec![
            Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            };
            MAX_MULTI_REGIONS
        ];
        assert!(
            process_regions_rgba(&[], 3840, 2160, &huge_regions, 4.0, ImageFormat::Png, 80, 0)
                .is_err()
        );
    }

    #[test]
    fn fixes_cursor_edge_bounds_negative_origin_color_sample_len_glyphs_and_small_png_jpeg() {
        // Right/bottom edge cursor at 0.5x scale is clamped and drawn; -1 outside crop is skipped.
        let rgba = vec![20u8; 4 * 100 * 80];
        let plain = process_rgba(
            rgba.clone(),
            100,
            80,
            None,
            0.5,
            ImageFormat::Png,
            80,
            0,
            None,
            None,
        )
        .unwrap();
        let edge_cur = process_rgba(
            rgba.clone(),
            100,
            80,
            None,
            0.5,
            ImageFormat::Png,
            80,
            0,
            None,
            Some(CursorOverlay {
                x: 99,
                y: 79,
                label_x: 99,
                label_y: 79,
            }),
        )
        .unwrap();
        assert_ne!(edge_cur.sha256, plain.sha256);

        let outside_cur = process_rgba(
            rgba.clone(),
            100,
            80,
            None,
            0.25,
            ImageFormat::Png,
            80,
            0,
            None,
            Some(CursorOverlay {
                x: -1,
                y: 10,
                label_x: -1,
                label_y: 10,
            }),
        )
        .unwrap();
        let plain_quarter = process_rgba(
            rgba,
            100,
            80,
            None,
            0.25,
            ImageFormat::Png,
            80,
            0,
            None,
            None,
        )
        .unwrap();
        assert_eq!(outside_cur.sha256, plain_quarter.sha256);

        // Negative origin in find_color_rgba adds before clamping to 0.
        let mut buf = vec![0u8; 150 * 40 * 4];
        let idx = (10 * 150 + 120) * 4;
        buf[idx] = 0xFF;
        buf[idx + 1] = 0x00;
        buf[idx + 2] = 0x00;
        buf[idx + 3] = 0xFF;
        let hit = find_color_rgba(&buf, 150, 40, [-100, -5], "#FF0000", 0).unwrap();
        assert_eq!(hit.bbox, Some([20, 5, 1, 1]));
        assert_eq!(hit.centroid, Some([20, 5]));

        // Short buffer in sample_rgba returns Err instead of panicking.
        assert!(sample_rgba(&[0u8; 8], 10, 10, &[[5, 5]]).is_err());

        // Punctuation glyphs are defined.
        assert_ne!(glyph(':'), [0; 5]);
        assert_ne!(glyph('x'), [0; 5]);
        assert_ne!(glyph('-'), [0; 5]);

        // Small PNG passed to encode_inline_preview_jpeg returns actual JPEG bytes.
        let tiny_img = RgbaImage::from_pixel(8, 8, Rgba([40, 80, 120, 255]));
        let tiny_png = encode(&tiny_img, ImageFormat::Png, 85).unwrap();
        assert!(tiny_png.len() < 4096);
        let jpg = encode_inline_preview_jpeg(&tiny_png, 4096).unwrap();
        assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]));
    }

    #[test]
    fn inline_preview_decodes_oversized_webp_input() {
        let (w, h) = (320u32, 200u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push(((x * 13 + y * 29) % 256) as u8);
                rgb.push((((x * 17) ^ (y * 7)) % 256) as u8);
                rgb.push(((x * 5 + y * 23) % 256) as u8);
            }
        }
        let full_webp = encode_rgb_webp_lossy(&rgb, w, h, 95).expect("encode full webp");
        assert!(full_webp.starts_with(b"RIFF") && &full_webp[8..12] == b"WEBP");
        assert!(
            full_webp.len() > 4_000,
            "synthetic webp should exceed preview cap (got {} bytes)",
            full_webp.len()
        );

        let (preview, mime) =
            encode_inline_preview(&full_webp, 4_000).expect("oversized webp should re-encode");
        assert!(preview.len() <= 4_000, "got {} bytes", preview.len());
        assert!(matches!(mime, "image/webp" | "image/jpeg"));
        let decoded = image::load_from_memory(&preview).expect("preview should decode cleanly");
        assert!(decoded.width() > 0 && decoded.height() > 0);

        let jpg_preview = encode_inline_preview_jpeg(&full_webp, 4_000)
            .expect("oversized webp should re-encode to jpeg");
        assert!(jpg_preview.len() <= 4_000);
        assert!(jpg_preview.starts_with(&[0xFF, 0xD8, 0xFF]));
    }
}
