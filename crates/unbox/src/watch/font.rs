//! Pure-Rust TrueType (`.ttf`) synthesizer for UnBox's crisp 5x7 retro
//! terminal bitmap font.
//!
//! Encodes the exact 5x7 monochrome glyph bitmaps as pixel-aligned rectangular
//! contours (`unitsPerEm = 700`, `ascender = 700`, `descender = 0`,
//! `advanceWidth = 600`) so `font_size = 14.0` maps 1 bitmap pixel to an exact
//! 2x2 pixel grid inside `egui` with zero external font files or licenses.

use std::collections::BTreeMap;

/// Build a valid in-memory TrueType font containing UnBox's 5x7 retro pixel
/// glyphs for printable ASCII (`0x20..=0x7E`) plus common TUI symbols (`…`,
/// `─`, `│`, `●`, `○`).
pub fn build_retro_ttf() -> Vec<u8> {
    const PIXEL: i16 = 100;
    const UPM: u16 = 700;
    const ADVANCE: u16 = 600;
    const ASCENDER: i16 = 700;
    const DESCENDER: i16 = 0;
    const LINE_GAP: i16 = 200;

    // Glyph 0 is `.notdef`, followed by sorted Unicode codepoints.
    let mut chars: Vec<char> = (' '..='~').collect();
    chars.extend(['…', '─', '│', '●', '○']);
    chars.sort_unstable();
    chars.dedup();

    let mut glyph_bitmaps: Vec<[u8; 7]> = Vec::with_capacity(chars.len() + 1);
    // .notdef: crisp hollow 5x7 box
    glyph_bitmaps.push([0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F]);
    let mut char_to_gid: BTreeMap<u16, u16> = BTreeMap::new();
    for (idx, &ch) in chars.iter().enumerate() {
        let gid = (idx + 1) as u16;
        char_to_gid.insert(ch as u16, gid);
        glyph_bitmaps.push(glyph_5x7(ch));
    }

    let num_glyphs = glyph_bitmaps.len() as u16;

    // Build `glyf` and `loca` (32-bit offsets).
    let mut glyf = Vec::new();
    let mut loca_offsets: Vec<u32> = Vec::with_capacity(glyph_bitmaps.len() + 1);
    let mut max_points: u16 = 0;
    let mut max_contours: u16 = 0;

    for bitmap in &glyph_bitmaps {
        loca_offsets.push(glyf.len() as u32);
        let rects = bitmap_to_rects(bitmap, PIXEL);
        if rects.is_empty() {
            continue;
        }
        let n_contours = rects.len() as u16;
        let n_points = n_contours * 4;
        max_contours = max_contours.max(n_contours);
        max_points = max_points.max(n_points);

        let mut x_min = i16::MAX;
        let mut y_min = i16::MAX;
        let mut x_max = i16::MIN;
        let mut y_max = i16::MIN;
        for &(x0, y0, x1, y1) in &rects {
            x_min = x_min.min(x0);
            y_min = y_min.min(y0);
            x_max = x_max.max(x1);
            y_max = y_max.max(y1);
        }

        push_i16(&mut glyf, n_contours as i16);
        push_i16(&mut glyf, x_min);
        push_i16(&mut glyf, y_min);
        push_i16(&mut glyf, x_max);
        push_i16(&mut glyf, y_max);

        for i in 0..n_contours {
            push_u16(&mut glyf, i * 4 + 3);
        }
        // instructionLength = 0
        push_u16(&mut glyf, 0);

        // Flags: all points on-curve, 16-bit signed deltas (flag = 0x01).
        glyf.extend(std::iter::repeat_n(0x01, n_points as usize));

        // Clockwise outer contour per rectangle:
        // (x0, y0) -> (x0, y1) -> (x1, y1) -> (x1, y0)
        let mut prev_x: i16 = 0;
        for &(x0, _y0, x1, _y1) in &rects {
            for x in [x0, x0, x1, x1] {
                push_i16(&mut glyf, x - prev_x);
                prev_x = x;
            }
        }
        let mut prev_y: i16 = 0;
        for &(_x0, y0, _x1, y1) in &rects {
            for y in [y0, y1, y1, y0] {
                push_i16(&mut glyf, y - prev_y);
                prev_y = y;
            }
        }

        // Pad each glyph record to 4-byte alignment.
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
    }
    loca_offsets.push(glyf.len() as u32);

    let mut loca = Vec::with_capacity(loca_offsets.len() * 4);
    for off in loca_offsets {
        push_u32(&mut loca, off);
    }

    let head = build_head(UPM);
    let hhea = build_hhea(ASCENDER, DESCENDER, LINE_GAP, ADVANCE, num_glyphs);
    let maxp = build_maxp(num_glyphs, max_points, max_contours);
    let os2 = build_os2(ADVANCE, ASCENDER, DESCENDER, LINE_GAP, &char_to_gid);
    let hmtx = build_hmtx(num_glyphs, ADVANCE);
    let cmap = build_cmap(&char_to_gid);
    let name = build_name();
    let post = build_post();

    // Assemble SFNT tables sorted alphabetically by 4-byte tag.
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let num_tables = tables.len() as u16;
    let max_pow2 = (num_tables as u32).next_power_of_two() >> 1;
    let search_range = (max_pow2 * 16) as u16;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = num_tables * 16 - search_range;

    let mut out = Vec::new();
    // Offset subtable
    push_u32(&mut out, 0x0001_0000); // sfntVersion (TrueType)
    push_u16(&mut out, num_tables);
    push_u16(&mut out, search_range);
    push_u16(&mut out, entry_selector);
    push_u16(&mut out, range_shift);

    let header_len = 12 + tables.len() * 16;
    let mut offset = header_len;
    let mut head_offset = 0usize;

    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = offset;
        }
        let checksum = sfnt_checksum(data);
        out.extend_from_slice(tag);
        push_u32(&mut out, checksum);
        push_u32(&mut out, offset as u32);
        push_u32(&mut out, data.len() as u32);
        offset += (data.len() + 3) & !3;
    }

    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }

    // Patch `head.checkSumAdjustment` = 0xB1B0AFBA - whole-font checksum.
    let full_checksum = sfnt_checksum(&out);
    let adjustment = 0xB1B0_AFBAu32.wrapping_sub(full_checksum);
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adjustment.to_be_bytes());
    out
}

