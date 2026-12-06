//! Region crops: exact fractional area-averaged downscale to `max_side`, lossless WebP for crisp
//! UI, with native WinRT JPEG fallback when lossless WebP bloats on photo-heavy pages.

use super::Region;
use crate::engine::Frame;

const JPEG_FALLBACK_BYTES: usize = 32_000;

fn crop_rgba(frame: &Frame, r: Region, max_side: u32) -> Result<(Vec<u8>, u32, u32, Region), String> {
    let need = (frame.width as usize).saturating_mul(frame.height as usize).saturating_mul(4);
    if frame.width == 0 || frame.height == 0 || frame.bgra.len() < need {
        return Err("empty or truncated frame".into());
    }
    let r = r.clamp(frame).filter(|c| c.w >= 1 && c.h >= 1).ok_or("crop region is outside the frame")?;
    let max_side = max_side.max(1);
    let longest = r.w.max(r.h);
    let (w, h) = if longest <= max_side {
        (r.w, r.h)
    } else {
        let s = max_side as f64 / longest as f64;
        (((r.w as f64 * s).round() as u32).max(1), ((r.h as f64 * s).round() as u32).max(1))
    };
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    let stride = frame.width as usize * 4;
    if w == r.w && h == r.h {
        for y in 0..h {
            let sy = (r.y + y) as usize;
            let row = sy * stride;
            for x in 0..w {
                let sx = (r.x + x) as usize;
                let i = row + sx * 4;
                let o = ((y * w + x) * 4) as usize;
                rgba[o] = frame.bgra[i + 2];
                rgba[o + 1] = frame.bgra[i + 1];
                rgba[o + 2] = frame.bgra[i];
                rgba[o + 3] = 255;
            }
        }
    } else {
        // Exact fractional area-weighted box filter (no integer-step shrink and no edge blur).
        let sx_step = r.w as f64 / w as f64;
        let sy_step = r.h as f64 / h as f64;
        for y in 0..h {
            let fy0 = r.y as f64 + y as f64 * sy_step;
            let fy1 = (r.y as f64 + (y + 1) as f64 * sy_step).min(frame.height as f64);
            let y0 = (fy0.floor() as u32).min(frame.height - 1);
            let y1 = (fy1.ceil() as u32).clamp(y0 + 1, frame.height);
            for x in 0..w {
                let fx0 = r.x as f64 + x as f64 * sx_step;
                let fx1 = (r.x as f64 + (x + 1) as f64 * sx_step).min(frame.width as f64);
                let x0 = (fx0.floor() as u32).min(frame.width - 1);
                let x1 = (fx1.ceil() as u32).clamp(x0 + 1, frame.width);
                let (mut rr, mut gg, mut bb, mut wsum) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
                for sy in y0..y1 {
                    let wy = (fy1.min((sy + 1) as f64) - fy0.max(sy as f64)).max(0.0);
                    if wy == 0.0 {
                        continue;
                    }
                    let row = sy as usize * stride;
                    for sx in x0..x1 {
                        let wx = (fx1.min((sx + 1) as f64) - fx0.max(sx as f64)).max(0.0);
                        let wt = wx * wy;
                        if wt == 0.0 {
                            continue;
                        }
                        let i = row + sx as usize * 4;
                        bb += frame.bgra[i] as f64 * wt;
                        gg += frame.bgra[i + 1] as f64 * wt;
                        rr += frame.bgra[i + 2] as f64 * wt;
                        wsum += wt;
                    }
                }
                let o = ((y * w + x) * 4) as usize;
                let inv = if wsum > 0.0 { 1.0 / wsum } else { 0.0 };
                rgba[o..o + 4].copy_from_slice(&[
                    (rr * inv).round().clamp(0.0, 255.0) as u8,
                    (gg * inv).round().clamp(0.0, 255.0) as u8,
                    (bb * inv).round().clamp(0.0, 255.0) as u8,
                    255,
                ]);
            }
        }
    }
    Ok((rgba, w, h, r))
}

