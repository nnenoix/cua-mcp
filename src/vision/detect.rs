//! Level B of `vision`: an ONNX detector of UI elements, for icons and drawn controls that `boxes`
//! and `ocr` miss. Windows runs the model itself (Windows.AI.MachineLearning: the ONNX Runtime and
//! DirectML that ship with Windows), in a helper process (`cua-mcp onnx-detect`) that loads it on
//! the first request and exits after IDLE without one, taking its GPU memory with it.
//!
//! The model is the file `<data dir>\models\ui-detector.onnx`: a DETR-style detector (RT-DETR,
//! D-FINE, RF-DETR exports) with one image input [1,3,H,W] and two outputs, class logits [1,Q,C]
//! and boxes [1,Q,4] as cx,cy,w,h in 0..1. `ui-detector.json` next to it may name the tensors and
//! set the input size, the normalization, the score function and the threshold.

use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::Region;
use crate::engine::Frame;

/// How the model is fed and read; `ui-detector.json` overrides any field.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default)]
pub struct Spec {
    /// "auto", "detr" (two outputs: logits + boxes), or "yolo" (single output [1,4+C,N] or [1,N,4+C]).
    pub format: String,
    /// Tensor names; empty: the model's only input, and the outputs told apart by shape.
    pub input: String,
    pub logits: String,
    pub boxes: String,
    /// Input width and height where the model leaves them open.
    pub size: [u32; 2],
    pub mean: [f32; 3],
    pub std: [f32; 3],
    /// "sigmoid" (RT-DETR, D-FINE, RF-DETR), "softmax" (DETR), or "prob" (already 0..1, e.g. YOLO).
    pub score: String,
    pub threshold: f32,
    /// Preserve aspect ratio with gray padding (114/255) instead of stretching to input size.
    pub letterbox: bool,
    /// Optional human-readable class names indexed by `class_id`.
    pub labels: Vec<String>,
    /// Execution device preference: "auto" (GPU on Windows unless game/fullscreen), "cpu" (0 VRAM), or "gpu".
    pub device: String,
    /// YOLO feature-map strides (default `[8, 16, 32]`; P2-P4 small-icon heads use `[4, 8, 16]`).
    pub strides: Vec<u32>,
}

impl Default for Spec {
    fn default() -> Spec {
        Spec {
            format: "auto".into(),
            input: String::new(),
            logits: String::new(),
            boxes: String::new(),
            size: [640, 640],
            mean: [0.485, 0.456, 0.406],
            std: [0.229, 0.224, 0.225],
            score: "sigmoid".into(),
            threshold: 0.35,
            letterbox: false,
            labels: Vec::new(),
            device: "auto".into(),
            strides: Vec::new(),
        }
    }
}

impl Spec {
    pub fn effective_strides(&self) -> &[u32] {
        if self.strides.is_empty() { &[8, 16, 32] } else { &self.strides }
    }

    pub fn max_stride(&self) -> u32 {
        self.effective_strides().iter().copied().max().unwrap_or(STRIDE).max(1)
    }
}

/// One found element, in the pixels of the frame it was found in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Detection {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub score: f32,
    /// The model's class index: what kind of element, in the model's own label order.
    pub class_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Gpu,
    Cpu,
}

/// The GPU, unless a listed game runs or a full-screen app is in front: then the CPU, on two
/// threads, leaves the GPU to it. `quns` is SHQueryUserNotificationState.
pub fn pick_device(game_running: bool, quns: i32) -> Device {
    if game_running || (2..=4).contains(&quns) { Device::Cpu } else { Device::Gpu }
}