/// Convert a 5x7 bitmap into horizontal merged pixel rectangles `(x0, y0, x1, y1)`.
fn bitmap_to_rects(bitmap: &[u8; 7], px: i16) -> Vec<(i16, i16, i16, i16)> {
    let mut rects = Vec::new();
    for (row_idx, &bits) in bitmap.iter().enumerate() {
        if bits == 0 {
            continue;
        }
        let y_top = (7 - row_idx as i16) * px;
        let y_bot = y_top - px;
        let mut col = 0i16;
        while col < 5 {
            if (bits >> (4 - col)) & 1 == 1 {
                let start = col;
                while col < 5 && (bits >> (4 - col)) & 1 == 1 {
                    col += 1;
                }
                rects.push((start * px, y_bot, col * px, y_top));
            } else {
                col += 1;
            }
        }
    }
    rects
}

fn build_head(upm: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(54);
    push_u16(&mut b, 1); // majorVersion
    push_u16(&mut b, 0); // minorVersion
    push_u32(&mut b, 0x0001_0000); // fontRevision
    push_u32(&mut b, 0); // checkSumAdjustment (patched later)
    push_u32(&mut b, 0x5F0F_3CF5); // magicNumber
    push_u16(&mut b, 0x000B); // flags
    push_u16(&mut b, upm); // unitsPerEm
    push_u64(&mut b, 0); // created
    push_u64(&mut b, 0); // modified
    push_i16(&mut b, 0); // xMin
    push_i16(&mut b, 0); // yMin
    push_i16(&mut b, 500); // xMax
    push_i16(&mut b, 700); // yMax
    push_u16(&mut b, 0); // macStyle
    push_u16(&mut b, 7); // lowestRecPPEM
    push_i16(&mut b, 2); // fontDirectionHint
    push_i16(&mut b, 1); // indexToLocFormat (32-bit)
    push_i16(&mut b, 0); // glyphDataFormat
    b
}