fn encode_rgba(rgba: &[u8], w: u32, h: u32) -> Result<(Vec<u8>, u32, u32, &'static str), String> {
    let mut webp = Vec::new();
    image_webp::WebPEncoder::new(&mut webp)
        .encode(rgba, w, h, image_webp::ColorType::Rgba8)
        .map_err(|e| format!("webp: {e:?}"))?;
    if webp.len() > JPEG_FALLBACK_BYTES
        && let Ok(jpg) = encode_jpeg(rgba, w, h)
        && jpg.len() < webp.len()
    {
        return Ok((jpg, w, h, "image/jpeg"));
    }
    Ok((webp, w, h, "image/webp"))
}

/// Crop and downscale so the longer side is at most `max_side` (1:1 when already within `max_side`).
/// Returns `(bytes, out_w, out_h, mime)`.
pub fn crop_image(frame: &Frame, r: Region, max_side: u32) -> Result<(Vec<u8>, u32, u32, &'static str), String> {
    let (rgba, w, h, _) = crop_rgba(frame, r, max_side)?;
    encode_rgba(&rgba, w, h)
}

/// 3x5 bitmap glyphs for digits '0'..'9' (each row is 3 bits MSB..LSB).
const DIGITS_3X5: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

struct Canvas<'a> {
    rgba: &'a mut [u8],
    w: u32,
    h: u32,
}

impl Canvas<'_> {
    fn put(&mut self, x: i32, y: i32, c: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let o = ((y as u32 * self.w + x as u32) * 4) as usize;
        self.rgba[o..o + 4].copy_from_slice(&c);
    }

    fn fill(&mut self, x0: i32, y0: i32, rw: i32, rh: i32, c: [u8; 4]) {
        let x1 = (x0 + rw).min(self.w as i32);
        let y1 = (y0 + rh).min(self.h as i32);
        for y in y0.max(0)..y1 {
            for x in x0.max(0)..x1 {
                self.put(x, y, c);
            }
        }
    }

    fn blend(&mut self, x: i32, y: i32, c: [u8; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let o = ((y as u32 * self.w + x as u32) * 4) as usize;
        let inv = 1.0 - alpha;
        self.rgba[o] = (self.rgba[o] as f32 * inv + c[0] as f32 * alpha).round().clamp(0.0, 255.0) as u8;
        self.rgba[o + 1] = (self.rgba[o + 1] as f32 * inv + c[1] as f32 * alpha).round().clamp(0.0, 255.0) as u8;
        self.rgba[o + 2] = (self.rgba[o + 2] as f32 * inv + c[2] as f32 * alpha).round().clamp(0.0, 255.0) as u8;
        self.rgba[o + 3] = 255;
    }

    fn draw_number(&mut self, x: i32, y: i32, num: u32, scale: i32, color: [u8; 4]) {
        let label = num.to_string();
        let digit_w = 3 * scale;
        let gap = scale.max(1);
        let mut cx = x;
        for ch in label.bytes() {
            if let Some(glyph) = ch.checked_sub(b'0').and_then(|d| DIGITS_3X5.get(d as usize)) {
                for (row_i, &bits) in glyph.iter().enumerate() {
                    for col_i in 0..3 {
                        if (bits >> (2 - col_i)) & 1 != 0 {
                            self.fill(cx + col_i * scale, y + row_i as i32 * scale, scale, scale, color);
                        }
                    }
                }
            }
            cx += digit_w + gap;
        }
    }

    fn stroke(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 4]) {
        for x in x0..=x1 {
            self.put(x, y0, c);
            self.put(x, y1, c);
        }
        for y in y0..=y1 {
            self.put(x0, y, c);
            self.put(x1, y, c);
        }
    }
}

