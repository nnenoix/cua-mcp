//! Answers of `boxes` and `ocr` per target, reused while the target shows the same pixels: an agent
//! often asks again about a screen that has not changed. The key is the whole frame (size and a
//! hash over every pixel), the region and, for OCR, the engines the hint picks; a few frames per
//! target and a few targets are kept, least recently used out first.

use std::collections::VecDeque;
use std::hash::{BuildHasher, RandomState};
use std::sync::Mutex;

use super::Region;
use super::cv::{self, BoxPx};
use super::detect::Detection;
use super::ocr::{self, Line, Script};
use crate::engine::Frame;

/// Frames kept per target.
const PER_TARGET: usize = 4;
/// Targets kept.
const TARGETS: usize = 8;

/// Which reading of the frame a call asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Boxes,
    Ocr,
}

/// What a reading found.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Boxes(Vec<BoxPx>),
    Lines(Vec<Line>),
    Detections(Vec<Detection>),
}

/// Everything a reading depends on: OCR reads the hint only through the engines it picks.
#[derive(Clone, Debug, PartialEq)]
enum Reading {
    Boxes,
    Text(Vec<Script>),
    Detect,
}

#[derive(Clone, Debug, PartialEq)]
struct Key {
    width: u32,
    height: u32,
    pixels: u64,
    region: Region,
    reading: Reading,
}

type Entries = VecDeque<(Key, Found)>;

pub struct FrameCache {
    /// Where the pixel polynomial is evaluated: random per process, so no picture is made to collide.
    point: u64,
    /// Most recently used first, the targets and the entries of each.
    targets: Mutex<VecDeque<(String, Entries)>>,
}

impl Default for FrameCache {
    fn default() -> FrameCache {
        FrameCache::new()
    }
}

impl FrameCache {
    pub fn new() -> FrameCache {
        let seed = RandomState::new().hash_one(0u8);
        FrameCache { point: 2 + seed % (P - 3), targets: Mutex::new(VecDeque::new()) }
    }

    /// What `look` finds in region `r` of target `id`'s frame, and whether it is the earlier answer
    /// for the same pixels.
    pub fn read(&self, id: &str, look: Look, frame: &Frame, r: Region, hint: &str) -> Result<(Found, bool), String> {
        let reading = match look {
            Look::Boxes => Reading::Boxes,
            Look::Ocr => Reading::Text(ocr::wanted(hint)),
        };
        let key = Key { width: frame.width, height: frame.height, pixels: region_pixel_hash(frame, r, self.point), region: r, reading };
        if let Some(found) = self.get(id, &key) {
            return Ok((found, true));
        }
        let found = match look {
            Look::Boxes => Found::Boxes(cv::boxes(frame, r)),
            Look::Ocr => Found::Lines(ocr::recognize(frame, r, hint)?),
        };
        self.put(id, key, found.clone());
        Ok((found, false))
    }

    /// Cached object detections for region `r` of target `id`'s frame.
    pub fn read_detect<F>(&self, id: &str, frame: &Frame, r: Region, compute: F) -> Result<(Vec<Detection>, bool), String>
    where
        F: FnOnce() -> Result<Vec<Detection>, String>,
    {
        let key = Key {
            width: frame.width,
            height: frame.height,
            pixels: region_pixel_hash(frame, r, self.point),
            region: r,
            reading: Reading::Detect,
        };
        if let Some(Found::Detections(found)) = self.get(id, &key) {
            return Ok((found, true));
        }
        let found = compute()?;
        self.put(id, key, Found::Detections(found.clone()));
        Ok((found, false))
    }

    /// Drop what is kept for a target the engine let go of.
    pub fn forget(&self, id: &str) {
        self.targets.lock().unwrap().retain(|(t, _)| t != id);
    }

    fn get(&self, id: &str, key: &Key) -> Option<Found> {
        let mut targets = self.targets.lock().unwrap();
        let entries = to_front(&mut targets, id)?;
        let i = entries.iter().position(|(k, _)| k == key)?;
        let entry = entries.remove(i)?;
        let found = entry.1.clone();
        entries.push_front(entry);
        Some(found)
    }