fn build_hhea(
    ascender: i16,
    descender: i16,
    line_gap: i16,
    advance: u16,
    num_glyphs: u16,
) -> Vec<u8> {
    let mut b = Vec::with_capacity(36);
    push_u16(&mut b, 1); // majorVersion
    push_u16(&mut b, 0); // minorVersion
    push_i16(&mut b, ascender);
    push_i16(&mut b, descender);
    push_i16(&mut b, line_gap);
    push_u16(&mut b, advance); // advanceWidthMax
    push_i16(&mut b, 0); // minLeftSideBearing
    push_i16(&mut b, 100); // minRightSideBearing
    push_i16(&mut b, 500); // xMaxExtent
    push_i16(&mut b, 1); // caretSlopeRise
    push_i16(&mut b, 0); // caretSlopeRun
    push_i16(&mut b, 0); // caretOffset
    for _ in 0..4 {
        push_i16(&mut b, 0);
    }
    push_i16(&mut b, 0); // metricDataFormat
    push_u16(&mut b, num_glyphs); // numberOfHMetrics
    b
}

fn build_maxp(num_glyphs: u16, max_points: u16, max_contours: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    push_u32(&mut b, 0x0001_0000); // version 1.0
    push_u16(&mut b, num_glyphs);
    push_u16(&mut b, max_points);
    push_u16(&mut b, max_contours);
    for _ in 0..11 {
        push_u16(&mut b, 0);
    }
    b
}

fn build_os2(
    advance: u16,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    char_to_gid: &BTreeMap<u16, u16>,
) -> Vec<u8> {
    let first_char = char_to_gid.keys().next().copied().unwrap_or(0x0020);
    let last_char = char_to_gid.keys().next_back().copied().unwrap_or(0x007E);

    let mut b = Vec::with_capacity(96);
    push_u16(&mut b, 4); // version
    push_i16(&mut b, advance as i16); // xAvgCharWidth
    push_u16(&mut b, 400); // usWeightClass (Regular)
    push_u16(&mut b, 5); // usWidthClass (Medium)
    push_u16(&mut b, 0); // fsType
    push_i16(&mut b, 400); // ySubscriptXSize
    push_i16(&mut b, 400); // ySubscriptYSize
    push_i16(&mut b, 0); // ySubscriptXOffset
    push_i16(&mut b, 100); // ySubscriptYOffset
    push_i16(&mut b, 400); // ySuperscriptXSize
    push_i16(&mut b, 400); // ySuperscriptYSize
    push_i16(&mut b, 0); // ySuperscriptXOffset
    push_i16(&mut b, 300); // ySuperscriptYOffset
    push_i16(&mut b, 100); // yStrikeoutSize
    push_i16(&mut b, 300); // yStrikeoutPosition
    push_i16(&mut b, 0); // sFamilyClass
    b.extend_from_slice(&[2, 0, 5, 9, 0, 0, 0, 0, 0, 0]); // panose (monospaced)
    push_u32(&mut b, 1); // ulUnicodeRange1 (Basic Latin)
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    b.extend_from_slice(b"UNBX"); // achVendID
    push_u16(&mut b, 0x00C0); // fsSelection (REGULAR | USE_TYPO_METRICS)
    push_u16(&mut b, first_char);
    push_u16(&mut b, last_char);
    push_i16(&mut b, ascender); // sTypoAscender
    push_i16(&mut b, descender); // sTypoDescender
    push_i16(&mut b, line_gap); // sTypoLineGap
    push_u16(&mut b, ascender as u16); // usWinAscent
    push_u16(&mut b, descender.unsigned_abs()); // usWinDescent
    push_u32(&mut b, 1); // ulCodePageRange1 (Latin 1)
    push_u32(&mut b, 0); // ulCodePageRange2
    push_i16(&mut b, 500); // sxHeight
    push_i16(&mut b, 700); // sCapHeight
    push_u16(&mut b, 0); // usDefaultChar
    push_u16(&mut b, 0x0020); // usBreakChar
    push_u16(&mut b, 0); // usMaxContext
    b
}

