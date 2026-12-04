//! Fast UI box finder on raw pixels: gradients, gap closing, connected components, containment
//! cleanup. No model, no GPU; a few milliseconds on a 1080p window in release builds.

use super::Region;
use crate::engine::Frame;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxPx {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl BoxPx {
    pub fn center(&self) -> (u32, u32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    fn contains(&self, o: &BoxPx) -> bool {
        o.x >= self.x && o.y >= self.y && o.x + o.w <= self.x + self.w && o.y + o.h <= self.y + self.h
    }

    fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
}

/// Grayscale of a region, downscaled by `s` (box filter).
fn gray(frame: &Frame, r: Region, s: u32) -> (Vec<u8>, u32, u32) {
    let (w, h) = (r.w / s, r.h / s);
    let stride = frame.width as usize * 4;
    let mut g = vec![0u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0u32;
            for dy in 0..s {
                let row = (r.y + y * s + dy) as usize * stride;
                for dx in 0..s {
                    let i = row + (r.x + x * s + dx) as usize * 4;
                    let (b, gg, rr) = (frame.bgra[i] as u32, frame.bgra[i + 1] as u32, frame.bgra[i + 2] as u32);
                    acc += (rr * 77 + gg * 150 + b * 29) >> 8;
                }
            }
            g[(y * w + x) as usize] = (acc / (s * s)) as u8;
        }
    }
    (g, w, h)
}

fn edges(g: &[u8], w: u32, h: u32, t: u8) -> Vec<u8> {
    let mut e = vec![0u8; g.len()];
    let (w, h) = (w as usize, h as usize);
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let i = y * w + x;
            let gx = (g[i + 1] as i16 - g[i - 1] as i16).unsigned_abs();
            let gy = (g[i + w] as i16 - g[i - w] as i16).unsigned_abs();
            if gx.max(gy) > t as u16 {
                e[i] = 1;
            }
        }
    }
    e
}

/// Dilate with a (2rx+1)x(2ry+1) rectangle, separably.
fn dilate(m: &[u8], w: u32, h: u32, rx: usize, ry: usize) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut tmp = vec![0u8; m.len()];
    // Prefix sums per row and per column: linear in pixels whatever the radius.
    let mut count = vec![0u32; w + 1];
    for y in 0..h {
        let row = &m[y * w..(y + 1) * w];
        for x in 0..w {
            count[x + 1] = count[x] + row[x] as u32;
        }
        for x in 0..w {
            let lo = x.saturating_sub(rx);
            let hi = (x + rx + 1).min(w);
            if count[hi] > count[lo] {
                tmp[y * w + x] = 1;
            }
        }
    }
    let mut out = vec![0u8; m.len()];
    let mut col = vec![0u32; h + 1];
    for x in 0..w {
        for y in 0..h {
            col[y + 1] = col[y] + tmp[y * w + x] as u32;
        }
        for y in 0..h {
            let lo = y.saturating_sub(ry);
            let hi = (y + ry + 1).min(h);
            if col[hi] > col[lo] {
                out[y * w + x] = 1;
            }
        }
    }
    out
}