/// Crop `r` and stamp crisp Set-of-Mark `[id]` badges directly on each `(id, rect, selected)` tile
/// so a multimodal LLM can read exact element IDs off a CAPTCHA grid in one turn.
pub fn crop_annotated(
    frame: &Frame,
    r: Region,
    max_side: u32,
    boxes: &[(u32, crate::model::Rect, bool)],
) -> Result<(Vec<u8>, u32, u32, &'static str), String> {
    let (mut rgba, w, h, cr) = crop_rgba(frame, r, max_side)?;
    let sx = w as f64 / cr.w as f64;
    let sy = h as f64 / cr.h as f64;
    let white = [255, 255, 255, 255];
    let mut canvas = Canvas { rgba: &mut rgba, w, h };
    for &(id, rect, selected) in boxes {
        let x0 = ((rect.x - cr.x as f64) * sx).round() as i32;
        let y0 = ((rect.y - cr.y as f64) * sy).round() as i32;
        let x1 = ((rect.x + rect.w - cr.x as f64) * sx).round() as i32 - 1;
        let y1 = ((rect.y + rect.h - cr.y as f64) * sy).round() as i32 - 1;
        if x1 <= x0 + 4 || y1 <= y0 + 4 {
            continue;
        }
        let color = if selected { [22, 163, 74, 255] } else { [217, 30, 42, 255] };
        canvas.stroke(x0, y0, x1, y1, color);
        let label = id.to_string();
        let scale = 2i32;
        let pad = 3i32;
        let digit_w = 3 * scale;
        let gap = 2i32;
        let bw = label.len() as i32 * (digit_w + gap) - gap + pad * 2;
        let bh = 5 * scale + pad * 2;
        let bx = (x0 + 2).clamp(0, (w as i32 - bw - 1).max(0));
        let by = (y0 + 2).clamp(0, (h as i32 - bh - 1).max(0));
        canvas.fill(bx - 1, by - 1, bw + 2, bh + 2, white);
        canvas.fill(bx, by, bw, bh, color);
        let mut cx = bx + pad;
        for ch in label.bytes() {
            if let Some(glyph) = ch.checked_sub(b'0').and_then(|d| DIGITS_3X5.get(d as usize)) {
                for (row_i, &bits) in glyph.iter().enumerate() {
                    for col_i in 0..3 {
                        if (bits >> (2 - col_i)) & 1 != 0 {
                            canvas.fill(cx + col_i * scale, by + pad + row_i as i32 * scale, scale, scale, white);
                        }
                    }
                }
            }
            cx += digit_w + gap;
        }
    }
    if let Ok(jpg) = encode_jpeg(&rgba, w, h) {
        return Ok((jpg, w, h, "image/jpeg"));
    }
    encode_rgba(&rgba, w, h)
}

pub const RULER_LEFT_PAD: u32 = 40;
pub const RULER_TOP_PAD: u32 = 18;

pub struct RuledCrop {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub mime: &'static str,
    pub left_pad: u32,
    pub top_pad: u32,
}

