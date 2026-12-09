//! Vision over captured frames: UI boxes, OCR, crops. Coordinates are target pixels (window client
//! area or tab viewport, physical), the same space `act` x,y uses.

pub mod cache;
#[cfg(windows)]
pub mod capture;
pub mod cv;
pub mod detect;
pub mod diff;
pub mod encode;
pub mod gap;
pub mod ground;
#[cfg_attr(unix, path = "ocr_unix.rs")]
pub mod ocr;

use std::fmt::Write as _;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine as _;

use crate::engine::{Content, Frame, ToolOutput};
use cache::{FrameCache, Found, Look};

#[cfg(windows)]
pub use capture::capture_window;

static CACHE: LazyLock<FrameCache> = LazyLock::new(FrameCache::new);

/// The engine let go of target `id`: drop its cached frames.
pub fn forget(id: &str) {
    CACHE.forget(id);
}

/// Cached OCR lines (with per-word boxes) for region `r` of target `id`'s frame.
pub fn ocr_cached(id: &str, frame: &Frame, r: Region, hint: &str) -> Result<Vec<ocr::Line>, String> {
    let r = r.clamp(frame).ok_or_else(|| format!("region is outside the {}x{} frame", frame.width, frame.height))?;
    match CACHE.read(id, Look::Ocr, frame, r, hint)? {
        (Found::Lines(lines), _) => Ok(lines),
        _ => Ok(Vec::new()),
    }
}