/// The region of the frame as the model's input: stretched to `w`x`h` (bilinear), RGB, scaled to
/// 0..1 and normalized per channel, in C,H,W order.
pub fn preprocess(f: &Frame, r: Region, w: u32, h: u32, mean: [f32; 3], std: [f32; 3]) -> Vec<f32> {
    let (w, h) = (w as usize, h as usize);
    let plane = w * h;
    let mut out = vec![0f32; 3 * plane];
    let (sx, sy) = (r.w as f32 / w as f32, r.h as f32 / h as f32);
    let (last_x, last_y) = ((r.x + r.w - 1) as usize, (r.y + r.h - 1) as usize);
    let stride = f.width as usize * 4;
    let at = |x: usize, y: usize, c: usize| f32::from(f.bgra[y * stride + x * 4 + c]);
    for oy in 0..h {
        let fy = r.y as f32 + ((oy as f32 + 0.5) * sy - 0.5).max(0.0);
        let y0 = (fy as usize).min(last_y);
        let (y1, ty) = ((y0 + 1).min(last_y), (fy - y0 as f32).clamp(0.0, 1.0));
        for ox in 0..w {
            let fx = r.x as f32 + ((ox as f32 + 0.5) * sx - 0.5).max(0.0);
            let x0 = (fx as usize).min(last_x);
            let (x1, tx) = ((x0 + 1).min(last_x), (fx - x0 as f32).clamp(0.0, 1.0));
            // Planes R, G, B from the frame's B, G, R, A bytes.
            for (c, byte) in [(0, 2), (1, 1), (2, 0)] {
                let top = at(x0, y0, byte) * (1.0 - tx) + at(x1, y0, byte) * tx;
                let bottom = at(x0, y1, byte) * (1.0 - tx) + at(x1, y1, byte) * tx;
                let v = (top * (1.0 - ty) + bottom * ty) / 255.0;
                out[c * plane + oy * w + ox] = (v - mean[c]) / std[c];
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
pub struct Letterbox {
    pub scale: f32,
    pub pad_x: f32,
    pub pad_y: f32,
}

/// Like `preprocess`, but preserves aspect ratio by scaling to fit inside `w`x`h` and centering
/// with gray (114/255) padding, matching Ultralytics/YOLO preprocessing.
pub fn preprocess_letterbox(f: &Frame, r: Region, w: u32, h: u32, mean: [f32; 3], std: [f32; 3]) -> (Vec<f32>, Letterbox) {
    let scale = (w as f32 / r.w as f32).min(h as f32 / r.h as f32);
    let nw = ((r.w as f32 * scale).round() as u32).clamp(1, w);
    let nh = ((r.h as f32 * scale).round() as u32).clamp(1, h);
    let pad_x = (w - nw) / 2;
    let pad_y = (h - nh) / 2;
    let (wi, hi) = (w as usize, h as usize);
    let plane = wi * hi;
    let mut out = vec![0f32; 3 * plane];
    let pad_val = 114.0 / 255.0;
    for c in 0..3 {
        let pv = (pad_val - mean[c]) / std[c];
        out[c * plane..(c + 1) * plane].fill(pv);
    }
    let (sx, sy) = (r.w as f32 / nw as f32, r.h as f32 / nh as f32);
    let (last_x, last_y) = ((r.x + r.w - 1) as usize, (r.y + r.h - 1) as usize);
    let stride = f.width as usize * 4;
    let at = |x: usize, y: usize, c: usize| f32::from(f.bgra[y * stride + x * 4 + c]);
    for oy in 0..nh as usize {
        let fy = r.y as f32 + ((oy as f32 + 0.5) * sy - 0.5).max(0.0);
        let y0 = (fy as usize).min(last_y);
        let (y1, ty) = ((y0 + 1).min(last_y), (fy - y0 as f32).clamp(0.0, 1.0));
        let dy = pad_y as usize + oy;
        for ox in 0..nw as usize {
            let fx = r.x as f32 + ((ox as f32 + 0.5) * sx - 0.5).max(0.0);
            let x0 = (fx as usize).min(last_x);
            let (x1, tx) = ((x0 + 1).min(last_x), (fx - x0 as f32).clamp(0.0, 1.0));
            let dx = pad_x as usize + ox;
            for (c, byte) in [(0, 2), (1, 1), (2, 0)] {
                let top = at(x0, y0, byte) * (1.0 - tx) + at(x1, y0, byte) * tx;
                let bottom = at(x0, y1, byte) * (1.0 - tx) + at(x1, y1, byte) * tx;
                let v = (top * (1.0 - ty) + bottom * ty) / 255.0;
                out[c * plane + dy * wi + dx] = (v - mean[c]) / std[c];
            }
        }
    }
    (out, Letterbox { scale, pad_x: pad_x as f32, pad_y: pad_y as f32 })
}

/// YOLO-style models take input sides in multiples of this.
const STRIDE: u32 = 32;

/// The letterbox canvas for an `rw`x`rh` region on a model that takes any input height and width:
/// the region's shape at its own size or smaller (never blown up), inside `max_w`x`max_h`, each
/// side rounded up to a multiple of `stride` and kept between one stride and the limit's last one.
pub fn rect_letterbox_dims(rw: u32, rh: u32, max_w: u32, max_h: u32, stride: u32) -> (u32, u32) {
    let stride = stride.max(1);
    let (rw, rh) = (rw.max(1), rh.max(1));
    let scale = (f64::from(max_w) / f64::from(rw)).min(f64::from(max_h) / f64::from(rh)).min(1.0);
    let side = |len: u32, max: u32| {
        let fitted = (f64::from(len) * scale).round() as u32;
        let top = (max / stride * stride).max(stride);
        fitted.div_ceil(stride).saturating_mul(stride).clamp(stride, top)
    };
    (side(rw, max_w), side(rh, max_h))
}

/// The input width and height to feed for an `fw`x`fh` frame: a canvas shaped like the frame when
/// the model letterboxes and leaves height and width open, else the fixed `size` ([w, h]).
pub fn model_input(fw: u32, fh: u32, size: [u32; 2], dynamic_hw: bool, letterbox: bool) -> (u32, u32) {
    model_input_with_stride(fw, fh, size, dynamic_hw, letterbox, STRIDE)
}

pub fn model_input_with_stride(fw: u32, fh: u32, size: [u32; 2], dynamic_hw: bool, letterbox: bool, stride: u32) -> (u32, u32) {
    if dynamic_hw && letterbox { rect_letterbox_dims(fw, fh, size[0], size[1], stride) } else { (size[0], size[1]) }
}

/// Split very large high-DPI / 4K / 5K frames (`> 2x` model width or `> 1.5x` height) into at most
/// 6 overlapping tiles (10% overlap) so tiny 16-24 px toolbar icons never collapse below a stride cell.
/// Normal windows and standard browser viewports (`<= 1280x960` for a 640-max model) stay single-pass.
pub fn tile_regions(fw: u32, fh: u32, size: [u32; 2], dynamic_hw: bool, letterbox: bool) -> Vec<Region> {
    let full = Region { x: 0, y: 0, w: fw, h: fh };
    if !dynamic_hw || !letterbox || fw == 0 || fh == 0 {
        return vec![full];
    }
    let max_tw = size[0].saturating_mul(2).max(1280);
    let max_th = (size[1].saturating_mul(3) / 2).max(960);
    if fw <= max_tw && fh <= max_th {
        return vec![full];
    }
    let mut cols = fw.div_ceil(max_tw).max(1);
    let mut rows = fh.div_ceil(max_th).max(1);
    if cols.saturating_mul(rows) > 6 {
        if cols > rows {
            cols = 3;
            rows = 2;
        } else {
            cols = 2;
            rows = 3;
        }
    }
    let step_x = fw as f64 / cols as f64;
    let step_y = fh as f64 / rows as f64;
    let ov_x = (step_x * 0.10).round() as u32;
    let ov_y = (step_y * 0.10).round() as u32;
    let mut tiles = Vec::with_capacity((cols * rows) as usize);
    for ry in 0..rows {
        let y0 = ((ry as f64 * step_y).floor() as u32).saturating_sub(if ry > 0 { ov_y } else { 0 });
        let y1 = ((((ry + 1) as f64 * step_y).round() as u32) + if ry + 1 < rows { ov_y } else { 0 }).min(fh);
        for cx in 0..cols {
            let x0 = ((cx as f64 * step_x).floor() as u32).saturating_sub(if cx > 0 { ov_x } else { 0 });
            let x1 = ((((cx + 1) as f64 * step_x).round() as u32) + if cx + 1 < cols { ov_x } else { 0 }).min(fw);
            if x1 > x0 && y1 > y0 {
                tiles.push(Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
            }
        }
    }
    if tiles.is_empty() { vec![full] } else { tiles }
}

/// Merge detections from overlapping tiles via score-sorted NMS.
pub fn merge_tile_detections(mut all: Vec<Detection>, limit: usize) -> Vec<Detection> {
    all.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::with_capacity(all.len().min(limit));
    for d in all {
        if kept.len() >= limit {
            break;
        }
        if kept.iter().all(|k| iou(k, &d) < YOLO_NMS_IOU) {
            kept.push(d);
        }
    }
    kept
}

/// Boxes this much alike are one element found twice.
const SAME_BOX_IOU: f32 = 0.7;
const YOLO_NMS_IOU: f32 = 0.45;

fn sigmoid(v: f32) -> f32 {
    1.0 / (1.0 + (-v).exp())
}

/// A query's best class and its score; with softmax the last class is "nothing" and never best.
fn best_class(logits: &[f32], softmax: bool) -> (u32, f32) {
    let objects = if softmax { &logits[..logits.len().saturating_sub(1)] } else { logits };
    let (class, best) = objects.iter().copied().enumerate().fold((0, f32::NEG_INFINITY), |a, (i, v)| if v > a.1 { (i, v) } else { a });
    let score = if softmax {
        let top = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let sum: f32 = logits.iter().map(|v| (v - top).exp()).sum();
        (best - top).exp() / sum
    } else {
        sigmoid(best)
    };
    (class as u32, score)
}

fn iou(a: &Detection, b: &Detection) -> f32 {
    let ix = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
    let iy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
    if ix <= 0.0 || iy <= 0.0 {
        return 0.0;
    }
    let inter = ix * iy;
    inter / (a.w * a.h + b.w * b.h - inter)
}

/// The model's queries that pass the threshold, best first, in frame pixels of region `r`;
/// a box found twice is kept once.
pub fn decode(logits: &[f32], boxes: &[f32], r: Region, spec: &Spec) -> Vec<Detection> {
    let q = boxes.len() / 4;
    if q == 0 || !logits.len().is_multiple_of(q) {
        return Vec::new();
    }
    let c = logits.len() / q;
    let softmax = spec.score.eq_ignore_ascii_case("softmax");
    let (rw, rh) = (r.w as f32, r.h as f32);
    let mut found: Vec<Detection> = (0..q)
        .filter_map(|i| {
            let (class_id, score) = best_class(&logits[i * c..(i + 1) * c], softmax);
            let b = &boxes[i * 4..i * 4 + 4];
            let (x0, y0) = ((b[0] - b[2] / 2.0).clamp(0.0, 1.0), (b[1] - b[3] / 2.0).clamp(0.0, 1.0));
            let (x1, y1) = ((b[0] + b[2] / 2.0).clamp(0.0, 1.0), (b[1] + b[3] / 2.0).clamp(0.0, 1.0));
            let label = spec.labels.get(class_id as usize).cloned();
            let d = Detection {
                x: r.x as f32 + x0 * rw,
                y: r.y as f32 + y0 * rh,
                w: (x1 - x0) * rw,
                h: (y1 - y0) * rh,
                score,
                class_id,
                label,
            };
            (score >= spec.threshold && d.w >= 1.0 && d.h >= 1.0).then_some(d)
        })
        .collect();
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::with_capacity(found.len());
    for d in found {
        if kept.iter().all(|k| iou(k, &d) < SAME_BOX_IOU) {
            kept.push(d);
        }
    }
    kept
}

/// Decode a single-tensor YOLO output (`[1, 4+C, N]` channel-first or `[1, N, 4+C]` anchor-first)
/// into frame pixels of region `r` with NMS.
/// Anchor count of a YOLO head with the given `strides` on a `w`x`h` canvas.
fn yolo_anchors(w: u32, h: u32, strides: &[u32]) -> usize {
    strides.iter().filter(|&&s| s > 0).map(|s| (w.div_ceil(*s) * h.div_ceil(*s)) as usize).sum()
}

pub fn decode_yolo(
    data: &[f32],
    dims: &[i64],
    r: Region,
    in_w: u32,
    in_h: u32,
    lb: Option<Letterbox>,
    spec: &Spec,
) -> Vec<Detection> {
    if dims.len() != 3 {
        return Vec::new();
    }
    let (d1, d2) = (dims[1] as usize, dims[2] as usize);
    if d1 < 5 && d2 < 5 {
        return Vec::new();
    }
    // YOLO11/v8 standard export is [1, 4+C, N] where d1 << d2 (e.g. [1, 5, 33600] or [1, 84, 8400]).
    // When only one dimension is >= 5 (e.g. tiny synthetic [1, 5, 3]), that dimension is channels.
    // A small rectangular canvas can have fewer anchors than channels: its anchor count settles it.
    let anchors = yolo_anchors(in_w, in_h, spec.effective_strides());
    let channel_first = if d2 == anchors {
        true
    } else if d1 == anchors {
        false
    } else if d1 >= 5 && d2 >= 5 {
        d1 < d2
    } else {
        d1 >= 5
    };
    let (ch, n) = if channel_first { (d1, d2) } else { (d2, d1) };
    if ch < 5 || data.len() < ch * n {
        return Vec::new();
    }
    let classes = ch - 4;
    let use_sigmoid = spec.score.eq_ignore_ascii_case("sigmoid");
    let at = |c: usize, i: usize| if channel_first { data[c * n + i] } else { data[i * ch + c] };
    let (rw, rh) = (r.w as f32, r.h as f32);
    let (iw, ih) = (in_w as f32, in_h as f32);
    let mut found: Vec<Detection> = Vec::new();
    for i in 0..n {
        let mut best_c = 0u32;
        let mut best_s = f32::NEG_INFINITY;
        for c in 0..classes {
            let raw = at(4 + c, i);
            let s = if use_sigmoid { sigmoid(raw) } else { raw };
            if s > best_s {
                best_s = s;
                best_c = c as u32;
            }
        }
        if best_s < spec.threshold {
            continue;
        }
        let (mut cx, mut cy, mut bw, mut bh) = (at(0, i), at(1, i), at(2, i), at(3, i));
        // Support both normalized 0..1 and input-pixel 0..W/H coordinates.
        if cx <= 1.5 && cy <= 1.5 && bw <= 1.5 && bh <= 1.5 {
            cx *= iw;
            cy *= ih;
            bw *= iw;
            bh *= ih;
        }
        let (x0_in, y0_in, x1_in, y1_in) = (cx - bw * 0.5, cy - bh * 0.5, cx + bw * 0.5, cy + bh * 0.5);
        let (x0, y0, x1, y1) = match lb {
            Some(l) => (
                ((x0_in - l.pad_x) / l.scale).clamp(0.0, rw),
                ((y0_in - l.pad_y) / l.scale).clamp(0.0, rh),
                ((x1_in - l.pad_x) / l.scale).clamp(0.0, rw),
                ((y1_in - l.pad_y) / l.scale).clamp(0.0, rh),
            ),
            None => (
                (x0_in / iw * rw).clamp(0.0, rw),
                (y0_in / ih * rh).clamp(0.0, rh),
                (x1_in / iw * rw).clamp(0.0, rw),
                (y1_in / ih * rh).clamp(0.0, rh),
            ),
        };
        let (w, h) = (x1 - x0, y1 - y0);
        if w >= 2.0 && h >= 2.0 {
            found.push(Detection {
                x: r.x as f32 + x0,
                y: r.y as f32 + y0,
                w,
                h,
                score: best_s,
                class_id: best_c,
                label: spec.labels.get(best_c as usize).cloned(),
            });
        }
    }
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::with_capacity(found.len().min(300));
    for d in found {
        if kept.len() >= 300 {
            break;
        }
        if kept.iter().all(|k| iou(k, &d) < YOLO_NMS_IOU) {
            kept.push(d);
        }
    }
    kept
}

/// Which outputs hold the logits and the boxes: the names the spec gives, else the [1,Q,4] output
/// is the boxes and another [1,Q,C] one the logits; the usual names settle shapes left open.
pub fn pick_outputs(outputs: &[(String, Vec<i64>)], spec: &Spec) -> Result<(String, String), String> {
    let named = |n: &str| outputs.iter().find(|(o, _)| o == n).map(|(o, _)| o.clone());
    let last = |s: &Vec<i64>| s.last().copied().unwrap_or(-1);
    let boxes = if !spec.boxes.is_empty() {
        named(&spec.boxes).ok_or_else(|| format!("the model has no output '{}'", spec.boxes))?
    } else if let Some(n) = ["pred_boxes", "boxes", "dets"].into_iter().find_map(named) {
        n
    } else {
        let fours: Vec<&String> = outputs.iter().filter(|(_, s)| s.len() == 3 && last(s) == 4).map(|(o, _)| o).collect();
        match fours.as_slice() {
            [one] => (*one).clone(),
            _ => return Err("cannot tell which output holds the boxes: name it in ui-detector.json (\"boxes\")".into()),
        }
    };
    let logits = if !spec.logits.is_empty() {
        named(&spec.logits).ok_or_else(|| format!("the model has no output '{}'", spec.logits))?
    } else if let Some(n) = ["logits", "labels", "scores"].into_iter().find_map(|n| named(n).filter(|o| *o != boxes)) {
        n
    } else {
        let rest: Vec<&String> = outputs.iter().filter(|(o, s)| *o != boxes && s.len() == 3).map(|(o, _)| o).collect();
        match rest.as_slice() {
            [one] => (*one).clone(),
            _ => return Err("cannot tell which output holds the class scores: name it in ui-detector.json (\"logits\")".into()),
        }
    };
    Ok((logits, boxes))
}

// ---------- the helper's pipe protocol ----------

/// A request: width and height (u32, little-endian), then the frame's BGRA pixels.
pub fn write_frame(w: &mut impl Write, f: &Frame) -> std::io::Result<()> {
    w.write_all(&f.width.to_le_bytes())?;
    w.write_all(&f.height.to_le_bytes())?;
    w.write_all(&f.bgra)?;
    w.flush()
}

/// The next request; None at the end of the stream.
pub fn read_frame(r: &mut impl Read) -> std::io::Result<Option<Frame>> {
    let mut head = [0u8; 8];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let width = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let height = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| width > 0 && height > 0 && n <= MAX_FRAME_BYTES)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("a {width}x{height} frame")))?;
    let mut bgra = vec![0u8; len];
    r.read_exact(&mut bgra)?;
    Ok(Some(Frame { width, height, bgra }))
}

/// 8K by 8K.
const MAX_FRAME_BYTES: usize = 8192 * 8192 * 4;

/// The helper's answer to one request, one JSON line.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    #[serde(default)]
    pub found: Vec<Detection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// "gpu" or "cpu": where the model ran.
    #[serde(default)]
    pub device: String,
    /// Time in the helper (input, model, boxes), without the pipe.
    #[serde(default)]
    pub ms: f64,
}

/// The pixels of region `r` as a frame of their own.
pub fn crop(f: &Frame, r: Region) -> Frame {
    let stride = f.width as usize * 4;
    let mut bgra = Vec::with_capacity(r.w as usize * r.h as usize * 4);
    for y in r.y..r.y + r.h {
        let start = y as usize * stride + r.x as usize * 4;
        bgra.extend_from_slice(&f.bgra[start..start + r.w as usize * 4]);
    }
    Frame { width: r.w, height: r.h, bgra }
}

// ---------- the caller's side ----------

/// The helper stays loaded this long without a request; CUA_DETECT_IDLE (seconds) changes it.
const IDLE: Duration = Duration::from_secs(20);

fn idle() -> Duration {
    std::env::var("CUA_DETECT_IDLE").ok().and_then(|v| v.parse().ok()).map_or(IDLE, Duration::from_secs)
}
/// A helper this close to its own idle exit is replaced rather than asked.
const IDLE_MARGIN: Duration = Duration::from_secs(3);
/// The first request loads the model and compiles its GPU kernels.
const FIRST_REPLY_MAX: Duration = Duration::from_secs(90);
const REPLY_MAX: Duration = Duration::from_secs(30);

pub fn model_path() -> PathBuf {
    crate::config::data_dir().join("models").join("ui-detector.onnx")
}

pub fn model_installed() -> bool {
    let p = crate::config::data_dir_path().join("models").join("ui-detector.onnx");
    let has_file = std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0);
    #[cfg(unix)]
    {
        has_file && ort::runtime_available()
    }
    #[cfg(windows)]
    {
        has_file
    }
}