/// Bounding boxes of 4-connected components with at least `min_px` pixels.
fn components(m: &[u8], w: u32, h: u32, min_px: u32) -> Vec<BoxPx> {
    let (w, h) = (w as usize, h as usize);
    let mut seen = vec![false; m.len()];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for start in 0..m.len() {
        if m[start] == 0 || seen[start] {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        let (mut x0, mut y0, mut x1, mut y1, mut n) = (usize::MAX, usize::MAX, 0usize, 0usize, 0u32);
        while let Some(i) = stack.pop() {
            let (x, y) = (i % w, i / w);
            n += 1;
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
            let mut push = |j: usize| {
                if m[j] != 0 && !seen[j] {
                    seen[j] = true;
                    stack.push(j);
                }
            };
            if x > 0 {
                push(i - 1);
            }
            if x + 1 < w {
                push(i + 1);
            }
            if y > 0 {
                push(i - w);
            }
            if y + 1 < h {
                push(i + w);
            }
        }
        if n >= min_px {
            out.push(BoxPx { x: x0 as u32, y: y0 as u32, w: (x1 - x0 + 1) as u32, h: (y1 - y0 + 1) as u32 });
        }
    }
    out
}

pub const MAX_BOXES: usize = 150;

/// A thin horizontal or vertical rule (a separator line), not a box.
fn is_rule_line(b: &BoxPx) -> bool {
    (b.h <= 4 && b.w > 60) || (b.w <= 4 && b.h > 60)
}

/// Find UI-like boxes in a region; coordinates are in frame pixels.
pub fn boxes(frame: &Frame, r: Region) -> Vec<BoxPx> {
    if r.w < 8 || r.h < 8 {
        return Vec::new();
    }
    let s = if r.w.max(r.h) > 1600 { 2 } else { 1 };
    let (g, w, h) = gray(frame, r, s);
    let e = edges(&g, w, h, 20);
    let d = dilate(&e, w, h, 3, 1);
    let region_area = w as u64 * h as u64;
    let mut found: Vec<BoxPx> = components(&d, w, h, 12)
        .into_iter()
        .filter(|b| b.w >= 6 && b.h >= 6)
        .filter(|b| !is_rule_line(b))
        .filter(|b| b.area() * 10 <= region_area * 4)
        .collect();
    // Big containers (panels, cards) hide their content: drop them when they hold several boxes.
    let containers: Vec<usize> = (0..found.len())
        .filter(|&i| {
            let c = &found[i];
            c.area() * 100 >= region_area * 4 && found.iter().filter(|o| *o != c && c.contains(o)).count() >= 3
        })
        .collect();
    let mut keep = vec![true; found.len()];
    for &i in &containers {
        keep[i] = false;
    }
    // Inside a kept box (a button outline), the label is part of it.
    for i in 0..found.len() {
        if !keep[i] {
            continue;
        }
        for j in 0..found.len() {
            if i != j && keep[j] && found[i].contains(&found[j]) && found[i] != found[j] {
                keep[j] = false;
            }
        }
    }
    let mut out: Vec<BoxPx> = found
        .drain(..)
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(b, _)| BoxPx { x: r.x + b.x * s, y: r.y + b.y * s, w: b.w * s, h: b.h * s })
        .collect();
    out.sort_by_key(|b| (b.y / 8, b.x));
    out.truncate(MAX_BOXES);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(w: u32, h: u32) -> Frame {
        Frame { width: w, height: h, bgra: vec![240; (w * h * 4) as usize] }
    }

    fn rect(f: &mut Frame, x: u32, y: u32, w: u32, h: u32, v: u8, filled: bool) {
        for yy in y..y + h {
            for xx in x..x + w {
                let border = xx == x || yy == y || xx == x + w - 1 || yy == y + h - 1;
                if filled || border {
                    let i = ((yy * f.width + xx) * 4) as usize;
                    f.bgra[i..i + 3].copy_from_slice(&[v, v, v]);
                }
            }
        }
    }

    #[test]
    fn finds_two_buttons_with_labels_as_two_boxes() {
        let mut f = canvas(400, 200);
        rect(&mut f, 40, 50, 100, 30, 60, false);
        rect(&mut f, 60, 60, 40, 8, 30, true); // label inside
        rect(&mut f, 220, 50, 120, 30, 60, false);
        rect(&mut f, 240, 60, 60, 8, 30, true);
        let b = boxes(&f, Region { x: 0, y: 0, w: 400, h: 200 });
        assert_eq!(b.len(), 2, "{b:?}");
        let (cx, cy) = b[0].center();
        assert!((80..100).contains(&cx) && (60..72).contains(&cy), "{:?}", b[0]);
        assert!(b[1].x >= 210 && b[1].x <= 225, "{:?}", b[1]);
    }

    #[test]
    fn region_offsets_are_applied() {
        let mut f = canvas(400, 200);
        rect(&mut f, 220, 50, 120, 30, 60, false);
        let b = boxes(&f, Region { x: 200, y: 20, w: 200, h: 150 });
        assert_eq!(b.len(), 1);
        assert!(b[0].x >= 215 && b[0].x <= 222, "{:?}", b[0]);
    }

    #[test]
    fn blank_area_has_no_boxes() {
        let f = canvas(300, 300);
        assert!(boxes(&f, Region { x: 0, y: 0, w: 300, h: 300 }).is_empty());
    }
}