/// Compact zero-screenshot text summary of a pixel-only target (OpenGL/DirectX/game/canvas):
/// fuses cached word/line OCR labels (clickable by `name` in `act`) with unlabeled interactive CV boxes.
pub fn summarize_pixel_target(id: &str, frame: &Frame, hint: &str) -> Option<String> {
    if frame.width < 16 || frame.height < 16 {
        return None;
    }
    let full = Region { x: 0, y: 0, w: frame.width, h: frame.height };
    let lines = ocr_cached(id, frame, full, hint).unwrap_or_default();
    let boxes = match CACHE.read(id, Look::Boxes, frame, full, hint) {
        Ok((Found::Boxes(b), _)) => b,
        _ => Vec::new(),
    };
    if lines.is_empty() && boxes.is_empty() {
        return None;
    }
    let zones = diff::detect_zones(frame);
    let mut out = String::new();
    if !lines.is_empty() {
        let mut items = Vec::new();
        for l in lines.iter().filter(|l| !l.text.trim().is_empty()).take(24) {
            let cx = l.x + l.w / 2.0;
            let cy = l.y + l.h / 2.0;
            let z = diff::zone_of_point(&zones, cx, cy);
            let label = crate::model::clip(l.text.trim(), 48).replace('"', "'");
            items.push(format!("\"{label}\" @{cx:.0},{cy:.0} [{z}]"));
        }
        if !items.is_empty() {
            let more = if lines.len() > 24 { format!(" (+{} more)", lines.len() - 24) } else { String::new() };
            let _ = write!(out, "pixel labels (act name=\"...\"): {}{more}", items.join(" | "));
        }
    }
    let unlabeled: Vec<_> = boxes
        .iter()
        .filter(|b| (16..=320).contains(&b.w) && (14..=120).contains(&b.h))
        .filter(|b| {
            let (bx0, by0, bx1, by1) = (b.x as f64, b.y as f64, (b.x + b.w) as f64, (b.y + b.h) as f64);
            !lines.iter().any(|l| {
                let cx = l.x + l.w / 2.0;
                let cy = l.y + l.h / 2.0;
                cx >= bx0 - 4.0 && cx <= bx1 + 4.0 && cy >= by0 - 4.0 && cy <= by1 + 4.0
            })
        })
        .take(10)
        .collect();
    if !unlabeled.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        let fmt_boxes: Vec<String> = unlabeled
            .iter()
            .map(|b| {
                let (cx, cy) = b.center();
                format!("{cx},{cy} ({}x{})", b.w, b.h)
            })
            .collect();
        let _ = write!(out, "pixel boxes (act x,y): {}", fmt_boxes.join(" | "));
    }
    (!out.is_empty()).then_some(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Region {
    /// The part of the region that lies inside the frame.
    pub fn clamp(self, f: &Frame) -> Option<Region> {
        if self.x >= f.width || self.y >= f.height {
            return None;
        }
        let w = self.w.min(f.width - self.x);
        let h = self.h.min(f.height - self.y);
        if w == 0 || h == 0 {
            return None;
        }
        Some(Region { x: self.x, y: self.y, w, h })
    }
}

pub const CROP_MAX_SIDE: u32 = 1280;
pub const CAPTCHA_CROP_MAX_SIDE: u32 = 420;

/// Crop a CAPTCHA challenge region, stamp `[id]` Set-of-Mark badges onto every tile, and return
/// `(base64_data, mime, out_w, out_h)`.
pub fn captcha_crop_b64(
    frame: &Frame,
    r: Region,
    boxes: &[(u32, crate::model::Rect, bool)],
) -> Result<(String, &'static str, u32, u32), String> {
    let (bytes, w, h, mime) = encode::crop_annotated(frame, r, CAPTCHA_CROP_MAX_SIDE, boxes)?;
    Ok((base64::engine::general_purpose::STANDARD.encode(&bytes), mime, w, h))
}

pub struct RuledCropB64 {
    pub b64: String,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub left_pad: u32,
    pub top_pad: u32,
}

/// Crop a non-tile CAPTCHA challenge (slider, puzzle, rotation, canvas) with a slim outer target-px
/// ruler border so the model reads `act` coordinates directly without mental math.
pub fn captcha_crop_ruled_b64(frame: &Frame, r: Region, target_origin: (u32, u32)) -> Result<RuledCropB64, String> {
    let rc = encode::crop_with_ruler(frame, r, CAPTCHA_CROP_MAX_SIDE, target_origin)?;
    Ok(RuledCropB64 {
        b64: base64::engine::general_purpose::STANDARD.encode(&rc.bytes),
        mime: rc.mime,
        width: rc.width,
        height: rc.height,
        left_pad: rc.left_pad,
        top_pad: rc.top_pad,
    })
}

/// Crop a pre-clipped frame whose top-left sits at `origin` in target physical pixels.
pub fn run_crop_offset(id: &str, rev: u64, r: Region, origin: (u32, u32), frame: &Frame) -> Result<ToolOutput, String> {
    let r = r.clamp(frame).ok_or_else(|| format!("region is outside the {}x{} clip", frame.width, frame.height))?;
    let (bytes, w, h, mime) = encode::crop_image(frame, r, CROP_MAX_SIDE)?;
    let fmt = mime.strip_prefix("image/").unwrap_or(mime);
    let tx = origin.0 + r.x;
    let ty = origin.1 + r.y;
    let note = if w == r.w && h == r.h {
        format!(
            "{id} rev {rev} crop {tx},{ty} {}x{} ({} bytes {fmt}). Image pixel (px,py) = target ({tx} + px, {ty} + py)",
            r.w,
            r.h,
            bytes.len()
        )
    } else {
        format!(
            "{id} rev {rev} crop {tx},{ty} {}x{} -> {w}x{h} ({} bytes {fmt}). Image pixel (px,py) = target ({tx} + px*{}/{w}, {ty} + py*{}/{h})",
            r.w,
            r.h,
            bytes.len(),
            r.w,
            r.h
        )
    };
    Ok(ToolOutput {
        content: vec![
            Content::Text(note),
            Content::Image { data: base64::engine::general_purpose::STANDARD.encode(&bytes), mime: mime.into() },
        ],
        is_error: false,
    })
}

/// `hint` is text already known about the target (title, element names); it picks the OCR language.
/// `games`: processes that keep the ML detector off the GPU while they run.
pub fn run(id: &str, rev: u64, mode: &str, region: Option<Region>, frame: &Frame, hint: &str, games: &[String]) -> Result<ToolOutput, String> {
    let full = Region { x: 0, y: 0, w: frame.width, h: frame.height };
    let r = match region {
        Some(r) => r.clamp(frame).ok_or_else(|| format!("region is outside the {}x{} target", frame.width, frame.height))?,
        None => full,
    };
    let started = std::time::Instant::now();
    match mode {
        "boxes" | "ocr" => {
            let look = if mode == "boxes" { Look::Boxes } else { Look::Ocr };
            let (found, cached) = CACHE.read(id, look, frame, r, hint)?;
            Ok(ToolOutput::text(describe(&found, id, rev, r, frame, &took(started.elapsed(), cached))))
        }
        "crop" => {
            let (bytes, w, h, mime) = encode::crop_image(frame, r, CROP_MAX_SIDE)?;
            let fmt = mime.strip_prefix("image/").unwrap_or(mime);
            let note = if w == r.w && h == r.h {
                format!(
                    "{id} rev {rev} crop {},{} {}x{} ({} bytes {fmt}). Image pixel (px,py) = target ({} + px, {} + py)",
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    bytes.len(),
                    r.x,
                    r.y
                )
            } else {
                format!(
                    "{id} rev {rev} crop {},{} {}x{} -> {w}x{h} ({} bytes {fmt}). Image pixel (px,py) = target ({} + px*{}/{w}, {} + py*{}/{h})",
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    bytes.len(),
                    r.x,
                    r.w,
                    r.y,
                    r.h
                )
            };
            Ok(ToolOutput {
                content: vec![
                    Content::Text(note),
                    Content::Image { data: base64::engine::general_purpose::STANDARD.encode(&bytes), mime: mime.into() },
                ],
                is_error: false,
            })
        }
        "detect" => {
            let mut model_meta: Option<(f64, String)> = None;
            let (found, cached) = CACHE.read_detect(id, frame, r, || {
                let reply = detect::detect(frame, r, games)?;
                model_meta = Some((reply.ms, reply.device));
                Ok(reply.found)
            })?;
            let timing = match model_meta {
                Some((ms, dev)) => format!("{} ms, model {:.0} ms on the {}", started.elapsed().as_millis(), ms, dev.to_uppercase()),
                None => took(started.elapsed(), cached),
            };
            let mut out = format!(
                "{id} rev {rev} detect in {},{} {}x{} of {}x{} ({} found, {timing}). Each: id center_x,center_y w x h score class\n",
                r.x,
                r.y,
                r.w,
                r.h,
                frame.width,
                frame.height,
                found.len(),
            );
            for (i, d) in found.iter().enumerate() {
                let cls = match &d.label {
                    Some(l) if !l.is_empty() => l.clone(),
                    _ => format!("class {}", d.class_id),
                };
                let _ = writeln!(out, "d{} {:.0},{:.0} {:.0}x{:.0} {:.2} {cls}", i + 1, d.x + d.w / 2.0, d.y + d.h / 2.0, d.w, d.h, d.score);
            }
            if found.is_empty() {
                out.push_str("(nothing found; try boxes, ocr or crop)\n");
            }
            Ok(ToolOutput::text(out))
        }
        other => Err(format!("unknown vision mode '{other}'")),
    }
}

/// "12 ms", or "0 ms, cached" when the answer is the earlier one for the same pixels.
fn took(t: Duration, cached: bool) -> String {
    format!("{} ms{}", t.as_millis(), if cached { ", cached" } else { "" })
}

/// The text of a `boxes` or `ocr` answer.
fn describe(found: &Found, id: &str, rev: u64, r: Region, frame: &Frame, took: &str) -> String {
    match found {
        Found::Boxes(boxes) => {
            let mut out = format!(
                "{id} rev {rev} boxes in {},{} {}x{} of {}x{} ({} found, {took}). Each: id center_x,center_y w x h\n",
                r.x,
                r.y,
                r.w,
                r.h,
                frame.width,
                frame.height,
                boxes.len()
            );
            for (i, b) in boxes.iter().enumerate() {
                let (cx, cy) = b.center();
                let _ = writeln!(out, "b{} {cx},{cy} {}x{}", i + 1, b.w, b.h);
            }
            if boxes.is_empty() {
                out.push_str("(no boxes; try ocr or crop)\n");
            }
            out
        }
        Found::Lines(lines) => {
            let mut out = format!("{id} rev {rev} ocr ({} lines, {took}). Each: id center_x,center_y w x h \"text\"\n", lines.len());
            for (i, l) in lines.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "o{} {:.0},{:.0} {:.0}x{:.0} \"{}\"",
                    i + 1,
                    l.x + l.w / 2.0,
                    l.y + l.h / 2.0,
                    l.w,
                    l.h,
                    crate::model::clip(&l.text, 120).replace('"', "'")
                );
            }
            if lines.is_empty() {
                out.push_str("(no text found)\n");
            }
            out
        }
        Found::Detections(_) => String::new(),
    }
}