fn spec_path() -> PathBuf {
    model_path().with_extension("json")
}

pub fn not_installed() -> String {
    format!(
        "the ML icon detector needs a model file (Apache-2.0/MIT UI detector, ONNX, DETR-style) at {}; none is installed. Use boxes, ocr or crop.",
        model_path().display()
    )
}

trait DetectHelper {
    fn usable(&mut self, device: Device) -> bool;
    /// Send a frame and read one JSON reply line.
    /// `Err((message, retryable))`: `retryable` is true when the helper exited or broke the pipe.
    fn ask_raw(&mut self, part: &Frame) -> Result<String, (String, bool)>;
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<String>,
    device: Device,
    last: Instant,
    answered: bool,
}

fn reap_child(child: &mut Child, timeout: Duration) -> bool {
    #[cfg(windows)]
    {
        super::capture::reaped_within(child, timeout)
    }
    #[cfg(unix)]
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        matches!(child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            // Runs under HELPER, which every detect call needs: never wait on a process a GPU driver call holds.
            if !reap_child(&mut self.child, Duration::from_secs(1)) {
                crate::log!("detect helper pid {} still runs 1 s after its kill; left behind", self.child.id());
            }
        }
    }
}

impl DetectHelper for Helper {
    fn usable(&mut self, device: Device) -> bool {
        self.device == device && self.last.elapsed() + IDLE_MARGIN < idle() && matches!(self.child.try_wait(), Ok(None))
    }