    fn put(&self, id: &str, key: Key, found: Found) {
        let mut targets = self.targets.lock().unwrap();
        if to_front(&mut targets, id).is_none() {
            targets.push_front((id.to_string(), VecDeque::new()));
            targets.truncate(TARGETS);
        }
        let entries = &mut targets[0].1;
        entries.retain(|(k, _)| *k != key);
        entries.push_front((key, found));
        entries.truncate(PER_TARGET);
    }
}

/// Target `id`'s entries, the target now the most recently used.
fn to_front<'a>(targets: &'a mut VecDeque<(String, Entries)>, id: &str) -> Option<&'a mut Entries> {
    let i = targets.iter().position(|(t, _)| t == id)?;
    let target = targets.remove(i)?;
    targets.push_front(target);
    targets.front_mut().map(|(_, e)| e)
}

/// 2^61 - 1, a prime.
const P: u64 = (1 << 61) - 1;

/// `v` mod P, for v < 2P.
fn reduce(v: u64) -> u64 {
    if v >= P { v - P } else { v }
}

fn mul_mod(a: u64, b: u64) -> u64 {
    let x = u128::from(a) * u128::from(b);
    reduce((x as u64 & P) + (x >> 61) as u64)
}

/// Up to 8 little-endian bytes as a number mod P.
fn word(bytes: &[u8]) -> u64 {
    let mut w = [0u8; 8];
    w[..bytes.len()].copy_from_slice(bytes);
    let v = u64::from_le_bytes(w);
    reduce((v & P) + (v >> 61))
}

fn region_pixel_hash(frame: &Frame, r: Region, point: u64) -> u64 {
    if r.x == 0 && r.y == 0 && r.w == frame.width && r.h == frame.height {
        return pixel_hash(&frame.bgra, point);
    }
    let stride = (frame.width as usize) * 4;
    let x0 = (r.x as usize) * 4;
    let row_bytes = (r.w as usize) * 4;
    let mut h = 0u64;
    for y in r.y..r.y.saturating_add(r.h).min(frame.height) {
        let start = (y as usize) * stride + x0;
        let end = (start + row_bytes).min(frame.bgra.len());
        if start < end {
            let rh = pixel_hash(&frame.bgra[start..end], point);
            h = reduce(mul_mod(h, point) + rh);
        }
    }
    h
}