fn build_hmtx(num_glyphs: u16, advance: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(num_glyphs as usize * 4);
    for _ in 0..num_glyphs {
        push_u16(&mut b, advance);
        push_i16(&mut b, 0);
    }
    b
}

fn build_cmap(char_to_gid: &BTreeMap<u16, u16>) -> Vec<u8> {
    // Group contiguous codepoints with contiguous glyph IDs into format-4 segments.
    let mut segments: Vec<(u16, u16, i16)> = Vec::new();
    for (&code, &gid) in char_to_gid {
        let delta = gid.wrapping_sub(code) as i16;
        if let Some(last) = segments.last_mut()
            && last.1.checked_add(1) == Some(code)
            && last.2 == delta
        {
            last.1 = code;
            continue;
        }
        segments.push((code, code, delta));
    }
    // Format-4 sentinel segment
    segments.push((0xFFFF, 0xFFFF, 1));

    let seg_count = segments.len() as u16;
    let seg_count_x2 = seg_count * 2;
    let max_pow2 = (seg_count as u32).next_power_of_two() >> 1;
    let search_range = (max_pow2 * 2) as u16;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let range_shift = seg_count_x2 - search_range;

    let mut sub = Vec::new();
    let sub_len = 16 + (seg_count as usize) * 8;
    push_u16(&mut sub, 4); // format
    push_u16(&mut sub, sub_len as u16);
    push_u16(&mut sub, 0); // language
    push_u16(&mut sub, seg_count_x2);
    push_u16(&mut sub, search_range);
    push_u16(&mut sub, entry_selector);
    push_u16(&mut sub, range_shift);

    for &(_, end, _) in &segments {
        push_u16(&mut sub, end);
    }
    push_u16(&mut sub, 0); // reservedPad
    for &(start, _, _) in &segments {
        push_u16(&mut sub, start);
    }
    for &(_, _, delta) in &segments {
        push_i16(&mut sub, delta);
    }
    for _ in &segments {
        push_u16(&mut sub, 0); // idRangeOffset = 0 (use idDelta)
    }

    // cmap header + 2 encoding records (Unicode BMP + Windows Unicode BMP) pointing to subtable
    let mut b = Vec::new();
    push_u16(&mut b, 0); // version
    push_u16(&mut b, 2); // numTables
    let sub_offset = 4 + 2 * 8;
    // Platform 0 (Unicode), Encoding 3 (BMP)
    push_u16(&mut b, 0);
    push_u16(&mut b, 3);
    push_u32(&mut b, sub_offset as u32);
    // Platform 3 (Windows), Encoding 1 (Unicode BMP)
    push_u16(&mut b, 3);
    push_u16(&mut b, 1);
    push_u32(&mut b, sub_offset as u32);
    b.extend_from_slice(&sub);
    b
}