    fn ask_raw(&mut self, part: &Frame) -> Result<String, (String, bool)> {
        let wait = if self.answered { REPLY_MAX } else { FIRST_REPLY_MAX };
        if let Err(e) = write_frame(&mut self.stdin, part) {
            return Err((format!("detector helper: {e}"), true));
        }
        match self.replies.recv_timeout(wait) {
            Ok(line) => {
                self.last = Instant::now();
                self.answered = true;
                Ok(line)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(("detector helper exited".into(), true)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err((format!("the detector did not answer in {} s", wait.as_secs()), false)),
        }
    }
}

static HELPER: Mutex<Option<Helper>> = Mutex::new(None);

fn spawn(device: Device) -> Result<Helper, String> {
    let dev_arg = if device == Device::Gpu { "gpu" } else { "cpu" };
    #[cfg(windows)]
    let (exe, mut cmd) = {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("cua-mcp.exe");
        let mut c = Command::new(&exe);
        c.args(["onnx-detect", dev_arg]).creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        (exe, c)
    };
    #[cfg(unix)]
    let (exe, mut cmd) = {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut c = Command::new(&exe);
        c.args(["onnx-detect", dev_arg]);
        unsafe {
            c.pre_exec(|| {
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 5);
                Ok(())
            });
        }
        (exe, c)
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("detector helper {}: {e}", exe.display()))?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = reap_child(&mut child, Duration::from_secs(1));
        return Err("detector helper: no pipes".into());
    };
    let (tx, replies) = channel();
    // Construct Helper before spawning the reader thread so a thread-spawn failure kills/reaps `child` via Drop.
    let helper = Helper { child, stdin, replies, device, last: Instant::now(), answered: false };
    std::thread::Builder::new()
        .name("detector-replies".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(helper)
}

fn detect_with_retry<H: DetectHelper>(
    slot: &mut Option<H>,
    mut spawn_fn: impl FnMut(Device) -> Result<H, String>,
    device: Device,
    part: &Frame,
    r: Region,
) -> Result<Reply, String> {
    for attempt in 0..2 {
        let reused = slot.as_mut().is_some_and(|h| h.usable(device));
        let mut helper = match slot.take() {
            Some(h) if reused => h,
            old => {
                drop(old);
                spawn_fn(device)?
            }
        };
        match helper.ask_raw(part) {
            Ok(line) => {
                let mut reply: Reply = match serde_json::from_str(&line) {
                    Ok(rep) => rep,
                    Err(e) => {
                        drop(helper);
                        return Err(format!("detector helper: {e}"));
                    }
                };
                if let Some(e) = reply.error.take() {
                    drop(helper);
                    return Err(e);
                }
                for d in &mut reply.found {
                    d.x += r.x as f32;
                    d.y += r.y as f32;
                }
                *slot = Some(helper);
                return Ok(reply);
            }
            Err((e, retryable)) => {
                drop(helper);
                if reused && retryable && attempt == 0 {
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err("detector helper exited".into())
}

#[cfg(windows)]
fn game_running(games: &[String]) -> bool {
    !games.is_empty() && crate::win::running_processes().iter().any(|(_, n)| games.iter().any(|g| g.eq_ignore_ascii_case(n)))
}

#[cfg(windows)]
fn quns() -> i32 {
    unsafe { windows::Win32::UI::Shell::SHQueryUserNotificationState() }.map_or(5, |q| q.0)
}

/// Where the detector runs now (respects `device` in `ui-detector.json`).
pub fn device_now(games: &[String]) -> Device {
    if load_spec().is_ok_and(|s| s.device.eq_ignore_ascii_case("cpu")) {
        return Device::Cpu;
    }
    #[cfg(windows)]
    {
        pick_device(game_running(games), quns())
    }
    #[cfg(unix)]
    {
        let _ = games;
        Device::Cpu
    }
}

/// UI elements in region `r` of the frame, in frame pixels. `games`: processes that keep the
/// detector off the GPU while they run.
pub fn detect(f: &Frame, r: Region, games: &[String]) -> Result<Reply, String> {
    if !model_path().exists() {
        return Err(not_installed());
    }
    let device = device_now(games);
    let part = crop(f, r);
    let mut g = HELPER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    detect_with_retry(&mut *g, spawn, device, &part, r)
}

// ---------- the helper ----------

enum LoadedNet {
    Ort(Box<ort::Net>),
    #[cfg(windows)]
    WinMl(Box<winml::Net>),
}

impl LoadedNet {
    fn load(path: &std::path::Path, spec: Spec, device: Device) -> Result<Self, String> {
        #[cfg(windows)]
        {
            // Prefer modern native onnxruntime.dll on CPU (fast AVX2/VNNI INT8, 0 B VRAM);
            // fall back cleanly to Windows ML when onnxruntime.dll is not installed or GPU is requested.
            if device == Device::Cpu && ort::runtime_available() {
                match ort::Net::load(path, spec.clone(), Device::Cpu) {
                    Ok(n) => return Ok(Self::Ort(Box::new(n))),
                    Err(e) => crate::log!("detector: native onnxruntime.dll failed ({e}); falling back to Windows ML"),
                }
            }
            winml::Net::load(path, spec, device).map(|n| Self::WinMl(Box::new(n)))
        }
        #[cfg(unix)]
        {
            ort::Net::load(path, spec, device).map(|n| Self::Ort(Box::new(n)))
        }
    }

    fn device(&self) -> &'static str {
        match self {
            Self::Ort(n) => n.device(),
            #[cfg(windows)]
            Self::WinMl(n) => n.device(),
        }
    }

    fn detect(&self, f: &Frame) -> Result<Vec<Detection>, String> {
        match self {
            Self::Ort(n) => n.detect(f),
            #[cfg(windows)]
            Self::WinMl(n) => n.detect(f),
        }
    }
}

fn run_detect_frame(net: &mut Option<LoadedNet>, active_device: &mut Device, frame: &Frame) -> Reply {
    let loaded = match net {
        Some(n) => n,
        None => match load_spec().and_then(|spec| LoadedNet::load(&model_path(), spec, *active_device)) {
            Ok(n) => net.insert(n),
            Err(e) => return Reply { error: Some(e), ..Reply::default() },
        },
    };
    let t0 = Instant::now();
    match loaded.detect(frame) {
        Ok(found) => Reply { found, error: None, device: loaded.device().into(), ms: t0.elapsed().as_secs_f64() * 1000.0 },
        Err(e) => {
            let was_gpu = loaded.device() == "gpu";
            *net = None;
            if !was_gpu {
                return Reply { error: Some(e), ..Reply::default() };
            }
            crate::log!("detector: GPU inference failed ({e}); retrying on CPU");
            *active_device = Device::Cpu;
            let cpu = match load_spec().and_then(|spec| LoadedNet::load(&model_path(), spec, Device::Cpu)) {
                Ok(n) => net.insert(n),
                Err(cpu_err) => return Reply { error: Some(format!("{e}; CPU fallback failed: {cpu_err}")), ..Reply::default() },
            };
            let t1 = Instant::now();
            match cpu.detect(frame) {
                Ok(found) => Reply { found, error: None, device: cpu.device().into(), ms: t1.elapsed().as_secs_f64() * 1000.0 },
                Err(cpu_err) => {
                    *net = None;
                    Reply { error: Some(cpu_err), ..Reply::default() }
                }
            }
        }
    }
}

/// `onnx-detect gpu|cpu`: loads the model on the first frame, then answers each frame on stdin
/// with one JSON line on stdout; exits at the end of stdin or after IDLE without a frame.
pub fn serve(args: &[String]) -> i32 {
    let mut active_device = if args.iter().any(|a| a == "cpu") { Device::Cpu } else { Device::Gpu };
    let (tx, frames) = channel::<Frame>();
    let reader = std::thread::Builder::new().name("detector-requests".into()).spawn(move || {
        let mut stdin = std::io::stdin().lock();
        while let Ok(Some(f)) = read_frame(&mut stdin) {
            if tx.send(f).is_err() {
                break;
            }
        }
    });
    if reader.is_err() {
        return 1;
    }
    let mut net: Option<LoadedNet> = None;
    let mut out = std::io::stdout().lock();
    while let Ok(frame) = frames.recv_timeout(idle()) {
        let reply = run_detect_frame(&mut net, &mut active_device, &frame);
        let line = serde_json::to_string(&reply).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"));
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            break;
        }
    }
    0
}

fn load_spec() -> Result<Spec, String> {
    match std::fs::read_to_string(spec_path()) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{}: {e}", spec_path().display())),
        Err(_) => Ok(Spec::default()),
    }
}

#[path = "detect_ort.rs"]
pub(crate) mod ort;

#[cfg(windows)]
mod winml {
    use windows::AI::MachineLearning::{
        ILearningModelFeatureDescriptor, LearningModel, LearningModelBinding, LearningModelDevice, LearningModelDeviceKind,
        LearningModelFeatureKind, LearningModelSession, LearningModelSessionOptions, TensorFeatureDescriptor, TensorFloat,
        TensorFloat16Bit, TensorKind,
    };
    use windows::core::{HRESULT, HSTRING, IInspectable, IUnknown, IUnknown_Vtbl, Interface};

    use std::path::Path;

    use super::{
        Detection, Device, Region, Spec, decode, decode_yolo, merge_tile_detections, model_input_with_stride, pick_outputs, preprocess,
        preprocess_letterbox, tile_regions,
    };
    use crate::engine::Frame;

    /// Sets the CPU threads of a session (windows.ai.machinelearning.native.h).
    #[windows::core::interface("c71e953f-37b4-4564-8658-d8396866db0d")]
    unsafe trait ILearningModelSessionOptionsNative: IUnknown {
        fn set_intra_op_num_threads_override(&self, threads: u32) -> HRESULT;
    }

    /// CPU threads the model may use: the PC-load rule allows two per process.
    const THREADS: u32 = 2;

    enum Head {
        Detr { logits: HSTRING, boxes: HSTRING },
        Yolo { output: HSTRING },
    }

    pub struct Net {
        session: LearningModelSession,
        input: HSTRING,
        half: bool,
        /// The input size: fixed, or the most a model open in height and width is fed.
        width: u32,
        height: u32,
        dynamic_hw: bool,
        head: Head,
        spec: Spec,
        gpu: bool,
    }

    fn shape(d: &ILearningModelFeatureDescriptor) -> windows::core::Result<(Vec<i64>, bool)> {
        if d.Kind()? != LearningModelFeatureKind::Tensor {
            return Ok((Vec::new(), false));
        }
        let t: TensorFeatureDescriptor = d.cast()?;
        let dims = t.Shape()?;
        let mut v = Vec::with_capacity(dims.Size()? as usize);
        for i in 0..dims.Size()? {
            v.push(dims.GetAt(i)?);
        }
        Ok((v, t.TensorKind()? == TensorKind::Float16))
    }

    impl Net {
        pub fn load(path: &Path, spec: Spec, device: Device) -> Result<Net, String> {
            crate::desktop::ensure_mta();
            let model = LearningModel::LoadFromFilePath(&HSTRING::from(path.as_os_str())).map_err(|e| format!("{}: {e}", path.display()))?;
            let inputs = model.InputFeatures().map_err(|e| e.to_string())?;
            let mut input = None;
            for i in 0..inputs.Size().map_err(|e| e.to_string())? {
                let d = inputs.GetAt(i).map_err(|e| e.to_string())?;
                let name = d.Name().map_err(|e| e.to_string())?.to_string();
                if spec.input.is_empty() || spec.input == name {
                    let (dims, half) = shape(&d).map_err(|e| e.to_string())?;
                    input = Some((name, dims, half));
                    break;
                }
            }
            let (input, dims, half) = input.ok_or("the model has no image input")?;
            let side = |i: usize, fallback: u32| dims.get(i).copied().filter(|v| *v > 0).map_or(fallback, |v| v as u32);
            let (height, width) = (side(2, spec.size[1]), side(3, spec.size[0]));
            let dynamic_hw = dims.len() == 4 && dims[2] <= 0 && dims[3] <= 0;
            let outs = model.OutputFeatures().map_err(|e| e.to_string())?;
            let mut outputs = Vec::new();
            for i in 0..outs.Size().map_err(|e| e.to_string())? {
                let d = outs.GetAt(i).map_err(|e| e.to_string())?;
                outputs.push((d.Name().map_err(|e| e.to_string())?.to_string(), shape(&d).map_err(|e| e.to_string())?.0));
            }
            let head = if spec.format.eq_ignore_ascii_case("yolo")
                || (spec.format.eq_ignore_ascii_case("auto") && outputs.len() == 1 && outputs[0].1.len() == 3)
            {
                let out_name = if !spec.boxes.is_empty() {
                    spec.boxes.clone()
                } else {
                    outputs.first().ok_or("the model has no outputs")?.0.clone()
                };
                Head::Yolo { output: HSTRING::from(out_name.as_str()) }
            } else {
                let (logits, boxes) = pick_outputs(&outputs, &spec)?;
                Head::Detr { logits: HSTRING::from(logits.as_str()), boxes: HSTRING::from(boxes.as_str()) }
            };
            let options = LearningModelSessionOptions::new().map_err(|e| e.to_string())?;
            if let Ok(native) = options.cast::<ILearningModelSessionOptionsNative>() {
                let _ = unsafe { native.set_intra_op_num_threads_override(THREADS) };
            }
            let on = |kind| -> windows::core::Result<LearningModelSession> {
                let dev = LearningModelDevice::Create(kind)?;
                LearningModelSession::CreateFromModelOnDeviceWithSessionOptions(&model, &dev, &options)
            };
            let (session, gpu) = match device {
                Device::Gpu => match on(LearningModelDeviceKind::DirectXHighPerformance) {
                    Ok(s) => (s, true),
                    Err(e) => {
                        crate::log!("detector: no GPU session ({e}); running on the CPU");
                        (on(LearningModelDeviceKind::Cpu).map_err(|e| e.to_string())?, false)
                    }
                },
                Device::Cpu => (on(LearningModelDeviceKind::Cpu).map_err(|e| e.to_string())?, false),
            };
            Ok(Net { session, input: HSTRING::from(input.as_str()), half, width, height, dynamic_hw, head, spec, gpu })
        }

        pub fn device(&self) -> &'static str {
            if self.gpu { "gpu" } else { "cpu" }
        }

        pub fn detect(&self, f: &Frame) -> Result<Vec<Detection>, String> {
            let tiles = tile_regions(f.width, f.height, [self.width, self.height], self.dynamic_hw, self.spec.letterbox);
            if tiles.len() == 1 {
                return self.detect_region(f, tiles[0]);
            }
            let mut merged = Vec::new();
            for tile in tiles {
                merged.extend(self.detect_region(f, tile)?);
            }
            Ok(merge_tile_detections(merged, 400))
        }

        fn detect_region(&self, f: &Frame, r: Region) -> Result<Vec<Detection>, String> {
            let stride = self.spec.max_stride();
            let (w, h) = model_input_with_stride(r.w, r.h, [self.width, self.height], self.dynamic_hw, self.spec.letterbox, stride);
            let (data, lb) = if self.spec.letterbox {
                let (d, l) = preprocess_letterbox(f, r, w, h, self.spec.mean, self.spec.std);
                (d, Some(l))
            } else {
                (preprocess(f, r, w, h, self.spec.mean, self.spec.std), None)
            };
            let shape = [1, 3, i64::from(h), i64::from(w)];
            match &self.head {
                Head::Detr { logits, boxes } => {
                    let (l, b) = self.run_detr(&data, shape, logits, boxes).map_err(|e| format!("the detector failed: {e}"))?;
                    Ok(decode(&l, &b, r, &self.spec))
                }
                Head::Yolo { output } => {
                    // The output's anchors follow the input size; its shape comes back with it.
                    let (vals, dims) = self.run_yolo(&data, shape, output).map_err(|e| format!("the detector failed: {e}"))?;
                    Ok(decode_yolo(&vals, &dims, r, w, h, lb, &self.spec))
                }
            }
        }

        fn eval_result(&self, data: &[f32], shape: [i64; 4]) -> windows::core::Result<windows::AI::MachineLearning::LearningModelEvaluationResult> {
            let tensor: IInspectable = if self.half {
                TensorFloat16Bit::CreateFromShapeArrayAndDataArray(&shape, data)?.cast()?
            } else {
                TensorFloat::CreateFromShapeArrayAndDataArray(&shape, data)?.cast()?
            };
            let binding = LearningModelBinding::CreateFromSession(&self.session)?;
            binding.Bind(&self.input, &tensor)?;
            self.session.Evaluate(&binding, &HSTRING::new())
        }

        fn read_tensor(
            result: &windows::AI::MachineLearning::LearningModelEvaluationResult,
            name: &HSTRING,
        ) -> windows::core::Result<(Vec<f32>, Vec<i64>)> {
            let v = result.Outputs()?.Lookup(name)?;
            let (view, shape_view) = match v.cast::<TensorFloat>() {
                Ok(t) => (t.GetAsVectorView()?, t.Shape()?),
                Err(_) => {
                    let t = v.cast::<TensorFloat16Bit>()?;
                    (t.GetAsVectorView()?, t.Shape()?)
                }
            };
            let mut dims = Vec::with_capacity(shape_view.Size()? as usize);
            for i in 0..shape_view.Size()? {
                dims.push(shape_view.GetAt(i)?);
            }
            let mut buf = vec![0f32; view.Size()? as usize];
            let got = view.GetMany(0, &mut buf)?;
            buf.truncate(got as usize);
            Ok((buf, dims))
        }

        fn run_detr(&self, data: &[f32], shape: [i64; 4], logits: &HSTRING, boxes: &HSTRING) -> windows::core::Result<(Vec<f32>, Vec<f32>)> {
            let res = self.eval_result(data, shape)?;
            Ok((Self::read_tensor(&res, logits)?.0, Self::read_tensor(&res, boxes)?.0))
        }

        fn run_yolo(&self, data: &[f32], shape: [i64; 4], output: &HSTRING) -> windows::core::Result<(Vec<f32>, Vec<i64>)> {
            let res = self.eval_result(data, shape)?;
            Self::read_tensor(&res, output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, px: impl Fn(u32, u32) -> [u8; 4]) -> Frame {
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                bgra.extend_from_slice(&px(x, y));
            }
        }
        Frame { width: w, height: h, bgra }
    }

    const PLAIN: ([f32; 3], [f32; 3]) = ([0.0; 3], [1.0; 3]);

    #[test]
    fn the_input_is_rgb_planes_scaled_to_one() {
        // Blue 51, green 102, red 255 everywhere.
        let f = frame(4, 2, |_, _| [51, 102, 255, 255]);
        let t = preprocess(&f, Region { x: 0, y: 0, w: 4, h: 2 }, 2, 2, PLAIN.0, PLAIN.1);
        assert_eq!(t.len(), 12);
        assert!(t[..4].iter().all(|v| (v - 1.0).abs() < 1e-6), "red plane first: {t:?}");
        assert!(t[4..8].iter().all(|v| (v - 0.4).abs() < 1e-6), "then green: {t:?}");
        assert!(t[8..].iter().all(|v| (v - 0.2).abs() < 1e-6), "then blue: {t:?}");
        let n = preprocess(&f, Region { x: 0, y: 0, w: 4, h: 2 }, 2, 2, [0.5, 0.5, 0.5], [0.25, 0.25, 0.25]);
        assert!((n[0] - 2.0).abs() < 1e-6 && (n[11] - (-1.2)).abs() < 1e-6, "normalized: {n:?}");
    }

    #[test]
    fn the_input_is_the_region_stretched() {
        // Left half black, right half white; the region is the white half only.
        let f = frame(8, 4, |x, _| if x < 4 { [0, 0, 0, 255] } else { [255, 255, 255, 255] });
        let t = preprocess(&f, Region { x: 4, y: 0, w: 4, h: 4 }, 8, 8, PLAIN.0, PLAIN.1);
        assert!(t.iter().all(|v| (v - 1.0).abs() < 1e-6), "only white: {:?}", &t[..8]);
        // The whole frame: the left of the input dark, the right light.
        let t = preprocess(&f, Region { x: 0, y: 0, w: 8, h: 4 }, 4, 4, PLAIN.0, PLAIN.1);
        assert!(t[0] < 0.01 && t[3] > 0.99, "row 0: {:?}", &t[..4]);
    }

    fn spec(threshold: f32) -> Spec {
        Spec { threshold, ..Spec::default() }
    }

    #[test]
    fn queries_become_boxes_in_frame_pixels_best_first() {
        let r = Region { x: 100, y: 50, w: 200, h: 100 };
        // Two queries, two classes each: query 0 weak in its first class, query 1 strong in its second.
        let logits = [-2.0, -3.0, -4.0, 2.0];
        let boxes = [0.5, 0.5, 0.2, 0.2, 0.25, 0.5, 0.1, 0.4];
        let d = decode(&logits, &boxes, r, &spec(0.1));
        assert_eq!(d.len(), 2);
        let best = &d[0];
        assert!((best.score - sigmoid(2.0)).abs() < 1e-6);
        assert_eq!((best.class_id, d[1].class_id), (1, 0), "each query keeps its best class: {d:?}");
        assert!((best.x - 140.0).abs() < 1e-3 && (best.y - 80.0).abs() < 1e-3, "{best:?}");
        assert!((best.w - 20.0).abs() < 1e-3 && (best.h - 40.0).abs() < 1e-3, "{best:?}");
        assert_eq!(decode(&logits, &boxes, r, &spec(0.5)).len(), 1, "the weak query is below 0.5");
    }

    #[test]
    fn a_box_found_twice_is_kept_once_and_boxes_stay_inside() {
        let r = Region { x: 0, y: 0, w: 100, h: 100 };
        let logits = [3.0, 2.0, 1.0];
        let boxes = [0.5, 0.5, 0.2, 0.2, 0.505, 0.5, 0.2, 0.2, 0.98, 0.5, 0.2, 0.2];
        let d = decode(&logits, &boxes, r, &spec(0.3));
        assert_eq!(d.len(), 2, "{d:?}");
        assert!((d[0].score - sigmoid(3.0)).abs() < 1e-6, "the better of the twins stays");
        let edge = &d[1];
        assert!((edge.x + edge.w - 100.0).abs() < 1e-3, "clipped at the region's edge: {edge:?}");
    }

    #[test]
    fn softmax_scores_leave_out_the_nothing_class() {
        let r = Region { x: 0, y: 0, w: 10, h: 10 };
        let boxes = [0.5, 0.5, 0.5, 0.5];
        let s = Spec { score: "softmax".into(), ..spec(0.5) };
        assert!(decode(&[0.0, 0.0, 5.0], &boxes, r, &s).is_empty(), "mostly nothing");
        assert_eq!(decode(&[5.0, 0.0, 0.0], &boxes, r, &s).len(), 1);
        let second = decode(&[0.0, 5.0, 4.0], &boxes, r, &s);
        assert_eq!(second.iter().map(|d| d.class_id).collect::<Vec<_>>(), vec![1], "{second:?}");
    }

    #[test]
    fn outputs_are_told_apart_by_name_or_shape() {
        let out = |v: &[(&str, &[i64])]| v.iter().map(|(n, s)| (n.to_string(), s.to_vec())).collect::<Vec<_>>();
        let hf = out(&[("logits", &[1, 300, 2]), ("pred_boxes", &[1, 300, 4])]);
        assert_eq!(pick_outputs(&hf, &Spec::default()).unwrap(), ("logits".into(), "pred_boxes".into()));
        let rf = out(&[("dets", &[1, 300, 4]), ("labels", &[1, 300, 91])]);
        assert_eq!(pick_outputs(&rf, &Spec::default()).unwrap(), ("labels".into(), "dets".into()));
        let odd = out(&[("a", &[1, 100, 4]), ("b", &[1, 100, 7])]);
        assert_eq!(pick_outputs(&odd, &Spec::default()).unwrap(), ("b".into(), "a".into()));
        let unclear = out(&[("a", &[1, 100, 4]), ("b", &[1, 100, 4])]);
        assert!(pick_outputs(&unclear, &Spec::default()).is_err());
        let named = Spec { logits: "b".into(), boxes: "a".into(), ..Spec::default() };
        assert_eq!(pick_outputs(&unclear, &named).unwrap(), ("b".into(), "a".into()));
        assert!(pick_outputs(&hf, &Spec { boxes: "nope".into(), ..Spec::default() }).is_err());
    }

    #[test]
    fn games_and_full_screen_apps_keep_the_detector_off_the_gpu() {
        assert_eq!(pick_device(false, 5), Device::Gpu);
        assert_eq!(pick_device(true, 5), Device::Cpu);
        for q in 2..=4 {
            assert_eq!(pick_device(false, q), Device::Cpu, "QUNS {q}");
        }
        assert_eq!(pick_device(false, 1), Device::Gpu, "a locked screen is no game");
    }

    #[test]
    fn frames_cross_the_pipe_whole_and_a_closed_pipe_ends_the_stream() {
        let f = frame(3, 2, |x, y| [x as u8, y as u8, 7, 255]);
        let mut buf = Vec::new();
        write_frame(&mut buf, &f).unwrap();
        write_frame(&mut buf, &f).unwrap();
        let mut r = std::io::Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap(), Some(f.clone()));
        assert_eq!(read_frame(&mut r).unwrap(), Some(f));
        assert_eq!(read_frame(&mut r).unwrap(), None);
        let bogus = [0u8, 0, 0, 0, 1, 0, 0, 0];
        assert!(read_frame(&mut std::io::Cursor::new(bogus)).is_err(), "a 0-wide frame");
        let overflow = [0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert!(read_frame(&mut std::io::Cursor::new(overflow)).is_err(), "overflow dimensions");
    }

    #[test]
    fn detect_helper_retries_idle_exit_and_discards_on_bad_json_or_error() {
        struct FakeHelper {
            fit: bool,
            out: std::collections::VecDeque<Result<String, (String, bool)>>,
        }
        impl DetectHelper for FakeHelper {
            fn usable(&mut self, _device: Device) -> bool {
                self.fit
            }
            fn ask_raw(&mut self, _part: &Frame) -> Result<String, (String, bool)> {
                self.out.pop_front().unwrap_or_else(|| Err(("detector helper exited".into(), true)))
            }
        }
        let part = frame(2, 2, |_, _| [0, 0, 0, 255]);
        let r = Region { x: 10, y: 20, w: 2, h: 2 };
        let ok_line = serde_json::to_string(&Reply {
            found: vec![Detection { x: 1.0, y: 2.0, w: 3.0, h: 4.0, score: 0.9, class_id: 0, label: None }],
            error: None,
            device: "cpu".into(),
            ms: 1.0,
        })
        .unwrap();

        // Reused helper exited on idle boundary -> retried once on a fresh helper and kept.
        let mut slot = Some(FakeHelper { fit: true, out: vec![Err(("detector helper exited".into(), true))].into() });
        let mut spawned = 0;
        let rep = detect_with_retry(
            &mut slot,
            |_| {
                spawned += 1;
                Ok(FakeHelper { fit: true, out: vec![Ok(ok_line.clone())].into() })
            },
            Device::Cpu,
            &part,
            r,
        )
        .unwrap();
        assert_eq!(spawned, 1);
        assert!(slot.is_some());
        assert_eq!((rep.found[0].x, rep.found[0].y), (11.0, 22.0));

        // Corrupt JSON discards helper so next call cannot get an off-by-one reply.
        let mut slot = Some(FakeHelper { fit: true, out: vec![Ok("{not-json".into())].into() });
        assert!(detect_with_retry(&mut slot, |_| unreachable!(), Device::Cpu, &part, r).is_err());
        assert!(slot.is_none());

        // Helper error reply discards helper and returns the error.
        let err_line = serde_json::to_string(&Reply { error: Some("directml failed".into()), ..Reply::default() }).unwrap();
        let mut slot = Some(FakeHelper { fit: true, out: vec![Ok(err_line)].into() });
        assert_eq!(detect_with_retry(&mut slot, |_| unreachable!(), Device::Cpu, &part, r).unwrap_err(), "directml failed");
        assert!(slot.is_none());
    }

    #[test]
    fn a_crop_is_the_regions_pixels() {
        let f = frame(4, 3, |x, y| [x as u8, y as u8, 0, 255]);
        let c = crop(&f, Region { x: 1, y: 1, w: 2, h: 2 });
        assert_eq!((c.width, c.height), (2, 2));
        assert_eq!(&c.bgra[..4], &[1, 1, 0, 255]);
        assert_eq!(&c.bgra[12..], &[2, 2, 0, 255]);
    }

    /// tests/fixtures/make_tiny_detr.py: query 0 at cx 0.25 scores sigmoid(10 * mean red - 5),
    /// query 1 at cx 0.75 stays weak.
    fn tiny(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name)
    }