/// The bytes as a polynomial mod P in 8-byte words, at `point`, in four lanes for speed. Frames
/// that differ in one pixel never collide: a pixel lies in one word and changes it by d or d * 2^32
/// with 0 < |d| < 2^32, which the prime P does not divide.
fn pixel_hash(bytes: &[u8], point: u64) -> u64 {
    let step = mul_mod(mul_mod(point, point), mul_mod(point, point));
    let mut lanes = [0u64; 4];
    let mut blocks = bytes.chunks_exact(32);
    for block in &mut blocks {
        for (lane, w) in lanes.iter_mut().zip(block.chunks_exact(8)) {
            *lane = reduce(mul_mod(*lane, step) + word(w));
        }
    }
    let mut h = 0;
    for v in lanes.into_iter().chain(blocks.remainder().chunks(8).map(word)) {
        h = reduce(mul_mod(h, point) + v);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A light 161x100 frame (its rows do not fill whole hash blocks) with a dark 40x20 button
    /// outline at each of `at`.
    fn screen(at: &[(u32, u32)]) -> Frame {
        let (w, h) = (161u32, 100u32);
        let mut f = Frame { width: w, height: h, bgra: vec![240; (w * h * 4) as usize] };
        for &(x0, y0) in at {
            for y in y0..y0 + 20 {
                for x in x0..x0 + 40 {
                    if x == x0 || y == y0 || x == x0 + 39 || y == y0 + 19 {
                        let i = ((y * w + x) * 4) as usize;
                        f.bgra[i..i + 3].fill(40);
                    }
                }
            }
        }
        f
    }

    fn whole(f: &Frame) -> Region {
        Region { x: 0, y: 0, w: f.width, h: f.height }
    }

    #[test]
    fn the_same_pixels_get_the_earlier_answer() {
        let c = FrameCache::new();
        let f = screen(&[(10, 10), (100, 50)]);
        let (first, cached) = c.read("w1", Look::Boxes, &f, whole(&f), "").unwrap();
        assert!(!cached);
        assert_eq!(first, Found::Boxes(cv::boxes(&f, whole(&f))));
        assert!(matches!(&first, Found::Boxes(b) if !b.is_empty()), "{first:?}");
        let (again, cached) = c.read("w1", Look::Boxes, &f.clone(), whole(&f), "").unwrap();
        assert!(cached, "an identical frame is answered from the cache");
        assert_eq!(again, first);
    }

    #[test]
    fn any_changed_pixel_is_read_anew() {
        let c = FrameCache::new();
        let f = screen(&[(10, 10)]);
        c.read("w1", Look::Boxes, &f, whole(&f), "").unwrap();
        // The first pixel, one in the middle, the last (past the last whole hash block); one bit each.
        for (byte, bit) in [(0, 1), (f.bgra.len() / 2 + 1, 0x80), (f.bgra.len() - 1, 1)] {
            let mut g = f.clone();
            g.bgra[byte] ^= bit;
            let (found, cached) = c.read("w1", Look::Boxes, &g, whole(&g), "").unwrap();
            assert!(!cached, "byte {byte} changed");
            assert_eq!(found, Found::Boxes(cv::boxes(&g, whole(&g))));
        }
    }

    #[test]
    fn the_region_and_the_hints_engines_are_part_of_the_question() {
        let c = FrameCache::new();
        let f = screen(&[(10, 10), (100, 50)]);
        let (left, right) = (Region { x: 0, y: 0, w: 80, h: 100 }, Region { x: 80, y: 0, w: 81, h: 100 });
        let (a, _) = c.read("w1", Look::Boxes, &f, left, "").unwrap();
        assert_eq!(a, Found::Boxes(cv::boxes(&f, left)));
        let (b, cached) = c.read("w1", Look::Boxes, &f, right, "").unwrap();
        assert!(!cached, "another region of the same frame");
        assert_eq!(b, Found::Boxes(cv::boxes(&f, right)));
        assert_ne!(a, b);
        let (a2, cached) = c.read("w1", Look::Boxes, &f, left, "Сохранить").unwrap();
        assert!(cached && a2 == a, "boxes do not read the hint");

        let latin = c.read("w1", Look::Ocr, &f, whole(&f), "Save Open").unwrap();
        assert_eq!(latin, (Found::Lines(ocr::recognize(&f, whole(&f), "Save Open").unwrap()), false));
        assert!(c.read("w1", Look::Ocr, &f, whole(&f), "Quit Help").unwrap().1, "the same engines on the same pixels");
        assert!(!c.read("w1", Look::Ocr, &f, whole(&f), "Сохранить Открыть").unwrap().1, "the hint picks other engines");
    }

    #[test]
    fn a_few_frames_per_target_and_a_few_targets_are_kept() {
        let c = FrameCache::new();
        let frames: Vec<Frame> = (0..=PER_TARGET as u32).map(|i| screen(&[(10 + i * 5, 10)])).collect();
        for f in &frames {
            assert!(!c.read("w1", Look::Boxes, f, whole(f), "").unwrap().1);
        }
        let newest = &frames[PER_TARGET];
        assert!(c.read("w1", Look::Boxes, newest, whole(newest), "").unwrap().1, "the newest frame is kept");
        assert!(!c.read("w1", Look::Boxes, &frames[0], whole(&frames[0]), "").unwrap().1, "the oldest made room");

        let f = &frames[1];
        for t in 0..=TARGETS {
            assert!(!c.read(&format!("t{t}"), Look::Boxes, f, whole(f), "").unwrap().1);
        }
        assert!(c.read(&format!("t{TARGETS}"), Look::Boxes, f, whole(f), "").unwrap().1, "the newest target is kept");
        assert!(!c.read("t0", Look::Boxes, f, whole(f), "").unwrap().1, "the least recently used target made room");
    }

    #[test]
    fn a_forgotten_target_keeps_nothing() {
        let c = FrameCache::new();
        let f = screen(&[(10, 10)]);
        c.read("w1", Look::Boxes, &f, whole(&f), "").unwrap();
        c.read("w2", Look::Boxes, &f, whole(&f), "").unwrap();
        c.forget("w1");
        assert!(!c.read("w1", Look::Boxes, &f, whole(&f), "").unwrap().1);
        assert!(c.read("w2", Look::Boxes, &f, whole(&f), "").unwrap().1, "other targets keep theirs");
    }
}
