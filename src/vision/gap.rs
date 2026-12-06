//! Lightweight classical 1D horizontal edge-template matcher for 2D jigsaw puzzle CAPTCHAs.
//! Emits an advisory `GapHint` only when a distinct left-side piece silhouette matches a sharp,
//! unambiguous cutout peak along the same horizontal band; returns `None` on grids, 3D rotations,
//! and semantic challenges so it never misleads the model.

use super::Region;
use crate::engine::Frame;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GapHint {
    pub piece_x: u32,
    pub slot_x: u32,
    pub dx: i32,
    pub confidence: f32,
}

/// Detect a likely horizontal 2D jigsaw puzzle gap inside `r` of `frame` (with top-left at `origin`
/// in target physical pixels). Runs in ~1-3 ms on CPU with zero external dependencies.
pub fn detect_puzzle_gap(frame: &Frame, r: Region, origin: (u32, u32)) -> Option<GapHint> {
    let need = (frame.width as usize).saturating_mul(frame.height as usize).saturating_mul(4);
    if frame.width == 0 || frame.height == 0 || frame.bgra.len() < need {
        return None;
    }
    let cr = r.clamp(frame)?;
    // 2D jigsaw sliders are landscape canvases (typically ~260-420 x 140-260 px).
    if cr.w < 180 || cr.h < 90 || cr.w * 10 < cr.h * 11 {
        return None;
    }

    // Downscale to <= 320 px wide so Sobel + NCC always finishes in ~1-3 ms.
    let scale = if cr.w > 320 { cr.w as f64 / 320.0 } else { 1.0 };
    let w = ((cr.w as f64 / scale).round() as usize).max(1);
    let h = ((cr.h as f64 / scale).round() as usize).max(1);
    if w < 120 || h < 60 {
        return None;
    }

    let stride = frame.width as usize * 4;
    let mut gray = vec![0.0f32; w * h];
    for y in 0..h {
        let sy = (cr.y + ((y as f64 * scale).floor() as u32)).min(frame.height - 1) as usize;
        let row = sy * stride;
        for x in 0..w {
            let sx = (cr.x + ((x as f64 * scale).floor() as u32)).min(frame.width - 1) as usize;
            let i = row + sx * 4;
            let b = frame.bgra[i] as f32;
            let g = frame.bgra[i + 1] as f32;
            let r_ch = frame.bgra[i + 2] as f32;
            gray[y * w + x] = 0.299 * r_ch + 0.587 * g + 0.114 * b;
        }
    }

    // Sobel edge magnitude G(x, y).
    let mut grad = vec![0.0f32; w * h];
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let p = |dx: isize, dy: isize| gray[((y as isize + dy) as usize) * w + ((x as isize + dx) as usize)];
            let gx = -p(-1, -1) + p(1, -1) - 2.0 * p(-1, 0) + 2.0 * p(1, 0) - p(-1, 1) + p(1, 1);
            let gy = -p(-1, -1) - 2.0 * p(0, -1) - p(1, -1) + p(-1, 1) + 2.0 * p(0, 1) + p(1, 1);
            grad[y * w + x] = (gx * gx + gy * gy).sqrt();
        }
    }

    // Locate the movable puzzle piece in the left 36% band (skipping outer modal border and bottom
    // slider track) across four typical puzzle-piece sizes (10%..18.5% of crop width, covering
    // both tight canvas crops and padded DOM modals).
    let margin_x = (w as f64 * 0.05).round() as usize;
    let margin_y = (h as f64 * 0.05).round() as usize;
    let left_end = (w as f64 * 0.36).round() as usize;
    let y_limit = ((h as f64 * 0.72).round() as usize).min(h.saturating_sub(4));
    let sizes = [
        ((w as f64 * 0.10).round() as usize).clamp(20, 48),
        ((w as f64 * 0.125).round() as usize).clamp(24, 54),
        ((w as f64 * 0.155).round() as usize).clamp(28, 62),
        ((w as f64 * 0.185).round() as usize).clamp(34, 68),
    ];

    let mut best_candidate: Option<(GapHint, f32)> = None;
    for &box_sz in &sizes {
        if left_end <= margin_x + box_sz / 2 + 4 || w <= box_sz * 2 + 12 || y_limit <= margin_y + box_sz + 4 {
            continue;
        }
        // Score all 4 sides using a 3 px perpendicular tolerance band (handles +-1 px piece size
        // mismatch and 2 px coarse stride) plus edge-coverage fraction (>= 45% per side) so a
        // shifted sub-box that clips only 2 sides of a modal/canvas corner is rejected.
        let ring_score = |px: usize, py: usize| -> f32 {
            let max_y = |x: usize, y: usize| -> f32 {
                let y0 = y.saturating_sub(1);
                let y2 = (y + 1).min(h - 1);
                grad[y0 * w + x].max(grad[y * w + x]).max(grad[y2 * w + x])
            };
            let max_x = |x: usize, y: usize| -> f32 {
                let x0 = x.saturating_sub(1);
                let x2 = (x + 1).min(w - 1);
                let row = y * w;
                grad[row + x0].max(grad[row + x]).max(grad[row + x2])
            };
            let (mut top, mut bot, mut left, mut right) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            let (mut ct, mut cb, mut cl, mut cr_cnt) = (0usize, 0usize, 0usize, 0usize);
            let mut exact_sum = 0.0f32;
            let by = py + box_sz - 1;
            let rx = px + box_sz - 1;
            for dx in 0..box_sz {
                let tv = max_y(px + dx, py);
                let bv = max_y(px + dx, by);
                top += tv;
                bot += bv;
                exact_sum += grad[py * w + (px + dx)] + grad[by * w + (px + dx)];
                if tv >= 30.0 {
                    ct += 1;
                }
                if bv >= 30.0 {
                    cb += 1;
                }
            }
            for dy in 0..box_sz {
                let lv = max_x(px, py + dy);
                let rv = max_x(rx, py + dy);
                left += lv;
                right += rv;
                exact_sum += grad[(py + dy) * w + px] + grad[(py + dy) * w + rx];
                if lv >= 30.0 {
                    cl += 1;
                }
                if rv >= 30.0 {
                    cr_cnt += 1;
                }
            }
            let n = box_sz as f32;
            let min_cov = (ct.min(cb).min(cl).min(cr_cnt) as f32) / n;
            if min_cov < 0.45 {
                return 0.0;
            }
            let (t, b, l, r) = (top / n, bot / n, left / n, right / n);
            let min_side = t.min(b).min(l).min(r);
            if min_side < 25.0 {
                return 0.0;
            }
            let exact_mean = exact_sum / (4.0 * n);
            ((t + b + l + r) * 0.25 + min_side * 0.5 + exact_mean * 0.25) * min_cov
        };

        let x_max_left = left_end.saturating_sub(box_sz / 2).min(w - box_sz - 2);
        let y_max = y_limit.saturating_sub(box_sz);
        // Collect top 4 spatially distinct piece candidates so a stray UI icon/corner never masks the piece.
        let mut raw_peaks: Vec<(usize, usize, f32)> = Vec::new();
        let mut py = margin_y.max(2);
        while py <= y_max {
            let mut px = margin_x.max(2);
            while px <= x_max_left {
                let score = ring_score(px, py);
                if score >= 45.0 {
                    raw_peaks.push((px, py, score));
                }
                px += 2;
            }
            py += 2;
        }
        raw_peaks.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut peaks: Vec<(usize, usize, f32)> = Vec::new();
        let min_sep = (box_sz / 2).max(8);
        for (cpx, cpy, _) in raw_peaks {
            if peaks.iter().any(|&(ex, ey, _)| ex.abs_diff(cpx) < min_sep && ey.abs_diff(cpy) < min_sep) {
                continue;
            }
            let mut refined = (cpx, cpy, ring_score(cpx, cpy));
            for ry in cpy.saturating_sub(2).max(2)..=(cpy + 2).min(y_max) {
                for rx in cpx.saturating_sub(2).max(2)..=(cpx + 2).min(x_max_left) {
                    let s = ring_score(rx, ry);
                    if s > refined.2 {
                        refined = (rx, ry, s);
                    }
                }
            }
            if refined.2 >= 45.0 {
                peaks.push(refined);
                if peaks.len() >= 4 {
                    break;
                }
            }
        }

        let tw = box_sz;
        let th = box_sz;
        let n_pix = (tw * th) as f32;
        let mut tmpl = vec![0.0f32; tw * th];
        for (px, py, piece_edge) in peaks {
            let mut t_sum = 0.0f32;
            let mut piece_luma = 0.0f32;
            for dy in 0..th {
                for dx in 0..tw {
                    let v = grad[(py + dy) * w + (px + dx)];
                    tmpl[dy * tw + dx] = v;
                    t_sum += v;
                    piece_luma += gray[(py + dy) * w + (px + dx)];
                }
            }
            let t_mean = t_sum / n_pix;
            let piece_luma_mean = piece_luma / n_pix;
            let mut t_var = 0.0f32;
            for v in &mut tmpl {
                *v -= t_mean;
                t_var += *v * *v;
            }
            let t_norm = t_var.sqrt();
            if t_norm < 1e-3 {
                continue;
            }

            // Slide horizontally along the exact same y band [py..py+th] across the right side.
            let search_start = (px + tw + 6).min(w);
            let search_end = w.saturating_sub(tw + margin_x.max(2));
            if search_start >= search_end {
                continue;
            }
            let mut scores: Vec<(usize, f32, f32)> = Vec::with_capacity(search_end - search_start + 1);
            for sx in search_start..=search_end {
                let mut s_sum = 0.0f32;
                let mut l_sum = 0.0f32;
                for dy in 0..th {
                    let row = (py + dy) * w + sx;
                    for dx in 0..tw {
                        s_sum += grad[row + dx];
                        l_sum += gray[row + dx];
                    }
                }
                let s_mean = s_sum / n_pix;
                let mut dot = 0.0f32;
                let mut s_var = 0.0f32;
                for dy in 0..th {
                    let row = (py + dy) * w + sx;
                    let trow = dy * tw;
                    for dx in 0..tw {
                        let d = grad[row + dx] - s_mean;
                        dot += tmpl[trow + dx] * d;
                        s_var += d * d;
                    }
                }
                let denom = t_norm * s_var.sqrt();
                let ncc = if denom > 1e-3 { dot / denom } else { 0.0 };
                let darker_bonus = if l_sum / n_pix + 12.0 < piece_luma_mean { 0.06 } else { 0.0 };
                scores.push((sx, ncc, ncc + darker_bonus));
            }

            let Some((best_x, best_ncc, best_score)) = scores.iter().copied().max_by(|a, b| a.2.total_cmp(&b.2)) else {
                continue;
            };
            let sep = (tw / 2).max(10);
            let second_score = scores
                .iter()
                .filter(|(x, _, _)| x.abs_diff(best_x) >= sep)
                .map(|(_, _, sc)| *sc)
                .fold(0.0f32, f32::max);

            let sharp = if second_score > 0.05 { best_score / second_score >= 1.35 } else { best_ncc >= 0.45 };
            if best_ncc < 0.35 || !sharp {
                continue;
            }

            let piece_cx = origin.0 + cr.x + ((px as f64 + tw as f64 * 0.5) * scale).round() as u32;
            let slot_cx = origin.0 + cr.x + ((best_x as f64 + tw as f64 * 0.5) * scale).round() as u32;
            let dx = slot_cx as i32 - piece_cx as i32;
            if dx.abs() < 16 {
                continue;
            }
            let hint = GapHint { piece_x: piece_cx, slot_x: slot_cx, dx, confidence: best_ncc.clamp(0.0, 1.0) };
            let rank = best_score + (piece_edge / 2000.0).min(0.2);
            if best_candidate.is_none_or(|(_, sc)| rank > sc) {
                best_candidate = Some((hint, rank));
            }
        }
    }
    best_candidate.map(|(h, _)| h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_puzzle(w: u32, h: u32, piece_x: u32, slot_x: u32, py: u32, sz: u32) -> Frame {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        // Smooth sky/landscape gradient background.
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let r = (90 + (x * 80 / w)) as u8;
                let g = (130 + (y * 60 / h)) as u8;
                let b = (170 - (y * 50 / h)) as u8;
                bgra[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        let draw_box = |buf: &mut [u8], bx: u32, by: u32, fill: [u8; 3], border: [u8; 3]| {
            for dy in 0..sz {
                for dx in 0..sz {
                    let x = bx + dx;
                    let y = by + dy;
                    if x >= w || y >= h {
                        continue;
                    }
                    let edge = dx < 2 || dx + 2 >= sz || dy < 2 || dy + 2 >= sz;
                    let c = if edge { border } else { fill };
                    let i = ((y * w + x) * 4) as usize;
                    buf[i] = c[2];
                    buf[i + 1] = c[1];
                    buf[i + 2] = c[0];
                    buf[i + 3] = 255;
                }
            }
        };
        // Floating bright piece on left + darkened matching cutout hole on right.
        draw_box(&mut bgra, piece_x, py, [215, 220, 225], [250, 250, 250]);
        draw_box(&mut bgra, slot_x, py, [45, 50, 55], [20, 20, 20]);
        Frame { width: w, height: h, bgra }
    }

    #[test]
    fn detects_synthetic_jigsaw_gap_within_tolerance() {
        let f = synthetic_puzzle(320, 180, 18, 178, 48, 48);
        let hint = detect_puzzle_gap(&f, Region { x: 0, y: 0, w: 320, h: 180 }, (100, 200)).expect("should detect puzzle gap");
        assert!((hint.dx - 160).abs() <= 4, "expected dx ~160, got {hint:?}");
        assert!((hint.slot_x as i32 - (100 + 178 + 24)).abs() <= 4, "bad slot_x: {hint:?}");
        assert!(hint.confidence >= 0.35);

        // Realistic padded modal crop (418x310) with outer modal border + bottom slider track.
        let mut padded = vec![255u8; 418 * 310 * 4];
        for y in 0..180u32 {
            for x in 0..320u32 {
                let si = ((y * 320 + x) * 4) as usize;
                let di = (((y + 38) * 418 + (x + 38)) * 4) as usize;
                padded[di..di + 4].copy_from_slice(&f.bgra[si..si + 4]);
            }
        }
        // Bottom slider bar inside the padded modal.
        for y in 226..262u32 {
            for x in 38..358u32 {
                let di = ((y * 418 + x) * 4) as usize;
                padded[di..di + 4].copy_from_slice(&[230, 230, 230, 255]);
            }
        }
        let pf = Frame { width: 418, height: 310, bgra: padded };
        let phint = detect_puzzle_gap(&pf, Region { x: 0, y: 0, w: 418, h: 310 }, (90, 60)).expect("should detect gap inside padded modal");
        assert!((phint.dx - 160).abs() <= 5, "padded modal dx={phint:?}");
    }

    #[test]
    fn returns_none_on_smooth_or_non_puzzle_images() {
        // Uniform gradient / no cutout.
        let mut bgra = vec![0u8; 320 * 180 * 4];
        for y in 0..180u32 {
            for x in 0..320u32 {
                let i = ((y * 320 + x) * 4) as usize;
                bgra[i..i + 4].copy_from_slice(&[(x % 255) as u8, (y % 255) as u8, 128, 255]);
            }
        }
        let f = Frame { width: 320, height: 180, bgra };
        assert_eq!(detect_puzzle_gap(&f, Region { x: 0, y: 0, w: 320, h: 180 }, (0, 0)), None);

        // Square photo grid (not a landscape slider) -> rejected immediately.
        let sq = Frame { width: 300, height: 300, bgra: vec![120; 300 * 300 * 4] };
        assert_eq!(detect_puzzle_gap(&sq, Region { x: 0, y: 0, w: 300, h: 300 }, (0, 0)), None);
    }
}