    #[cfg(windows)]
    #[test]
    fn windows_runs_a_detr_style_model_on_the_frame() {
        let spec = Spec { mean: [0.0; 3], std: [1.0; 3], threshold: 0.5, ..Spec::default() };
        for model in ["tiny-detr.onnx", "tiny-detr-fp16.onnx"] {
            for device in [Device::Cpu, Device::Gpu] {
                let net = winml::Net::load(&tiny(model), spec.clone(), device).unwrap();
                let at = format!("{model} on the {}", net.device());
                let red = frame(64, 32, |_, _| [0, 0, 255, 255]);
                let found = net.detect(&red).unwrap();
                assert_eq!(found.len(), 1, "{at}: {found:?}");
                let d = &found[0];
                assert!((d.score - sigmoid(5.0)).abs() < 2e-3 && d.class_id == 1, "{at}: {d:?}");
                assert!((d.x - 12.8).abs() < 0.05 && (d.y - 12.8).abs() < 0.05, "{at}: {d:?}");
                assert!((d.w - 6.4).abs() < 0.05 && (d.h - 6.4).abs() < 0.05, "{at}: {d:?}");
                let black = frame(64, 32, |_, _| [0, 0, 0, 255]);
                assert!(net.detect(&black).unwrap().is_empty(), "{at}: the score follows the picture");
            }
        }
    }

