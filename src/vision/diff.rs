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

/// Detect tiles exhibiting continuous ambient motion (e.g. 60-FPS viewport animation, video
/// playback, DAW/timeline playhead) between two quiet frames captured with zero input. Dilates by
/// 1 tile in every direction so moving playheads and particles are cleanly excluded.
pub fn ambient_motion_tiles(f1: &Frame, f2: &Frame) -> Option<Vec<bool>> {
    if f1.width == 0 || f1.height == 0 || f1.width != f2.width || f1.height != f2.height {
        return None;
    }
    let (w, h) = (f1.width, f1.height);
    let stride = w as usize * 4;
    let tx_count = w.div_ceil(TILE) as usize;
    let ty_count = h.div_ceil(TILE) as usize;
    let mut raw = vec![false; tx_count * ty_count];
    let mut any = false;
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
                any = true;
            }
        }
    }
    if !any {
        return None;
    }
    // Dilate by 1 tile (8px margin) so a sweeping playhead or drifting particles stay masked.
    let mut mask = vec![false; tx_count * ty_count];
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
    Some(mask)
}

/// Compare two frames of the same window and return distinct connected dirty clusters and zones.
pub fn compute(before: &Frame, after: &Frame) -> PixelDiff {
    compute_filtered(before, after, None)
}

/// Compare two frames while optionally subtracting an `ambient_motion_tiles` mask so static UI
/// changes (popups, menus, dialogs) stand out cleanly over continuously animating viewports.
pub fn compute_filtered(before: &Frame, after: &Frame, exclude_tiles: Option<&[bool]>) -> PixelDiff {
    let total_pixels = (after.width as usize).saturating_mul(after.height as usize);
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
    let zones = detect_zones(after);
    if before.width != after.width || before.height != after.height {
        let full = Region { x: 0, y: 0, w: after.width, h: after.height };
        let znames = zones.iter().map(|z| z.name).collect();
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
    let stride = w as usize * 4;
    let tx_count = w.div_ceil(TILE) as usize;
    let ty_count = h.div_ceil(TILE) as usize;
    let mut tile_counts = vec![0u16; tx_count * ty_count];
    let mut changed_pixels = 0usize;

    for ty in 0..ty_count {
        let y0 = ty as u32 * TILE;
        let y1 = (y0 + TILE).min(h);
        for tx in 0..tx_count {
            let tidx = ty * tx_count + tx;
            if exclude_tiles.is_some_and(|m| m.get(tidx).copied().unwrap_or(false)) {
                continue;
            }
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
                tile_counts[tidx] = tc as u16;
                changed_pixels += tc as usize;
            }
        }
    }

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

    // BFS connected-component clustering over dirty tiles with small bridge radius so distant
    // unrelated changes (e.g. inspector slider + bottom-left status log) stay separate tight rects.
    let mut visited = vec![false; tx_count * ty_count];
    let mut clusters = Vec::new();
    let mut queue = VecDeque::new();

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
            while let Some((cx, cy)) = queue.pop_front() {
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
            let zone = zone_of_point(&zones, rx as f64 + region.w as f64 / 2.0, ry as f64 + region.h as f64 / 2.0);
            clusters.push(DirtyCluster { region, changed_pixels: c_px, fill_ratio, zone });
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
    for z in &zones {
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
    let changed_pct = (changed_pixels as f32 * 100.0) / (total_pixels.max(1) as f32);

    PixelDiff { changed_pixels, total_pixels, changed_pct, dirty_rect, clusters, changed_zones }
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
}