fn build_name() -> Vec<u8> {
    let entries: &[(u16, &str)] = &[
        (1, "UnBox Retro"),
        (2, "Regular"),
        (4, "UnBox Retro Regular"),
        (6, "UnBoxRetro-Regular"),
    ];
    let mut string_storage = Vec::new();
    let mut records = Vec::new();
    for &(name_id, text) in entries {
        let offset = string_storage.len() as u16;
        for unit in text.encode_utf16() {
            push_u16(&mut string_storage, unit);
        }
        let len = string_storage.len() as u16 - offset;
        records.push((name_id, len, offset));
    }

    let mut b = Vec::new();
    push_u16(&mut b, 0); // format
    push_u16(&mut b, records.len() as u16);
    let storage_offset = (6 + records.len() * 12) as u16;
    push_u16(&mut b, storage_offset);
    for (name_id, len, off) in records {
        push_u16(&mut b, 3); // platformID = Windows
        push_u16(&mut b, 1); // encodingID = Unicode BMP
        push_u16(&mut b, 0x0409); // languageID = en-US
        push_u16(&mut b, name_id);
        push_u16(&mut b, len);
        push_u16(&mut b, off);
    }
    b.extend_from_slice(&string_storage);
    b
}

fn build_post() -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    push_u32(&mut b, 0x0003_0000); // format 3.0 (no glyph names)
    push_u32(&mut b, 0); // italicAngle
    push_i16(&mut b, -100); // underlinePosition
    push_i16(&mut b, 100); // underlineThickness
    push_u32(&mut b, 1); // isFixedPitch
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    b
}

fn sfnt_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let (chunks, rem) = data.as_chunks::<4>();
    for c in chunks {
        sum = sum.wrapping_add(u32::from_be_bytes(*c));
    }
    if !rem.is_empty() {
        let mut last = [0u8; 4];
        last[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(last));
    }
    sum
}

#[inline]
fn push_u16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_be_bytes());
}

#[inline]
fn push_i16(b: &mut Vec<u8>, v: i16) {
    b.extend_from_slice(&v.to_be_bytes());
}

#[inline]
fn push_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_be_bytes());
}

#[inline]
fn push_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_be_bytes());
}

/// Crisp 5x7 monochrome bitmap font covering printable ASCII (`0x20..=0x7E`)
/// plus TUI box/status symbols.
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
        '|' | '│' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        '…' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x15, 0x00],
        '─' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '●' => [0x00, 0x0E, 0x1F, 0x1F, 0x1F, 0x0E, 0x00],
        '○' => [0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E, 0x00],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x00, 0x04, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn retro_ttf_loads_cleanly_in_egui_and_measures_fixed_width() {
        let ttf = build_retro_ttf();
        assert!(ttf.len() > 1000);

        let ctx = egui::Context::default();
        let mut defs = egui::FontDefinitions::default();
        defs.font_data.insert(
            "unbox_retro".into(),
            Arc::new(egui::FontData::from_owned(ttf)),
        );
        defs.families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "unbox_retro".into());
        defs.families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "unbox_retro".into());
        ctx.set_fonts(defs);

        // Run a headless frame so egui initializes its font atlas and verifies
        // our TrueType tables parse and rasterize cleanly in skrifa/harfrust.
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = egui::FontId::monospace(14.0);
            let w_i = ui
                .painter()
                .layout_no_wrap("i".into(), font.clone(), egui::Color32::WHITE)
                .size()
                .x;
            let w_w = ui
                .painter()
                .layout_no_wrap("W".into(), font.clone(), egui::Color32::WHITE)
                .size()
                .x;
            assert!(
                (w_i - w_w).abs() < 0.01,
                "retro bitmap font must be strictly monospaced: i={w_i}, W={w_w}"
            );
            assert!(
                (w_w - 12.0).abs() < 0.2,
                "at 14px (2x 5x7), 6px cell advance should be ~12.0px, got {w_w}"
            );
            ui.label(egui::RichText::new("LIVE | 1280x720 GLES [f] follow:ON").font(font));
        });
        let clipped = ctx.tessellate(out.shapes, out.pixels_per_point);
        assert!(!clipped.is_empty(), "expected rasterized glyph primitives");
        out.textures_delta.clear();
    }
}