    #[test]
    fn native_ort_runs_detr_models_when_runtime_installed() {
        if !ort::runtime_available() {
            return;
        }
        let spec = Spec { mean: [0.0; 3], std: [1.0; 3], threshold: 0.5, ..Spec::default() };
        for model in ["tiny-detr.onnx", "tiny-detr-fp16.onnx"] {
            let net = ort::Net::load(&tiny(model), spec.clone(), Device::Cpu).unwrap();
            let red = frame(64, 32, |_, _| [0, 0, 255, 255]);
            let found = net.detect(&red).unwrap();
            assert_eq!(found.len(), 1, "{model}: {found:?}");
            let d = &found[0];
            assert!((d.score - sigmoid(5.0)).abs() < 2e-3 && d.class_id == 1, "{model}: {d:?}");
            assert!((d.x - 12.8).abs() < 0.05 && (d.y - 12.8).abs() < 0.05, "{model}: {d:?}");
            assert!((d.w - 6.4).abs() < 0.05 && (d.h - 6.4).abs() < 0.05, "{model}: {d:?}");
            let black = frame(64, 32, |_, _| [0, 0, 0, 255]);
            assert!(net.detect(&black).unwrap().is_empty(), "{model}: score follows pixels");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_ml_stays_loaded_when_the_thread_that_used_it_leaves_the_mta() {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        let spec = Spec { mean: [0.0; 3], std: [1.0; 3], threshold: 0.5, ..Spec::default() };
        // The last thread to leave the process's MTA makes COM unload the DLLs loaded there.
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let net = winml::Net::load(&tiny("tiny-detr.onnx"), spec, Device::Cpu).unwrap();
            net.detect(&frame(64, 32, |_, _| [0, 0, 255, 255])).unwrap();
            drop(net);
            CoUninitialize();
        })
        .join()
        .unwrap();
        let loaded = unsafe { GetModuleHandleW(windows::core::w!("Windows.AI.MachineLearning.dll")) }.is_ok();
        assert!(loaded, "its worker threads outlive its objects, so the MTA must outlive the threads that leave it");
    }