/// Crop `r` and place it inside a slim dark outer coordinate ruler border showing target physical
/// pixel coordinates `(tx, ty)` in crisp `scale=2` digits (surviving JPEG 0.75) without obscuring
/// any inner pixel.
pub fn crop_with_ruler(
    frame: &Frame,
    r: Region,
    max_side: u32,
    target_origin: (u32, u32),
) -> Result<RuledCrop, String> {
    let (inner, iw, ih, cr) = crop_rgba(frame, r, max_side)?;
    let lp = RULER_LEFT_PAD;
    let tp = RULER_TOP_PAD;
    let ow = iw + lp;
    let oh = ih + tp;
    let bg = [17u8, 24, 39, 255];
    let mut rgba = vec![0u8; (ow as usize) * (oh as usize) * 4];
    for px in rgba.chunks_exact_mut(4) {
        px.copy_from_slice(&bg);
    }
    for y in 0..ih {
        let src = (y * iw * 4) as usize;
        let dst = (((y + tp) * ow + lp) * 4) as usize;
        rgba[dst..dst + (iw * 4) as usize].copy_from_slice(&inner[src..src + (iw * 4) as usize]);
    }
    let tx0 = target_origin.0 + cr.x;
    let ty0 = target_origin.1 + cr.y;
    let sx = iw as f64 / cr.w as f64;
    let sy = ih as f64 / cr.h as f64;
    let step_x: u32 = if cr.w > 520 { 100 } else { 50 };
    let step_y: u32 = if cr.h > 420 { 100 } else { 50 };
    let white = [248u8, 250, 252, 255];
    let tick_c = [148u8, 163, 184, 255];
    let mut canvas = Canvas { rgba: &mut rgba, w: ow, h: oh };
    for x in lp..ow {
        canvas.put(x as i32, (tp - 1) as i32, tick_c);
    }
    for y in tp..oh {
        canvas.put((lp - 1) as i32, y as i32, tick_c);
    }
    let first_x = tx0.div_ceil(step_x) * step_x;
    let mut tx = first_x;
    let mut last_label_right = lp as i32 - 4;
    while tx < tx0 + cr.w {
        let ix = lp as i32 + ((tx - tx0) as f64 * sx).round() as i32;
        for dy in 0..4 {
            canvas.put(ix, (tp as i32) - 1 - dy, white);
        }
        let mut gy = tp as i32 + 8;
        while gy < oh as i32 {
            canvas.blend(ix, gy, [255, 255, 255], 0.16);
            canvas.blend(ix + 1, gy, [0, 0, 0], 0.14);
            gy += 16;
        }
        let digits = tx.to_string().len() as i32;
        let lw = digits * 8 - 2;
        let lx = (ix - lw / 2).clamp(lp as i32 + 1, (ow as i32 - lw - 1).max(lp as i32 + 1));
        if lx >= last_label_right + 4 {
            canvas.draw_number(lx, 3, tx, 2, white);
            last_label_right = lx + lw;
        }
        tx += step_x;
    }
    let first_y = ty0.div_ceil(step_y) * step_y;
    let mut ty = first_y;
    let mut last_label_bottom = tp as i32 - 2;
    while ty < ty0 + cr.h {
        let iy = tp as i32 + ((ty - ty0) as f64 * sy).round() as i32;
        for dx in 0..4 {
            canvas.put((lp as i32) - 1 - dx, iy, white);
        }
        let mut gx = lp as i32 + 8;
        while gx < ow as i32 {
            canvas.blend(gx, iy, [255, 255, 255], 0.16);
            canvas.blend(gx, iy + 1, [0, 0, 0], 0.14);
            gx += 16;
        }
        let digits = ty.to_string().len() as i32;
        let lw = digits * 8 - 2;
        let ly = (iy - 5).clamp(tp as i32 + 1, (oh as i32 - 11).max(tp as i32 + 1));
        if ly >= last_label_bottom + 3 {
            let lx = ((lp as i32 - 6 - lw).max(2)).min(lp as i32 - 4);
            canvas.draw_number(lx, ly, ty, 2, white);
            last_label_bottom = ly + 10;
        }
        ty += step_y;
    }
    if let Ok(jpg) = encode_jpeg(&rgba, ow, oh) {
        return Ok(RuledCrop { bytes: jpg, width: ow, height: oh, mime: "image/jpeg", left_pad: lp, top_pad: tp });
    }
    let (bytes, width, height, mime) = encode_rgba(&rgba, ow, oh)?;
    Ok(RuledCrop { bytes, width, height, mime, left_pad: lp, top_pad: tp })
}

#[cfg(windows)]
fn encode_jpeg(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat, BitmapPropertySet, BitmapTypedValue};
    use windows::Foundation::PropertyType;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::core::HSTRING;
    let stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    let id = BitmapEncoder::JpegEncoderId().map_err(|e| e.to_string())?;
    let props = BitmapPropertySet::new().map_err(|e| e.to_string())?;
    if let Ok(val) = BitmapTypedValue::Create(&windows::Foundation::PropertyValue::CreateSingle(0.75).map_err(|e| e.to_string())?, PropertyType::Single) {
        let _ = props.Insert(&HSTRING::from("ImageQuality"), &val);
    }
    let enc = BitmapEncoder::CreateWithEncodingOptionsAsync(id, &stream, &props)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|e| e.to_string())?;
    enc.SetPixelData(BitmapPixelFormat::Rgba8, BitmapAlphaMode::Ignore, w, h, 96.0, 96.0, rgba)
        .map_err(|e| e.to_string())?;
    enc.FlushAsync().map_err(|e| e.to_string())?.join().map_err(|e| e.to_string())?;
    let size = stream.Size().map_err(|e| e.to_string())? as u32;
    let input = stream.GetInputStreamAt(0).map_err(|e| e.to_string())?;
    let reader = DataReader::CreateDataReader(&input).map_err(|e| e.to_string())?;
    reader.LoadAsync(size).map_err(|e| e.to_string())?.join().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

