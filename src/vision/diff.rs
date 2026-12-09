//! Pixel-level differential perception and automatic UI zoning for opaque/GPU windows.
//!
//! Uses connected-component clustering over an 8x8 dirty-tile grid so two distant small changes
//! (e.g. a numeric slider in the right inspector + a status/log line at the bottom left) stay
//! separate tight clusters instead of stretching into one giant hollow bounding box.

use std::collections::VecDeque;

use super::Region;
use crate::engine::Frame;

/// Per-pixel RGB Manhattan delta above which a pixel counts as visibly changed (filters out
/// minor shader dithering, temporal AA, and sub-pixel flicker).
const PIXEL_DELTA_MIN: u16 = 28;
/// Tile size (pixels) used for fast dirty-rect and noise filtering.
const TILE: u32 = 8;
/// Minimum changed pixels inside a tile for the tile to count as dirty (filters 1px noise).
const TILE_MIN_PX: u32 = 4;
/// Minimum total changed pixels across the whole frame to count as a meaningful visual change
/// (filters a single thin blinking text caret).
const FRAME_MIN_PX: usize = 24;
/// Bridge radius in tiles (2 tiles = 16px) so adjacent lines inside one popup menu merge into one
/// cluster while distant panels remain distinct.
const CLUSTER_BRIDGE_TILES: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone {
    pub name: &'static str,
    pub region: Region,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirtyCluster {
    pub region: Region,
    pub changed_pixels: usize,
    pub fill_ratio: f32,
    pub zone: &'static str,
}

impl DirtyCluster {
    /// True when this cluster is a tight localized UI update (popup menu, search box, edited field,
    /// tooltip, dialog) worth running scoped OCR on without pulling unrelated background chrome.
    pub fn is_ocr_worthy(&self, frame_w: u32, frame_h: u32) -> bool {
        let frame_area = (frame_w as u64 * frame_h as u64).max(1);
        let area = self.region.w as u64 * self.region.h as u64;
        self.region.w >= 24
            && self.region.h >= 12
            && area * 100 <= frame_area * 42
            && self.fill_ratio >= 0.08
    }

    pub fn padded(&self, frame: &Frame, pad: u32) -> Option<Region> {
        pad_region(self.region, frame, pad)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PixelDiff {
    pub changed_pixels: usize,
    pub total_pixels: usize,
    pub changed_pct: f32,
    /// Primary dense cluster (largest by changed pixels), or full-frame region on resize.
    pub dirty_rect: Option<Region>,
    /// Up to 4 distinct connected dirty clusters, largest first.
    pub clusters: Vec<DirtyCluster>,
    pub changed_zones: Vec<&'static str>,
}

impl PixelDiff {
    /// Largest dense localized cluster suitable for popup-priority OCR grounding (e.g. F3 search,
    /// Shift+A menu, context menu, dropdown).
    pub fn primary_popup(&self, frame_w: u32, frame_h: u32) -> Option<&DirtyCluster> {
        self.clusters
            .iter()
            .find(|c| c.region.w >= 48 && c.region.h >= 24 && c.is_ocr_worthy(frame_w, frame_h))
    }

    /// True when the primary change is a localized popup/menu/dialog rather than a full-viewport shift.
    pub fn is_localized_popup(&self, frame_w: u32, frame_h: u32) -> bool {
        self.primary_popup(frame_w, frame_h).is_some()
    }

    /// Expand the primary dirty rect by `pad` pixels on all sides, clamped to frame bounds.
    pub fn padded_rect(&self, frame: &Frame, pad: u32) -> Option<Region> {
        let r = self
            .primary_popup(frame.width, frame.height)
            .map(|c| c.region)
            .or(self.dirty_rect)?;
        pad_region(r, frame, pad)
    }
}

pub fn pad_region(r: Region, frame: &Frame, pad: u32) -> Option<Region> {
    let x0 = r.x.saturating_sub(pad);
    let y0 = r.y.saturating_sub(pad);
    let x1 = (r.x + r.w + pad).min(frame.width);
    let y1 = (r.y + r.h + pad).min(frame.height);
    (x1 > x0 && y1 > y0).then_some(Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

/// Look up which coarse zone owns the center of `r`.
pub fn zone_of_point(zones: &[Zone], cx: f64, cy: f64) -> &'static str {
    for z in zones {
        let x0 = z.region.x as f64;
        let y0 = z.region.y as f64;
        if cx >= x0 && cx < x0 + z.region.w as f64 && cy >= y0 && cy < y0 + z.region.h as f64 {
            return z.name;
        }
    }
    "main"
}

/// Partition any window of size `(w, h)` into coarse structural zones (top chrome, left rail,
/// right inspector/panel, bottom strip, and central work area). Uses detected full-span panel
/// borders when present and falls back to proportional chrome bands.
pub fn detect_zones(frame: &Frame) -> Vec<Zone> {
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let top_h = detect_h_split(frame, (h / 40).max(20), (h / 6).max(48).min(h)).unwrap_or_else(|| (h / 12).clamp(28, 72).min(h));
    let bot_y = detect_h_split(frame, h.saturating_sub((h / 4).max(56)), h.saturating_sub(18))
        .unwrap_or_else(|| h.saturating_sub((h / 12).clamp(28, 64)));
    let bot_y = bot_y.max(top_h);
    let mid_h = bot_y.saturating_sub(top_h);

    let left_w = if w >= 640 && mid_h >= 120 {
        detect_v_split(frame, top_h, bot_y, 32, (w / 4).max(80)).unwrap_or(0)
    } else {
        0
    };
    let right_x = if w >= 640 && mid_h >= 120 {
        detect_v_split(frame, top_h, bot_y, w.saturating_sub((w * 3) / 8), w.saturating_sub(80)).unwrap_or(w)
    } else {
        w
    };
    let right_x = right_x.max(left_w);

    let mut zones = Vec::with_capacity(5);
    if top_h > 0 {
        zones.push(Zone { name: "top_bar", region: Region { x: 0, y: 0, w, h: top_h } });
    }
    if mid_h > 0 {
        if left_w > 0 {
            zones.push(Zone { name: "left_panel", region: Region { x: 0, y: top_h, w: left_w, h: mid_h } });
        }
        let main_w = right_x.saturating_sub(left_w);
        if main_w > 0 {
            zones.push(Zone { name: "main", region: Region { x: left_w, y: top_h, w: main_w, h: mid_h } });
        }
        let right_w = w.saturating_sub(right_x);
        if right_w > 0 {
            zones.push(Zone { name: "right_panel", region: Region { x: right_x, y: top_h, w: right_w, h: mid_h } });
        }
    }
    let bot_h = h.saturating_sub(bot_y);
    if bot_h > 0 {
        zones.push(Zone { name: "bottom_bar", region: Region { x: 0, y: bot_y, w, h: bot_h } });
    }
    zones
}

fn detect_h_split(frame: &Frame, y_min: u32, y_max: u32) -> Option<u32> {
    let (w, h) = (frame.width, frame.height);
    if w < 120 || y_min + 2 >= y_max || y_max >= h {
        return None;
    }
    let step = (w / 160).max(1);
    let mut best: Option<(u32, u32)> = None;
    for y in y_min..y_max {
        let mut flat = 0u32;
        let mut edge = 0u32;
        let mut samples = 0u32;
        let row = y as usize * w as usize * 4;
        let prev = (y - 1) as usize * w as usize * 4;
        let mut x = step;
        while x + step < w {
            let i = row + x as usize * 4;
            let l = row + (x - step) as usize * 4;
            let p = prev + x as usize * 4;
            let d_horiz = frame.bgra[i].abs_diff(frame.bgra[l]) as u16
                + frame.bgra[i + 1].abs_diff(frame.bgra[l + 1]) as u16
                + frame.bgra[i + 2].abs_diff(frame.bgra[l + 2]) as u16;
            let d_vert = frame.bgra[i].abs_diff(frame.bgra[p]) as u16
                + frame.bgra[i + 1].abs_diff(frame.bgra[p + 1]) as u16
                + frame.bgra[i + 2].abs_diff(frame.bgra[p + 2]) as u16;
            if d_horiz <= 6 {
                flat += 1;
            }
            if d_vert >= 18 {
                edge += 1;
            }
            samples += 1;
            x += step;
        }
        if samples > 0 && flat * 10 >= samples * 7 && edge * 10 >= samples * 5 {
            let score = flat + edge;
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((y, score));
            }
        }
    }
    best.map(|(y, _)| y)
}

fn detect_v_split(frame: &Frame, y0: u32, y1: u32, x_min: u32, x_max: u32) -> Option<u32> {
    let w = frame.width;
    if y1 <= y0 + 40 || x_min + 2 >= x_max || x_max >= w {
        return None;
    }
    let step = ((y1 - y0) / 120).max(1);
    let stride = w as usize * 4;
    let mut best: Option<(u32, u32)> = None;
    for x in x_min..x_max {
        let mut flat = 0u32;
        let mut edge = 0u32;
        let mut samples = 0u32;
        let mut y = y0 + step;
        while y + step < y1 {
            let i = y as usize * stride + x as usize * 4;
            let u = (y - step) as usize * stride + x as usize * 4;
            let l = i - 4;
            let d_vert = frame.bgra[i].abs_diff(frame.bgra[u]) as u16
                + frame.bgra[i + 1].abs_diff(frame.bgra[u + 1]) as u16
                + frame.bgra[i + 2].abs_diff(frame.bgra[u + 2]) as u16;
            let d_horiz = frame.bgra[i].abs_diff(frame.bgra[l]) as u16
                + frame.bgra[i + 1].abs_diff(frame.bgra[l + 1]) as u16
                + frame.bgra[i + 2].abs_diff(frame.bgra[l + 2]) as u16;
            if d_vert <= 6 {
                flat += 1;
            }
            if d_horiz >= 18 {
                edge += 1;
            }
            samples += 1;
            y += step;
        }
        if samples > 0 && flat * 10 >= samples * 7 && edge * 10 >= samples * 5 {
            let score = flat + edge;
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((x, score));
            }
        }
    }
    best.map(|(x, _)| x)
}

#[derive(Clone, Debug, PartialEq)]
pub struct AmbientMotion {
    /// 1-tile dilated exclusion mask aligned to the 8x8 tile grid.
    pub mask: Vec<bool>,
    /// Fraction `[0.0, 1.0]` of undilated 8x8 tiles that changed between the two quiet frames.
    pub moved_ratio: f32,
}

/// Detect tiles exhibiting continuous ambient motion (e.g. 60-FPS viewport animation, video
/// playback, DAW/timeline playhead) between two quiet frames captured with zero input. Dilates by
/// 1 tile in every direction so moving playheads and particles are cleanly excluded.
pub fn ambient_motion(f1: &Frame, f2: &Frame) -> Option<AmbientMotion> {
    if f1.width == 0 || f1.height == 0 || f1.width != f2.width || f1.height != f2.height {
        return None;
    }
    let (w, h) = (f1.width, f1.height);
    let stride = w as usize * 4;
    let tx_count = w.div_ceil(TILE) as usize;
    let ty_count = h.div_ceil(TILE) as usize;
    let total_tiles = tx_count * ty_count;
    let mut raw = vec![false; total_tiles];
    let mut moved_tiles = 0usize;
    for ty in 0..ty_count {
        let y0 = ty as u32 * TILE;
        let y1 = (y0 + TILE).min(h);
        for tx in 0..tx_count {
            let x0 = tx as u32 * TILE;
            let x1 = (x0 + TILE).min(w);
            let mut tc = 0u32;
            for y in y0..y1 {
                let row = y as usize * stride;
                for x in x0..x1 {
                    let i = row + x as usize * 4;
                    let delta = f1.bgra[i].abs_diff(f2.bgra[i]) as u16
                        + f1.bgra[i + 1].abs_diff(f2.bgra[i + 1]) as u16
                        + f1.bgra[i + 2].abs_diff(f2.bgra[i + 2]) as u16;
                    if delta >= PIXEL_DELTA_MIN {
                        tc += 1;
                    }
                }
            }
            if tc >= TILE_MIN_PX {
                raw[ty * tx_count + tx] = true;
                moved_tiles += 1;
            }
        }
    }
    if moved_tiles == 0 {
        return None;
    }
    // Dilate by 1 tile (8px margin) so a sweeping playhead or drifting particles stay masked.
    let mut mask = vec![false; total_tiles];
    for ty in 0..ty_count {
        let y_lo = ty.saturating_sub(1);
        let y_hi = (ty + 1).min(ty_count - 1);
        for tx in 0..tx_count {
            if !raw[ty * tx_count + tx] {
                continue;
            }
            let x_lo = tx.saturating_sub(1);
            let x_hi = (tx + 1).min(tx_count - 1);
            for ny in y_lo..=y_hi {
                let off = ny * tx_count;
                for nx in x_lo..=x_hi {
                    mask[off + nx] = true;
                }
            }
        }
    }
    let moved_ratio = moved_tiles as f32 / total_tiles.max(1) as f32;
    Some(AmbientMotion { mask, moved_ratio })
}

pub fn ambient_motion_tiles(f1: &Frame, f2: &Frame) -> Option<Vec<bool>> {
    ambient_motion(f1, f2).map(|a| a.mask)
}

/// True when fullscreen continuous 3D/video animation (>=35% undilated tiles moving in a quiet
/// 55ms slice) drowns out static pixel diffs, unless a solid opaque localized popup opened on top.
pub fn is_continuous_animation(moved_ratio: f32, filtered: &PixelDiff, frame_w: u32, frame_h: u32) -> bool {
    if moved_ratio < 0.35 {
        return false;
    }
    let has_opaque_popup = filtered
        .primary_popup(frame_w, frame_h)
        .is_some_and(|p| p.fill_ratio >= 0.55 && p.region.w >= 100 && p.region.h >= 60);
    !has_opaque_popup
}

/// Compare two frames of the same window and return distinct connected dirty clusters and zones.
pub fn compute(before: &Frame, after: &Frame) -> PixelDiff {
    precompute(before, after).finish(None)
}

/// True when `region` in `frame` contains internal visual detail (text, borders, controls) rather
/// than a flat uniform fill (such as the unmasked center of a sliding solid-color rectangle).
/// Insets by `TILE` so the object's outer edge inside tile-aligned bounds is not mistaken for interior detail.
fn region_has_ui_detail(frame: &Frame, r: Region) -> bool {
    let x0 = r.x.saturating_add(TILE).min(frame.width);
    let y0 = r.y.saturating_add(TILE).min(frame.height);
    let x1 = (r.x + r.w).saturating_sub(TILE).min(frame.width);
    let y1 = (r.y + r.h).saturating_sub(TILE).min(frame.height);
    if x1 <= x0 + 2 || y1 <= y0 + 2 {
        return false;
    }
    let stride = frame.width as usize * 4;
    let step_x = ((x1 - x0) / 48).max(1);
    let step_y = ((y1 - y0) / 48).max(1);
    let mut edges = 0usize;
    let mut samples = 0usize;
    let mut y = y0;
    while y + 1 < y1 {
        let row = y as usize * stride;
        let next = (y + 1) as usize * stride;
        let mut x = x0;
        while x + 1 < x1 {
            let i = row + x as usize * 4;
            let r_i = i + 4;
            let d_i = next + x as usize * 4;
            let dh = frame.bgra[i].abs_diff(frame.bgra[r_i]) as u16
                + frame.bgra[i + 1].abs_diff(frame.bgra[r_i + 1]) as u16
                + frame.bgra[i + 2].abs_diff(frame.bgra[r_i + 2]) as u16;
            let dv = frame.bgra[i].abs_diff(frame.bgra[d_i]) as u16
                + frame.bgra[i + 1].abs_diff(frame.bgra[d_i + 1]) as u16
                + frame.bgra[i + 2].abs_diff(frame.bgra[d_i + 2]) as u16;
            if dh >= PIXEL_DELTA_MIN || dv >= PIXEL_DELTA_MIN {
                edges += 1;
            }
            samples += 1;
            x += step_x;
        }
        y += step_y;
    }
    samples > 0 && edges * 100 >= samples
}

struct CompCandidate {
    min_tx: usize,
    min_ty: usize,
    max_tx: usize,
    max_ty: usize,
    c_px: usize,
    region: Region,
    fill_ratio: f32,
    tiles: Vec<(usize, usize)>,
}

/// When a hollow/oversized cluster fails `is_ocr_worthy` (e.g., a 1-2px panel focus outline
/// bridging to an adjacent dropdown/context menu), strip thin <=2-tile borders via 1-tile
/// 4-neighbor erosion and recover any dense localized UI popups embedded inside it.
fn extract_dense_cores(
    comp_tiles: &[(usize, usize)],
    tile_counts: &[u16],
    tx_count: usize,
    bounds: (usize, usize, usize, usize),
    frame_size: (u32, u32),
) -> Vec<CompCandidate> {
    let (min_tx, min_ty, max_tx, max_ty) = bounds;
    let (frame_w, frame_h) = frame_size;
    let gw = max_tx - min_tx + 1;
    let gh = max_ty - min_ty + 1;
    if gw < 3 || gh < 3 {
        return Vec::new();
    }
    let mut in_comp = vec![false; gw * gh];
    for &(tx, ty) in comp_tiles {
        in_comp[(ty - min_ty) * gw + (tx - min_tx)] = true;
    }
    let mut core = vec![false; gw * gh];
    let mut has_core = false;
    for ly in 1..(gh - 1) {
        let row = ly * gw;
        for lx in 1..(gw - 1) {
            let idx = row + lx;
            if in_comp[idx] && in_comp[idx - 1] && in_comp[idx + 1] && in_comp[idx - gw] && in_comp[idx + gw] {
                core[idx] = true;
                has_core = true;
            }
        }
    }
    if !has_core {
        return Vec::new();
    }
    let mut visited = vec![false; gw * gh];
    let mut q = VecDeque::new();
    let mut out = Vec::new();
    for sy in 1..(gh - 1) {
        for sx in 1..(gw - 1) {
            let sidx = sy * gw + sx;
            if !core[sidx] || visited[sidx] {
                continue;
            }
            visited[sidx] = true;
            q.push_back((sx, sy));
            let (mut cmin_x, mut cmin_y, mut cmax_x, mut cmax_y) = (sx, sy, sx, sy);
            while let Some((cx, cy)) = q.pop_front() {
                cmin_x = cmin_x.min(cx);
                cmin_y = cmin_y.min(cy);
                cmax_x = cmax_x.max(cx);
                cmax_y = cmax_y.max(cy);
                let x_lo = (cx as i32 - CLUSTER_BRIDGE_TILES).max(0) as usize;
                let x_hi = (cx as i32 + CLUSTER_BRIDGE_TILES).min(gw as i32 - 1) as usize;
                let y_lo = (cy as i32 - CLUSTER_BRIDGE_TILES).max(0) as usize;
                let y_hi = (cy as i32 + CLUSTER_BRIDGE_TILES).min(gh as i32 - 1) as usize;
                for ny in y_lo..=y_hi {
                    let off = ny * gw;
                    for nx in x_lo..=x_hi {
                        let nidx = off + nx;
                        if core[nidx] && !visited[nidx] {
                            visited[nidx] = true;
                            q.push_back((nx, ny));
                        }
                    }
                }
            }
            // Dilate the eroded core's bounds by 1 tile on all sides to recover the popup's outer border.
            let dx0 = cmin_x.saturating_sub(1);
            let dy0 = cmin_y.saturating_sub(1);
            let dx1 = (cmax_x + 1).min(gw - 1);
            let dy1 = (cmax_y + 1).min(gh - 1);
            let mut c_px = 0usize;
            let mut tiles = Vec::new();
            for ly in dy0..=dy1 {
                let gty = min_ty + ly;
                let lrow = ly * gw;
                let grow = gty * tx_count;
                for lx in dx0..=dx1 {
                    if in_comp[lrow + lx] {
                        let gtx = min_tx + lx;
                        c_px += tile_counts[grow + gtx] as usize;
                        tiles.push((gtx, gty));
                    }
                }
            }
            if c_px < FRAME_MIN_PX {
                continue;
            }
            let g_min_tx = min_tx + dx0;
            let g_min_ty = min_ty + dy0;
            let g_max_tx = min_tx + dx1;
            let g_max_ty = min_ty + dy1;
            let rx = g_min_tx as u32 * TILE;
            let ry = g_min_ty as u32 * TILE;
            let rx1 = ((g_max_tx as u32 + 1) * TILE).min(frame_w);
            let ry1 = ((g_max_ty as u32 + 1) * TILE).min(frame_h);
            let region = Region { x: rx, y: ry, w: rx1 - rx, h: ry1 - ry };
            let area = (region.w as usize * region.h as usize).max(1);
            let fill_ratio = c_px as f32 / area as f32;
            let probe = DirtyCluster { region, changed_pixels: c_px, fill_ratio, zone: "main" };
            if region.w >= 48 && region.h >= 24 && fill_ratio >= 0.25 && probe.is_ocr_worthy(frame_w, frame_h) {
                out.push(CompCandidate {
                    min_tx: g_min_tx,
                    min_ty: g_min_ty,
                    max_tx: g_max_tx,
                    max_ty: g_max_ty,
                    c_px,
                    region,
                    fill_ratio,
                    tiles,
                });
            }
        }
    }
    out
}

/// Precomputed 8x8 tile deltas and structural UI zones for `(before, after)` so an unmasked diff
/// and an ambient-motion-filtered diff can both run without scanning a 4K/ultrawide frame twice.
pub struct PrecomputedDiff<'a> {
    after: &'a Frame,
    total_pixels: usize,
    resized: bool,
    zones: Vec<Zone>,
    tx_count: usize,
    ty_count: usize,
    raw_counts: Vec<u16>,
    raw_changed_pixels: usize,
}

pub fn precompute<'a>(before: &'a Frame, after: &'a Frame) -> PrecomputedDiff<'a> {
    let total_pixels = (after.width as usize).saturating_mul(after.height as usize);
    if after.width == 0 || after.height == 0 {
        return PrecomputedDiff {
            after,
            total_pixels: 0,
            resized: false,
            zones: Vec::new(),
            tx_count: 0,
            ty_count: 0,
            raw_counts: Vec::new(),
            raw_changed_pixels: 0,
        };
    }
    let zones = detect_zones(after);
    if before.width != after.width || before.height != after.height {
        return PrecomputedDiff {
            after,
            total_pixels,
            resized: true,
            zones,
            tx_count: 0,
            ty_count: 0,
            raw_counts: Vec::new(),
            raw_changed_pixels: total_pixels,
        };
    }
    let (w, h) = (after.width, after.height);
    let stride = w as usize * 4;
    let tx_count = w.div_ceil(TILE) as usize;
    let ty_count = h.div_ceil(TILE) as usize;
    let mut raw_counts = vec![0u16; tx_count * ty_count];
    let mut raw_changed_pixels = 0usize;
    for ty in 0..ty_count {
        let y0 = ty as u32 * TILE;
        let y1 = (y0 + TILE).min(h);
        for tx in 0..tx_count {
            let tidx = ty * tx_count + tx;
            let x0 = tx as u32 * TILE;
            let x1 = (x0 + TILE).min(w);
            let mut tc = 0u32;
            for y in y0..y1 {
                let row = y as usize * stride;
                for x in x0..x1 {
                    let i = row + x as usize * 4;
                    let delta = before.bgra[i].abs_diff(after.bgra[i]) as u16
                        + before.bgra[i + 1].abs_diff(after.bgra[i + 1]) as u16
                        + before.bgra[i + 2].abs_diff(after.bgra[i + 2]) as u16;
                    if delta >= PIXEL_DELTA_MIN {
                        tc += 1;
                    }
                }
            }
            if tc >= TILE_MIN_PX {
                raw_counts[tidx] = tc as u16;
                raw_changed_pixels += tc as usize;
            }
        }
    }
    PrecomputedDiff {
        after,
        total_pixels,
        resized: false,
        zones,
        tx_count,
        ty_count,
        raw_counts,
        raw_changed_pixels,
    }
}

/// Compare two frames while optionally subtracting an `ambient_motion_tiles` mask so static UI
/// changes (popups, menus, dialogs) stand out cleanly over continuously animating viewports.
pub fn compute_filtered(before: &Frame, after: &Frame, exclude_tiles: Option<&[bool]>) -> PixelDiff {
    precompute(before, after).finish(exclude_tiles)
}

impl PrecomputedDiff<'_> {
    pub fn finish(&self, exclude_tiles: Option<&[bool]>) -> PixelDiff {
        let after = self.after;
        let total_pixels = self.total_pixels;
        if after.width == 0 || after.height == 0 {
            return PixelDiff {
                changed_pixels: 0,
                total_pixels: 0,
                changed_pct: 0.0,
                dirty_rect: None,
                clusters: Vec::new(),
                changed_zones: Vec::new(),
            };
        }
        if self.resized {
            let full = Region { x: 0, y: 0, w: after.width, h: after.height };
            let znames = self.zones.iter().map(|z| z.name).collect();
            return PixelDiff {
                changed_pixels: total_pixels,
                total_pixels,
                changed_pct: 100.0,
                dirty_rect: Some(full),
                clusters: vec![DirtyCluster { region: full, changed_pixels: total_pixels, fill_ratio: 1.0, zone: "main" }],
                changed_zones: znames,
            };
        }
        let (w, h) = (after.width, after.height);
        let (tx_count, ty_count) = (self.tx_count, self.ty_count);
        let raw_counts = &self.raw_counts;
        let zones = &self.zones;
        let mut filtered_storage: Vec<u16>;
        let (tile_counts, changed_pixels): (&[u16], usize) = match exclude_tiles {
            None => (raw_counts.as_slice(), self.raw_changed_pixels),
            Some(mask) => {
                filtered_storage = vec![0u16; raw_counts.len()];
                let mut cp = 0usize;
                for (tidx, &rc) in raw_counts.iter().enumerate() {
                    if rc > 0 && !mask.get(tidx).copied().unwrap_or(false) {
                        filtered_storage[tidx] = rc;
                        cp += rc as usize;
                    }
                }
                (filtered_storage.as_slice(), cp)
            }
        };

    if changed_pixels < FRAME_MIN_PX {
        return PixelDiff {
            changed_pixels: 0,
            total_pixels,
            changed_pct: 0.0,
            dirty_rect: None,
            clusters: Vec::new(),
            changed_zones: Vec::new(),
        };
    }

    // When an ambient exclusion mask is active, assign each raw changed tile to its raw connected
    // component so we know how much of that object was actively moving in the quiet 55ms sample.
    let mut raw_comp_id = Vec::new();
    let mut raw_comp_stats: Vec<(usize, usize)> = Vec::new(); // (total_px, masked_px)
    if let Some(mask) = exclude_tiles {
        raw_comp_id = vec![u32::MAX; tx_count * ty_count];
        let mut q = VecDeque::new();
        for sy in 0..ty_count {
            for sx in 0..tx_count {
                let sidx = sy * tx_count + sx;
                if raw_counts[sidx] == 0 || raw_comp_id[sidx] != u32::MAX {
                    continue;
                }
                let cid = raw_comp_stats.len() as u32;
                raw_comp_id[sidx] = cid;
                q.push_back((sx, sy));
                let (mut tot, mut msk) = (0usize, 0usize);
                while let Some((cx, cy)) = q.pop_front() {
                    let idx = cy * tx_count + cx;
                    let px = raw_counts[idx] as usize;
                    tot += px;
                    if mask.get(idx).copied().unwrap_or(false) {
                        msk += px;
                    }
                    let x_lo = (cx as i32 - CLUSTER_BRIDGE_TILES).max(0) as usize;
                    let x_hi = (cx as i32 + CLUSTER_BRIDGE_TILES).min(tx_count as i32 - 1) as usize;
                    let y_lo = (cy as i32 - CLUSTER_BRIDGE_TILES).max(0) as usize;
                    let y_hi = (cy as i32 + CLUSTER_BRIDGE_TILES).min(ty_count as i32 - 1) as usize;
                    for ny in y_lo..=y_hi {
                        let off = ny * tx_count;
                        for nx in x_lo..=x_hi {
                            let nidx = off + nx;
                            if raw_counts[nidx] > 0 && raw_comp_id[nidx] == u32::MAX {
                                raw_comp_id[nidx] = cid;
                                q.push_back((nx, ny));
                            }
                        }
                    }
                }
                raw_comp_stats.push((tot, msk));
            }
        }
    }

    // BFS connected-component clustering over dirty tiles with small bridge radius so distant
    // unrelated changes (e.g. inspector slider + bottom-left status log) stay separate tight rects.
    let mut visited = vec![false; tx_count * ty_count];
    let mut clusters = Vec::new();
    let mut queue = VecDeque::new();
    let mut kept_changed_pixels = 0usize;

    for sy in 0..ty_count {
        for sx in 0..tx_count {
            let sidx = sy * tx_count + sx;
            if tile_counts[sidx] == 0 || visited[sidx] {
                continue;
            }
            visited[sidx] = true;
            queue.push_back((sx, sy));
            let (mut min_tx, mut min_ty, mut max_tx, mut max_ty) = (sx, sy, sx, sy);
            let mut c_px = 0usize;
            let mut comp_tiles: Vec<(usize, usize)> = Vec::new();
            while let Some((cx, cy)) = queue.pop_front() {
                comp_tiles.push((cx, cy));
                c_px += tile_counts[cy * tx_count + cx] as usize;
                min_tx = min_tx.min(cx);
                min_ty = min_ty.min(cy);
                max_tx = max_tx.max(cx);
                max_ty = max_ty.max(cy);
                let x_lo = (cx as i32 - CLUSTER_BRIDGE_TILES).max(0) as usize;
                let x_hi = (cx as i32 + CLUSTER_BRIDGE_TILES).min(tx_count as i32 - 1) as usize;
                let y_lo = (cy as i32 - CLUSTER_BRIDGE_TILES).max(0) as usize;
                let y_hi = (cy as i32 + CLUSTER_BRIDGE_TILES).min(ty_count as i32 - 1) as usize;
                for ny in y_lo..=y_hi {
                    let row_off = ny * tx_count;
                    for nx in x_lo..=x_hi {
                        let nidx = row_off + nx;
                        if tile_counts[nidx] > 0 && !visited[nidx] {
                            visited[nidx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }
            if c_px < FRAME_MIN_PX {
                continue;
            }
            let rx = min_tx as u32 * TILE;
            let ry = min_ty as u32 * TILE;
            let rx1 = ((max_tx as u32 + 1) * TILE).min(w);
            let ry1 = ((max_ty as u32 + 1) * TILE).min(h);
            let region = Region { x: rx, y: ry, w: rx1 - rx, h: ry1 - ry };
            let area = (region.w as usize * region.h as usize).max(1);
            let fill_ratio = c_px as f32 / area as f32;

            let probe = DirtyCluster { region, changed_pixels: c_px, fill_ratio, zone: "main" };
            let candidates = if !probe.is_ocr_worthy(w, h) && fill_ratio < 0.25 {
                let cores = extract_dense_cores(&comp_tiles, tile_counts, tx_count, (min_tx, min_ty, max_tx, max_ty), (w, h));
                if !cores.is_empty() {
                    cores
                } else {
                    vec![CompCandidate { min_tx, min_ty, max_tx, max_ty, c_px, region, fill_ratio, tiles: comp_tiles }]
                }
            } else {
                vec![CompCandidate { min_tx, min_ty, max_tx, max_ty, c_px, region, fill_ratio, tiles: comp_tiles }]
            };

            for cand in candidates {
                // Suppress residual artifacts carved out of moving objects when subtracting a 55ms mask:
                // (1) a flat uniform interior sandwiched between two moving edges of the same sliding slab;
                // (2) a small/hollow silhouette trail sliver left inside a component whose majority moved.
                if let Some(mask) = exclude_tiles {
                    let is_masked = |x: isize, y: isize| -> bool {
                        if x < 0 || y < 0 || x >= tx_count as isize || y >= ty_count as isize {
                            return false;
                        }
                        mask.get(y as usize * tx_count + x as usize).copied().unwrap_or(false)
                    };
                    let (mut left_m, mut right_m, mut top_m, mut bot_m) = (false, false, false, false);
                    for &(tx, ty) in &cand.tiles {
                        if tx == cand.min_tx && is_masked(tx as isize - 1, ty as isize) {
                            left_m = true;
                        }
                        if tx == cand.max_tx && is_masked(tx as isize + 1, ty as isize) {
                            right_m = true;
                        }
                        if ty == cand.min_ty && is_masked(tx as isize, ty as isize - 1) {
                            top_m = true;
                        }
                        if ty == cand.max_ty && is_masked(tx as isize, ty as isize + 1) {
                            bot_m = true;
                        }
                    }
                    let touches_mask = left_m || right_m || top_m || bot_m;
                    let sandwiched = (left_m && right_m) || (top_m && bot_m);
                    let has_detail = region_has_ui_detail(after, cand.region);
                    if sandwiched && !has_detail {
                        continue;
                    }
                    let seed_idx = cand
                        .tiles
                        .first()
                        .map(|&(tx, ty)| ty * tx_count + tx)
                        .unwrap_or(sidx);
                    let raw_cid = raw_comp_id.get(seed_idx).copied().unwrap_or(u32::MAX);
                    if touches_mask
                        && let Some(&(raw_tot, raw_msk)) = raw_comp_stats.get(raw_cid as usize)
                        && raw_tot > 0
                        && raw_msk * 100 >= raw_tot * 55
                    {
                        let is_real_static_popup =
                            cand.region.w >= 96 && cand.region.h >= 48 && cand.fill_ratio >= 0.50 && has_detail;
                        if !is_real_static_popup {
                            continue;
                        }
                    }
                }

                let zone = zone_of_point(
                    zones,
                    cand.region.x as f64 + cand.region.w as f64 / 2.0,
                    cand.region.y as f64 + cand.region.h as f64 / 2.0,
                );
                kept_changed_pixels += cand.c_px;
                clusters.push(DirtyCluster {
                    region: cand.region,
                    changed_pixels: cand.c_px,
                    fill_ratio: cand.fill_ratio,
                    zone,
                });
            }
        }
    }

    if clusters.is_empty() {
        return PixelDiff {
            changed_pixels: 0,
            total_pixels,
            changed_pct: 0.0,
            dirty_rect: None,
            clusters: Vec::new(),
            changed_zones: Vec::new(),
        };
    }

    clusters.sort_by_key(|b| std::cmp::Reverse(b.changed_pixels));
    let mut changed_zones = Vec::new();
    for z in zones {
        let zx1 = z.region.x + z.region.w;
        let zy1 = z.region.y + z.region.h;
        let hit = clusters.iter().any(|c| {
            let cx1 = c.region.x + c.region.w;
            let cy1 = c.region.y + c.region.h;
            c.region.x < zx1 && cx1 > z.region.x && c.region.y < zy1 && cy1 > z.region.y
        });
        if hit {
            changed_zones.push(z.name);
        }
    }
    clusters.truncate(4);
    let dirty_rect = clusters.first().map(|c| c.region);
    let changed_pct = (kept_changed_pixels as f32 * 100.0) / (total_pixels.max(1) as f32);

        PixelDiff { changed_pixels: kept_changed_pixels, total_pixels, changed_pct, dirty_rect, clusters, changed_zones }
    }
}

/// Format a compact, low-noise summary line for a pixel diff (with optional scoped OCR snippets per
/// localized dense cluster).
pub fn format_summary(diff: &PixelDiff, frame: &Frame, cluster_texts: &[(Region, &'static str, String)]) -> String {
    if diff.clusters.is_empty() {
        return "pixel: no visual change".into();
    }
    if !cluster_texts.is_empty() {
        let mut parts = Vec::with_capacity(cluster_texts.len());
        for (r, zone, txt) in cluster_texts {
            parts.push(format!("{},{} {}x{} [{zone}] | text: {}", r.x, r.y, r.w, r.h, txt.trim()));
        }
        return format!("pixel changed ({:.1}%): {}", diff.changed_pct, parts.join(" ; "));
    }
    let Some(primary) = diff.clusters.first() else {
        return "pixel: no visual change".into();
    };
    let zones = if diff.changed_zones.is_empty() {
        String::new()
    } else {
        format!(" [{}]", diff.changed_zones.join(", "))
    };
    let r = primary.region;
    let extra = if diff.clusters.len() > 1 {
        format!(" (+{} regions)", diff.clusters.len() - 1)
    } else {
        String::new()
    };
    if primary.is_ocr_worthy(frame.width, frame.height) {
        format!("pixel changed: {},{} {}x{} ({:.1}%){zones}{extra}", r.x, r.y, r.w, r.h, diff.changed_pct)
    } else {
        format!("pixel changed: {:.1}% ({},{} {}x{}){zones}{extra}", diff.changed_pct, r.x, r.y, r.w, r.h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, bgr: [u8; 3]) -> Frame {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = bgr[0];
            px[1] = bgr[1];
            px[2] = bgr[2];
            px[3] = 255;
        }
        Frame { width: w, height: h, bgra }
    }

    fn paint_rect(f: &mut Frame, r: Region, bgr: [u8; 3]) {
        for y in r.y..(r.y + r.h).min(f.height) {
            for x in r.x..(r.x + r.w).min(f.width) {
                let i = ((y * f.width + x) * 4) as usize;
                f.bgra[i] = bgr[0];
                f.bgra[i + 1] = bgr[1];
                f.bgra[i + 2] = bgr[2];
            }
        }
    }

    #[test]
    fn identical_and_dither_noise_report_no_change() {
        let a = solid(320, 200, [40, 40, 40]);
        assert!(compute(&a, &a).dirty_rect.is_none());

        let mut b = a.clone();
        for px in b.bgra.chunks_exact_mut(4) {
            px[0] = 43;
            px[1] = 42;
            px[2] = 41;
        }
        assert!(compute(&a, &b).dirty_rect.is_none());
    }

    #[test]
    fn distant_slider_and_status_log_stay_separate_tight_clusters() {
        // Reproduces live Blender observation: slider change at (1500,510) + status line at (10,770)
        // must NOT merge into one giant hollow 1520x280 box covering the Python console.
        let a = solid(1600, 829, [35, 35, 35]);
        let mut b = a.clone();
        paint_rect(&mut b, Region { x: 1500, y: 508, w: 36, h: 18 }, [220, 220, 220]);
        paint_rect(&mut b, Region { x: 10, y: 770, w: 180, h: 16 }, [180, 180, 220]);
        let d = compute(&a, &b);
        assert_eq!(d.clusters.len(), 2, "clusters: {:?}", d.clusters);
        for c in &d.clusters {
            assert!(c.region.w < 250 && c.region.h < 40, "cluster stretched: {:?}", c);
            assert!(c.is_ocr_worthy(1600, 829));
        }
    }

    #[test]
    fn popup_with_distant_status_bar_isolates_popup_as_primary_cluster() {
        let a = solid(1600, 829, [35, 35, 35]);
        let mut b = a.clone();
        paint_rect(&mut b, Region { x: 560, y: 360, w: 380, h: 240 }, [210, 210, 210]);
        paint_rect(&mut b, Region { x: 8, y: 810, w: 200, h: 14 }, [150, 150, 150]);
        let d = compute(&a, &b);
        let p = d.primary_popup(1600, 829).expect("popup isolated");
        assert!(p.region.x >= 550 && p.region.w <= 400, "got {:?}", p.region);
        assert!(p.region.y >= 350 && p.region.h <= 260, "got {:?}", p.region);
    }

    #[test]
    fn detects_blender_like_panel_splits() {
        let mut f = solid(1200, 800, [45, 45, 45]);
        paint_rect(&mut f, Region { x: 0, y: 0, w: 1200, h: 40 }, [25, 25, 25]);
        paint_rect(&mut f, Region { x: 960, y: 40, w: 240, h: 700 }, [65, 65, 65]);
        paint_rect(&mut f, Region { x: 0, y: 740, w: 1200, h: 60 }, [25, 25, 25]);
        let zones = detect_zones(&f);
        let names: Vec<&str> = zones.iter().map(|z| z.name).collect();
        assert!(names.contains(&"top_bar"));
        assert!(names.contains(&"main"));
        assert!(names.contains(&"right_panel"));
        assert!(names.contains(&"bottom_bar"));
        let top = zones.iter().find(|z| z.name == "top_bar").unwrap();
        assert!((top.region.h as i32 - 40).abs() <= 2);
        let right = zones.iter().find(|z| z.name == "right_panel").unwrap();
        assert!((right.region.x as i32 - 960).abs() <= 2);
    }

    #[test]
    fn ambient_motion_mask_strips_60fps_playhead_while_preserving_static_popup() {
        let before = solid(800, 600, [30, 30, 30]);
        let mut after1 = before.clone();
        // Static popup opened by click + moving playhead bar at bottom
        paint_rect(&mut after1, Region { x: 200, y: 120, w: 180, h: 120 }, [220, 220, 220]);
        paint_rect(&mut after1, Region { x: 100, y: 560, w: 12, h: 32 }, [255, 60, 40]);
        // Quiet frame 55ms later: popup is static, playhead moved to x=112
        let mut after2 = before.clone();
        paint_rect(&mut after2, Region { x: 200, y: 120, w: 180, h: 120 }, [220, 220, 220]);
        paint_rect(&mut after2, Region { x: 112, y: 560, w: 12, h: 32 }, [255, 60, 40]);

        let raw = compute(&before, &after1);
        assert_eq!(raw.clusters.len(), 2, "unfiltered sees popup + playhead");
        let mask = ambient_motion_tiles(&after1, &after2).expect("ambient playhead detected");
        let filtered = compute_filtered(&before, &after1, Some(&mask));
        assert_eq!(filtered.clusters.len(), 1, "filtered isolates popup only: {:?}", filtered.clusters);
        assert!(filtered.clusters[0].region.y < 300 && filtered.clusters[0].region.w >= 176);
    }

    #[test]
    fn ambient_only_motion_filters_to_empty_clusters() {
        // 1. Sliding solid-color sprite (40x40 moving 8px): flat unmasked interior sandwiched
        // between moving leading/trailing edges must NOT survive as a fake dirty sliver.
        let before = solid(400, 300, [30, 30, 30]);
        let mut after1 = before.clone();
        paint_rect(&mut after1, Region { x: 100, y: 100, w: 40, h: 40 }, [200, 80, 60]);
        let mut after2 = before.clone();
        paint_rect(&mut after2, Region { x: 108, y: 100, w: 40, h: 40 }, [200, 80, 60]);

        let raw = compute(&before, &after1);
        assert_eq!(raw.clusters.len(), 1);
        let am = ambient_motion(&after1, &after2).expect("sliding sprite ambient detected");
        assert!(am.moved_ratio > 0.0 && am.moved_ratio < 0.2, "ratio={}", am.moved_ratio);
        let filtered = compute_filtered(&before, &after1, Some(&am.mask));
        assert!(filtered.clusters.is_empty(), "sliding sprite residue must clear out: {:?}", filtered.clusters);

        // 2. Wider sliding solid-color card (80x60 moving 8px).
        let mut wide1 = before.clone();
        paint_rect(&mut wide1, Region { x: 20, y: 20, w: 80, h: 60 }, [200, 100, 50]);
        let mut wide2 = before.clone();
        paint_rect(&mut wide2, Region { x: 28, y: 20, w: 80, h: 60 }, [200, 100, 50]);
        let am_w = ambient_motion(&wide1, &wide2).expect("wide card ambient detected");
        let filt_w = compute_filtered(&before, &wide1, Some(&am_w.mask));
        assert!(filt_w.clusters.is_empty(), "wide sliding card residue must clear out: {:?}", filt_w.clusters);

        // 3. Static dialog WITH text/controls opened right inside a moving region is still kept.
        let mut dlg1 = solid(400, 300, [30, 30, 30]);
        let mut dlg2 = solid(400, 300, [30, 30, 30]);
        paint_rect(&mut dlg1, Region { x: 40, y: 40, w: 320, h: 220 }, [70, 90, 140]);
        paint_rect(&mut dlg2, Region { x: 40, y: 40, w: 320, h: 220 }, [140, 90, 70]);
        // Static dialog box in the middle with high-contrast text stripes.
        for f in [&mut dlg1, &mut dlg2] {
            paint_rect(f, Region { x: 110, y: 90, w: 180, h: 110 }, [240, 240, 240]);
            for row in (105..185).step_by(12) {
                paint_rect(f, Region { x: 125, y: row, w: 140, h: 4 }, [30, 30, 30]);
            }
        }
        let am_d = ambient_motion(&dlg1, &dlg2).expect("background motion detected");
        let filt_d = compute_filtered(&before, &dlg1, Some(&am_d.mask));
        assert_eq!(filt_d.clusters.len(), 1, "static detailed dialog must survive: {:?}", filt_d.clusters);
        assert!(filt_d.primary_popup(400, 300).is_some());
    }

    #[test]
    fn continuous_animation_flags_3d_trails_but_preserves_solid_opaque_popup() {
        // Simulate 50% of a 400x300 frame animating continuously between quiet frames.
        let before = solid(400, 300, [20, 20, 20]);
        let mut after1 = before.clone();
        paint_rect(&mut after1, Region { x: 0, y: 0, w: 400, h: 160 }, [80, 120, 160]);
        let mut after2 = before.clone();
        paint_rect(&mut after2, Region { x: 0, y: 8, w: 400, h: 160 }, [160, 120, 80]);

        let am = ambient_motion(&after1, &after2).expect("fullscreen motion");
        assert!(am.moved_ratio >= 0.45, "moved_ratio={}", am.moved_ratio);

        // Thin sparse trail noise outside the mask -> continuous animation.
        let mut trail_frame = after1.clone();
        paint_rect(&mut trail_frame, Region { x: 40, y: 210, w: 32, h: 16 }, [120, 120, 120]);
        let trail_diff = compute_filtered(&before, &trail_frame, Some(&am.mask));
        assert!(is_continuous_animation(am.moved_ratio, &trail_diff, 400, 300));

        // Solid opaque static modal dialog opened over the lower half -> NOT drowned out.
        let mut popup_frame = after1.clone();
        paint_rect(&mut popup_frame, Region { x: 100, y: 190, w: 180, h: 90 }, [230, 230, 230]);
        let popup_diff = compute_filtered(&before, &popup_frame, Some(&am.mask));
        assert!(!is_continuous_animation(am.moved_ratio, &popup_diff, 400, 300));
    }

    fn paint_outline(f: &mut Frame, r: Region, thickness: u32, bgr: [u8; 3]) {
        paint_rect(f, Region { x: r.x, y: r.y, w: r.w, h: thickness }, bgr);
        paint_rect(f, Region { x: r.x, y: r.y + r.h.saturating_sub(thickness), w: r.w, h: thickness }, bgr);
        paint_rect(f, Region { x: r.x, y: r.y, w: thickness, h: r.h }, bgr);
        paint_rect(f, Region { x: r.x + r.w.saturating_sub(thickness), y: r.y, w: thickness, h: r.h }, bgr);
    }

    #[test]
    fn panel_focus_outline_merged_with_dropdown_isolates_dense_menu() {
        // Reproduces live Blender 5.3.0 "Object" dropdown: clicking the header draws a 1px focus
        // outline around the huge 3D Viewport AND opens a dense dropdown touching its top edge.
        let before = solid(1600, 900, [61, 61, 61]);
        let mut after = before.clone();
        paint_outline(&mut after, Region { x: 0, y: 24, w: 1580, h: 780 }, 1, [140, 140, 140]);
        paint_rect(&mut after, Region { x: 260, y: 32, w: 220, h: 420 }, [24, 24, 24]);

        let d = compute(&before, &after);
        let p = d.primary_popup(1600, 900).expect("dense dropdown must be isolated from viewport outline");
        assert!(p.region.x >= 248 && p.region.x <= 268, "got {:?}", p.region);
        assert!(p.region.w >= 216 && p.region.w <= 248, "got {:?}", p.region);
        assert!(p.region.h >= 416 && p.region.h <= 448, "got {:?}", p.region);
        assert!(p.fill_ratio >= 0.70, "fill_ratio={}", p.fill_ratio);
    }

    #[test]
    fn hollow_outline_without_dense_popup_does_not_invent_core() {
        let before = solid(1600, 900, [61, 61, 61]);
        let mut after = before.clone();
        paint_outline(&mut after, Region { x: 0, y: 24, w: 1580, h: 780 }, 2, [140, 140, 140]);

        let d = compute(&before, &after);
        assert_eq!(d.clusters.len(), 1);
        assert!(d.primary_popup(1600, 900).is_none(), "pure outline must stay non-ocr-worthy: {:?}", d.clusters);
    }

    #[test]
    fn two_px_outline_with_dropdown_and_ambient_playhead_isolates_dropdown() {
        // Blender 24-FPS timeline playhead moving right against the bottom of the 2px viewport outline
        // while a dense dropdown opens from the top header.
        let before = solid(1600, 900, [61, 61, 61]);
        let mut after1 = before.clone();
        paint_outline(&mut after1, Region { x: 0, y: 24, w: 1580, h: 780 }, 2, [140, 140, 140]);
        paint_rect(&mut after1, Region { x: 260, y: 32, w: 220, h: 420 }, [24, 24, 24]);
        paint_rect(&mut after1, Region { x: 400, y: 804, w: 16, h: 80 }, [220, 110, 60]);

        let mut after2 = after1.clone();
        paint_rect(&mut after2, Region { x: 400, y: 804, w: 16, h: 80 }, [61, 61, 61]);
        paint_rect(&mut after2, Region { x: 424, y: 804, w: 16, h: 80 }, [220, 110, 60]);

        let am = ambient_motion(&after1, &after2).expect("playhead motion detected");
        let filt = compute_filtered(&before, &after1, Some(&am.mask));
        let p = filt.primary_popup(1600, 900).expect("dropdown survives both outline and ambient playhead");
        assert!(p.region.w >= 216 && p.region.w <= 248, "got {:?}", p.region);
        assert!(p.region.h >= 416 && p.region.h <= 448, "got {:?}", p.region);
    }
}