    #[test]
    fn a_spec_file_overrides_only_what_it_names() {
        let s: Spec = serde_json::from_str(r#"{"threshold": 0.5, "size": [576, 576]}"#).unwrap();
        assert_eq!(s.threshold, 0.5);
        assert_eq!(s.size, [576, 576]);
        assert_eq!(s.score, "sigmoid");
        assert_eq!(s.mean, Spec::default().mean);
    }

    #[test]
    fn yolo_decode_and_letterbox_map_boxes_with_nms_and_labels() {
        let f = frame(200, 100, |_, _| [10, 20, 30, 255]);
        let r = Region { x: 0, y: 0, w: 200, h: 100 };
        let (buf, lb) = preprocess_letterbox(&f, r, 100, 100, [0.0; 3], [1.0; 3]);
        assert_eq!(buf.len(), 3 * 100 * 100);
        assert!((lb.scale - 0.5).abs() < 1e-5 && (lb.pad_x - 0.0).abs() < 1e-5 && (lb.pad_y - 25.0).abs() < 1e-5);
        // Channel-first [1, 5, 3]: two overlapping icons near center + one weak candidate.
        let data = [
            50.0, 51.0, 10.0, // cx
            50.0, 50.0, 50.0, // cy
            20.0, 20.0, 10.0, // w
            10.0, 10.0, 10.0, // h
            0.90, 0.70, 0.10, // score
        ];
        let spec = Spec { score: "prob".into(), threshold: 0.3, labels: vec!["icon".into()], ..Spec::default() };
        let got = decode_yolo(&data, &[1, 5, 3], r, 100, 100, Some(lb), &spec);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].label.as_deref(), Some("icon"));
        assert!((got[0].x - 80.0).abs() < 1.0 && (got[0].y - 40.0).abs() < 1.0, "{:?}", got[0]);
        assert!((got[0].w - 40.0).abs() < 1.0 && (got[0].h - 20.0).abs() < 1.0, "{:?}", got[0]);
    }

    #[test]
    fn a_rectangular_canvas_keeps_the_aspect_on_the_stride_and_never_upscales() {
        assert_eq!(rect_letterbox_dims(1920, 1080, 1280, 1280, 32), (1280, 736));
        assert_eq!(rect_letterbox_dims(1080, 1920, 1280, 1280, 32), (736, 1280));
        assert_eq!(rect_letterbox_dims(2560, 1440, 1280, 1280, 32), (1280, 736));
        assert_eq!(rect_letterbox_dims(400, 300, 1280, 1280, 32), (416, 320), "a small region is not blown up");
        assert_eq!(rect_letterbox_dims(640, 480, 1280, 1280, 32), (640, 480), "exact multiples stay");
        assert_eq!(rect_letterbox_dims(1280, 1280, 1280, 1280, 32), (1280, 1280));
        assert_eq!(rect_letterbox_dims(10_000, 10, 1280, 1280, 32), (1280, 32), "a thin strip");
        assert_eq!(rect_letterbox_dims(10, 10_000, 1280, 1280, 32), (32, 1280));
        assert_eq!(rect_letterbox_dims(1, 1, 1280, 1280, 32), (32, 32));
        assert_eq!(rect_letterbox_dims(0, 0, 1280, 1280, 32), (32, 32), "an empty region");
        assert_eq!(rect_letterbox_dims(1920, 1080, 1000, 1000, 32), (992, 576), "a limit off the stride: the stride below it");
        assert_eq!(rect_letterbox_dims(100, 100, 20, 20, 32), (32, 32), "never under one stride");
        assert_eq!(rect_letterbox_dims(1920, 1080, 1280, 1280, 0), (1280, 720), "no stride");
    }

    #[test]
    fn only_a_letterboxed_model_open_in_height_and_width_gets_a_canvas_shaped_like_the_frame() {
        assert_eq!(model_input(1920, 1080, [1280, 1280], true, true), (1280, 736));
        assert_eq!(model_input(1920, 1080, [1280, 1280], false, true), (1280, 1280), "a fixed input is fed as it is");
        assert_eq!(model_input(1920, 1080, [1280, 1280], true, false), (1280, 1280), "stretched, not letterboxed");
        assert_eq!(model_input(400, 300, [640, 480], true, true), (416, 320));
    }

    #[test]
    fn a_rectangular_letterbox_maps_yolo_boxes_back_to_the_frame() {
        let f = frame(960, 540, |_, _| [10, 20, 30, 255]);
        let r = Region { x: 0, y: 0, w: 960, h: 540 };
        let (tw, th) = rect_letterbox_dims(960, 540, 640, 640, 32);
        assert_eq!((tw, th), (640, 384));
        let (buf, lb) = preprocess_letterbox(&f, r, tw, th, [0.0; 3], [1.0; 3]);
        assert_eq!(buf.len(), 3 * 640 * 384);
        // Two thirds of the frame fill 640x360; 12 gray rows above and below.
        assert!((lb.scale - 2.0 / 3.0).abs() < 1e-5 && lb.pad_x == 0.0 && lb.pad_y == 12.0, "{lb:?}");
        let (gray, red) = (114.0 / 255.0, 30.0 / 255.0);
        for (row, want) in [(11, gray), (12, red), (371, red), (372, gray)] {
            assert!((buf[row * 640] - want).abs() < 1e-6, "row {row}: {}", buf[row * 640]);
        }
        // Channel-first [1, 5, 2]: one box in input pixels, one normalized to the canvas.
        let data = [
            320.0, 0.25, // cx
            192.0, 0.5, // cy
            64.0, 0.1, // w
            32.0, 32.0 / 384.0, // h
            0.9, 0.8, // score
        ];
        let spec = Spec { score: "prob".into(), threshold: 0.3, ..Spec::default() };
        let got = decode_yolo(&data, &[1, 5, 2], r, tw, th, Some(lb), &spec);
        assert_eq!(got.len(), 2, "{got:?}");
        let at = |d: &Detection| [d.x, d.y, d.w, d.h].map(|v| v.round());
        assert_eq!(at(&got[0]), [432.0, 246.0, 96.0, 48.0], "{:?}", got[0]);
        assert_eq!(at(&got[1]), [192.0, 246.0, 96.0, 48.0], "{:?}", got[1]);
    }

    #[test]
    fn tiling_covers_large_4k_frames_with_overlap_and_skips_normal_windows() {
        // Normal window and 1280x900 browser tab stay single-pass.
        assert_eq!(tile_regions(604, 281, [640, 640], true, true).len(), 1);
        assert_eq!(tile_regions(1280, 900, [640, 640], true, true).len(), 1);
        // Fixed-shape models never tile.
        assert_eq!(tile_regions(3840, 2160, [1280, 1280], false, true).len(), 1);
        // 4K 3840x2160 dynamic letterbox model splits into 3x2 overlapping tiles capped at 6.
        let t4k = tile_regions(3840, 2160, [640, 640], true, true);
        assert_eq!(t4k.len(), 6);
        assert_eq!((t4k[0].x, t4k[0].y), (0, 0));
        let last = t4k.last().unwrap();
        assert_eq!((last.x + last.w, last.y + last.h), (3840, 2160));
        // Adjacent tiles overlap horizontally so border icons are never cut in half.
        assert!(t4k[0].x + t4k[0].w > t4k[1].x);
        // Cross-tile NMS merges duplicate boxes on the overlap seam, keeping highest score.
        let d1 = Detection { x: 1270.0, y: 100.0, w: 32.0, h: 32.0, score: 0.90, class_id: 0, label: None };
        let d2 = Detection { x: 1272.0, y: 101.0, w: 32.0, h: 32.0, score: 0.75, class_id: 0, label: None };
        let d3 = Detection { x: 2400.0, y: 500.0, w: 32.0, h: 32.0, score: 0.80, class_id: 0, label: None };
        let merged = merge_tile_detections(vec![d2, d1.clone(), d3], 10);
        assert_eq!(merged.len(), 2);
        assert!((merged[0].score - 0.90).abs() < 1e-6);
    }

    #[test]
    fn a_small_canvas_with_fewer_anchors_than_channels_still_reads_channel_first() {
        // 80 classes on a 32x32 canvas: strides 8/16/32 give 16 + 4 + 1 = 21 anchors, fewer than 84 channels.
        let (ch, n) = (84usize, 21usize);
        let mut data = vec![0.0f32; ch * n];
        for (c, v) in [(0, 16.0), (1, 16.0), (2, 8.0), (3, 8.0), (4 + 5, 0.9)] {
            data[c * n] = v;
        }
        let r = Region { x: 0, y: 0, w: 32, h: 32 };
        let spec = Spec { score: "prob".into(), threshold: 0.3, ..Spec::default() };
        let got = decode_yolo(&data, &[1, ch as i64, n as i64], r, 32, 32, None, &spec);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!([got[0].x, got[0].y, got[0].w, got[0].h].map(|v| v.round()), [12.0, 12.0, 8.0, 8.0], "{:?}", got[0]);
    }
}