#[cfg(not(windows))]
fn encode_jpeg(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let enc = jpeg_encoder::Encoder::new(&mut out, 78);
    enc.encode(rgba, w as u16, h as u16, jpeg_encoder::ColorType::Rgba)
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_and_scales_fractionally() {
        let f = Frame { width: 1920, height: 1080, bgra: vec![128; 1920 * 1080 * 4] };
        let (bytes, w, h, mime) = crop_image(&f, Region { x: 0, y: 0, w: 1920, h: 1080 }, 1280).unwrap();
        assert_eq!(mime, "image/webp");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!((w, h), (1280, 720));
        let (_, w1, h1, _) = crop_image(&f, Region { x: 10, y: 10, w: 1280, h: 900 }, 1280).unwrap();
        assert_eq!((w1, h1), (1280, 900), "1280x900 must stay exact 1:1");
        let empty = Frame { width: 0, height: 0, bgra: Vec::new() };
        assert!(crop_image(&empty, Region { x: 0, y: 0, w: 10, h: 10 }, 1280).is_err());
    }

    #[test]
    fn jpeg_fallback_encodes_noisy_photo_frame_compactly() {
        let mut bgra = vec![255u8; 1280 * 720 * 4];
        let mut s = 0x1234_5678u32;
        for px in bgra.chunks_exact_mut(4) {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            px[0] = (s >> 24) as u8;
            px[1] = (s >> 16) as u8;
            px[2] = (s >> 8) as u8;
        }
        let f = Frame { width: 1280, height: 720, bgra };
        let (bytes, w, h, mime) = crop_image(&f, Region { x: 0, y: 0, w: 1280, h: 720 }, 1280).unwrap();
        assert_eq!((w, h), (1280, 720));
        assert_eq!(mime, "image/jpeg");
        assert_eq!(&bytes[0..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn crop_annotated_stamps_badges_and_encodes() {
        let f = Frame { width: 400, height: 400, bgra: vec![40; 400 * 400 * 4] };
        let boxes = vec![
            (71, crate::model::Rect { x: 20.0, y: 80.0, w: 100.0, h: 100.0 }, false),
            (72, crate::model::Rect { x: 130.0, y: 80.0, w: 100.0, h: 100.0 }, true),
        ];
        let (bytes, w, h, mime) = crop_annotated(&f, Region { x: 10, y: 10, w: 300, h: 300 }, 420, &boxes).unwrap();
        assert_eq!((w, h), (300, 300));
        assert_eq!(mime, "image/jpeg");
        assert!(!bytes.is_empty());
    }

    #[test]
    fn crop_with_ruler_adds_outer_border_without_shrinking_inner_pixels() {
        let f = Frame { width: 320, height: 180, bgra: vec![90; 320 * 180 * 4] };
        let rc = crop_with_ruler(&f, Region { x: 0, y: 0, w: 320, h: 180 }, 420, (200, 150)).unwrap();
        assert!(!rc.bytes.is_empty());
        assert!(rc.mime == "image/jpeg" || rc.mime == "image/webp");
        assert_eq!((rc.left_pad, rc.top_pad), (RULER_LEFT_PAD, RULER_TOP_PAD));
        assert_eq!((rc.width, rc.height), (320 + RULER_LEFT_PAD, 180 + RULER_TOP_PAD));
    }
}