pub fn parse_region(s: &str) -> Result<Region, String> {
    let nums: Vec<f64> = s
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<f64>().map_err(|_| format!("region '{s}': use \"x,y,w,h\"")))
        .collect::<Result<_, _>>()?;
    if nums.len() != 4 || nums.iter().any(|n| *n < 0.0) || nums[2] < 1.0 || nums[3] < 1.0 {
        return Err(format!("region '{s}': use \"x,y,w,h\" with w,h >= 1"));
    }
    Ok(Region { x: nums[0] as u32, y: nums[1] as u32, w: nums[2] as u32, h: nums[3] as u32 })
}

/// Fast FNV-1a hash of the BGRA pixels inside `region` (or the entire frame when `None`),
/// used by `wait_for` / `expect` `pixel_changed` and `pixel:x,y,w,h`.
pub fn region_hash(frame: &Frame, region: Option<Region>) -> u64 {
    let full = Region { x: 0, y: 0, w: frame.width, h: frame.height };
    let Some(r) = region.map_or(Some(full), |r| r.clamp(frame)) else {
        return 0;
    };
    let stride = frame.width as usize * 4;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h ^= (r.w as u64) << 32 | r.h as u64;
    h = h.wrapping_mul(0x100_0000_01b3);
    for y in r.y..r.y + r.h {
        let start = y as usize * stride + r.x as usize * 4;
        let end = (start + r.w as usize * 4).min(frame.bgra.len());
        if start >= end {
            continue;
        }
        let mut chunks = frame.bgra[start..end].chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_le_bytes(chunk.try_into().unwrap());
            h ^= word;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            h ^= u64::from_le_bytes(tail);
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// Encode a BGRA frame as PNG with fast compression, to move frames between processes.
pub fn encode_png(f: &Frame) -> Result<Vec<u8>, String> {
    let mut rgba = f.bgra.clone();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, f.width, f.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut w = enc.write_header().map_err(|e| format!("png: {e}"))?;
        w.write_image_data(&rgba).map_err(|e| format!("png: {e}"))?;
    }
    Ok(out)
}

/// Decode a PNG into a BGRA frame.
pub fn decode_png(bytes: &[u8]) -> Result<Frame, String> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|e| format!("png: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or("png: image too large")?];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("png: {e}"))?;
    let (w, h) = (info.width, info.height);
    let px = (w * h) as usize;
    let mut bgra = vec![0u8; px * 4];
    match info.color_type {
        png::ColorType::Rgba => {
            for i in 0..px {
                bgra[i * 4] = buf[i * 4 + 2];
                bgra[i * 4 + 1] = buf[i * 4 + 1];
                bgra[i * 4 + 2] = buf[i * 4];
                bgra[i * 4 + 3] = buf[i * 4 + 3];
            }
        }
        png::ColorType::Rgb => {
            for i in 0..px {
                bgra[i * 4] = buf[i * 3 + 2];
                bgra[i * 4 + 1] = buf[i * 3 + 1];
                bgra[i * 4 + 2] = buf[i * 3];
                bgra[i * 4 + 3] = 255;
            }
        }
        png::ColorType::Grayscale | png::ColorType::GrayscaleAlpha => {
            let step = if info.color_type == png::ColorType::Grayscale { 1 } else { 2 };
            for i in 0..px {
                let g = buf[i * step];
                bgra[i * 4..i * 4 + 4].copy_from_slice(&[g, g, g, 255]);
            }
        }
        other => return Err(format!("png: unsupported color type {other:?}")),
    }
    Ok(Frame { width: w, height: h, bgra })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip_keeps_pixels() {
        let mut f = Frame { width: 3, height: 2, bgra: vec![0; 24] };
        f.bgra[4..8].copy_from_slice(&[10, 20, 30, 255]);
        let back = decode_png(&encode_png(&f).unwrap()).unwrap();
        assert_eq!((back.width, back.height), (3, 2));
        assert_eq!(&back.bgra[4..8], &[10, 20, 30, 255]);
    }

    fn text(out: ToolOutput) -> String {
        match out.content.into_iter().next() {
            Some(Content::Text(t)) => t,
            other => panic!("not text: {other:?}"),
        }
    }

    #[test]
    fn a_repeated_look_at_the_same_pixels_says_it_is_cached() {
        // A light frame with a dark 40x20 button outline.
        let mut f = Frame { width: 120, height: 60, bgra: vec![240; 120 * 60 * 4] };
        for y in 20..40 {
            for x in 20..60 {
                if x == 20 || x == 59 || y == 20 || y == 39 {
                    f.bgra[(y * 120 + x) * 4..][..3].fill(40);
                }
            }
        }
        let first = text(run("w97", 1, "boxes", None, &f, "", &[]).unwrap());
        let again = text(run("w97", 2, "boxes", None, &f, "", &[]).unwrap());
        assert!(!first.contains("cached") && again.contains(" ms, cached). Each:"), "{first}\n{again}");
        assert!(again.starts_with("w97 rev 2 boxes in 0,0 120x60 of 120x60 (1 found, "), "{again}");
        assert_eq!(first.lines().skip(1).collect::<Vec<_>>(), again.lines().skip(1).collect::<Vec<_>>());
    }

    #[test]
    fn regions() {
        assert_eq!(parse_region("10,20,30,40").unwrap(), Region { x: 10, y: 20, w: 30, h: 40 });
        assert_eq!(parse_region(" 1 2 3 4 ").unwrap(), Region { x: 1, y: 2, w: 3, h: 4 });
        assert!(parse_region("1,2,3").is_err());
        assert!(parse_region("1,2,0,4").is_err());
        let f = Frame { width: 10, height: 10, bgra: vec![0; 400] };
        assert_eq!(Region { x: 0, y: 0, w: 0, h: 5 }.clamp(&f), None);
        assert_eq!(Region { x: 0, y: 0, w: 5, h: 0 }.clamp(&f), None);
        assert_eq!(Region { x: 8, y: 8, w: 5, h: 5 }.clamp(&f), Some(Region { x: 8, y: 8, w: 2, h: 2 }));
    }
}
