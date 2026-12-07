//! Pull-based local visual grounding over word-level OCR boxes.
//!
//! Resolves intent-level names (`"Scripting"`, `"Layout"`, `"top_bar:Render"`, `"Geometry Nodes"`)
//! to exact sub-line pixel centroids locally inside the engine without dumping raw OCR walls into
//! the LLM context. Handles merged menu-bar lines (`"Layout Modeling Sculpting"`), dark-theme
//! kerning splits (`"Ren d er"` -> `"Render"`), and strips leading/trailing icon punctuation.

use super::ocr::{Line, Word};

#[derive(Clone, Debug, PartialEq)]
pub struct OcrHit {
    pub text: String,
    pub cx: f64,
    pub cy: f64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub score: f64,
}

/// Parse an optional spatial zone prefix on a label query (`"top_bar:Render"`, `"right_panel:Samples"`,
/// `"popup:Mesh"`, `"main:Cube"`, `"left_panel:..."`, `"bottom_bar:..."`).
pub fn parse_zone_prefix(query: &str) -> (Option<&'static str>, &str) {
    let trimmed = query.trim();
    let Some((prefix, rest)) = trimmed.split_once(':') else {
        return (None, trimmed);
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return (None, trimmed);
    }
    let zone = match prefix.trim().to_ascii_lowercase().as_str() {
        "top" | "top_bar" | "topbar" | "menu" => Some("top_bar"),
        "left" | "left_panel" | "left_bar" => Some("left_panel"),
        "main" | "center" | "viewport" | "canvas" => Some("main"),
        "right" | "right_panel" | "inspector" => Some("right_panel"),
        "bottom" | "bottom_bar" | "status" => Some("bottom_bar"),
        "popup" | "dirty" => Some("popup"),
        _ => None,
    };
    match zone {
        Some(z) => (Some(z), rest),
        None => (None, trimmed),
    }
}

fn strip_ellipsis(s: &str) -> &str {
    let mut t = s.trim();
    loop {
        if let Some(r) = t.strip_suffix('…') {
            t = r.trim_end();
        } else if let Some(r) = t.strip_suffix("...") {
            t = r.trim_end();
        } else {
            break;
        }
    }
    t
}

fn has_alnum(s: &str) -> bool {
    s.chars().any(char::is_alphanumeric)
}

fn words_of(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn compact_alnum(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Normalize frequent dark-theme small-font OCR confusions (`rn`->`m`, `0`->`o`, `1`->`l`).
fn ocr_norm(s: &str) -> String {
    compact_alnum(s).replace("rn", "m").replace('0', "o").replace('1', "l")
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

fn score_candidate(q_words: &[String], q_compact: &str, q_norm: &str, cand_words: &[String], cand_compact: &str) -> Option<f64> {
    if q_compact.is_empty() || cand_compact.is_empty() {
        return None;
    }
    if cand_words == q_words {
        return Some(1.0);
    }
    if cand_compact == q_compact {
        return Some(0.97);
    }
    let c_norm = ocr_norm(cand_compact);
    if c_norm == q_norm && q_norm.len() >= 3 {
        return Some(0.94);
    }
    let qc: Vec<char> = q_norm.chars().collect();
    let cc: Vec<char> = c_norm.chars().collect();
    if qc.len() >= 5 && cc.len().abs_diff(qc.len()) <= 1 && edit_distance(&qc, &cc) <= 1 {
        return Some(0.88);
    }
    if q_compact.len() >= 4 && cand_compact.contains(q_compact) && cand_compact.len() <= q_compact.len() + 4 {
        return Some(0.80);
    }
    None
}

fn union_words(ws: &[Word]) -> (f64, f64, f64, f64, String) {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut text = String::new();
    for (idx, w) in ws.iter().enumerate() {
        if idx > 0 {
            text.push(' ');
        }
        text.push_str(&w.text);
        x0 = x0.min(w.x);
        y0 = y0.min(w.y);
        x1 = x1.max(w.x + w.w);
        y1 = y1.max(w.y + w.h);
    }
    (x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0), text)
}

/// True when the slice `line.words[i..=j]` is not tightly attached to an adjacent alphanumeric word
/// (e.g. standalone `"Render"` menu tab vs `"Render"` inside `"Render Engine"`).
fn is_standalone_slice(words: &[Word], i: usize, j: usize) -> bool {
    let avg_h = words[i..=j].iter().map(|w| w.h).sum::<f64>() / (j - i + 1) as f64;
    let tight = (avg_h * 0.9).max(8.0);
    let left_attached = i > 0
        && has_alnum(&words[i - 1].text)
        && words[i - 1].text.chars().filter(|c| c.is_alphanumeric()).count() >= 2
        && (words[i].x - (words[i - 1].x + words[i - 1].w)) <= tight;
    let right_attached = j + 1 < words.len()
        && has_alnum(&words[j + 1].text)
        && words[j + 1].text.chars().filter(|c| c.is_alphanumeric()).count() >= 2
        && (words[j + 1].x - (words[j].x + words[j].w)) <= tight;
    !left_attached && !right_attached
}

/// Find best matching word/phrase bounding boxes for `query` across `lines`.
pub fn find_text(lines: &[Line], query: &str) -> Vec<OcrHit> {
    let q_trimmed = query.trim();
    let q_ellipsis = q_trimmed.ends_with("...") || q_trimmed.ends_with('…');
    let clean = strip_ellipsis(q_trimmed);
    let q_words = words_of(clean);
    let q_compact = compact_alnum(clean);
    if q_compact.is_empty() {
        return Vec::new();
    }
    let q_norm = ocr_norm(clean);
    let max_span = (q_words.len().max(1) + 3).min(8);

    let mut hits: Vec<OcrHit> = Vec::new();
    for line in lines {
        if !line.words.is_empty() {
            let n = line.words.len();
            for i in 0..n {
                // Never begin a match on pure punctuation/icon glyphs like "•", "@", ">".
                if !has_alnum(&line.words[i].text) {
                    continue;
                }
                let end = (i + max_span).min(n);
                for j in i..end {
                    if !has_alnum(&line.words[j].text) {
                        continue;
                    }
                    let slice = &line.words[i..=j];
                    if slice.len() > 1 {
                        let max_gap = slice.windows(2).map(|p| (p[1].x - (p[0].x + p[0].w)).max(0.0)).fold(0.0_f64, f64::max);
                        let avg_h = slice.iter().map(|w| w.h).sum::<f64>() / slice.len() as f64;
                        if max_gap > (avg_h * 2.4).max(28.0) {
                            break;
                        }
                    }
                    let joined: String = slice.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                    let cw = words_of(&joined);
                    let cc = compact_alnum(&joined);
                    if let Some(mut score) = score_candidate(&q_words, &q_compact, &q_norm, &cw, &cc) {
                        if is_standalone_slice(&line.words, i, j) {
                            score += 0.03;
                        }
                        if q_ellipsis && (joined.trim_end().ends_with("...") || joined.trim_end().ends_with('…')) {
                            score += 0.07;
                        }
                        let (x, y, w, h, text) = union_words(slice);
                        hits.push(OcrHit { text, cx: x + w / 2.0, cy: y + h / 2.0, x, y, w, h, score });
                    }
                }
            }
        } else {
            let cw = words_of(&line.text);
            let cc = compact_alnum(&line.text);
            if let Some(mut score) = score_candidate(&q_words, &q_compact, &q_norm, &cw, &cc) {
                if q_ellipsis && (line.text.trim_end().ends_with("...") || line.text.trim_end().ends_with('…')) {
                    score += 0.07;
                }
                hits.push(OcrHit {
                    text: line.text.clone(),
                    cx: line.x + line.w / 2.0,
                    cy: line.y + line.h / 2.0,
                    x: line.x,
                    y: line.y,
                    w: line.w,
                    h: line.h,
                    score,
                });
            }
        }
    }

    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.w.total_cmp(&b.w)).then(a.y.total_cmp(&b.y)).then(a.x.total_cmp(&b.x)));

    if let Some(best) = hits.first().map(|h| h.score) {
        let floor = if best >= 0.94 { best - 0.06 } else { best - 0.07 };
        hits.retain(|h| h.score >= floor);
    }

    // Deduplicate overlapping horizontal spans on the same row.
    let mut dedup: Vec<OcrHit> = Vec::new();
    for h in hits {
        let dup = dedup.iter().any(|k| {
            let same_row = (k.cy - h.cy).abs() <= 12.0;
            let horiz_overlap = h.x < k.x + k.w + 4.0 && h.x + h.w + 4.0 > k.x;
            same_row && (horiz_overlap || (k.cx - h.cx).abs() <= 16.0)
        });
        if !dup {
            dedup.push(h);
        }
    }
    dedup
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, x: f64, y: f64, width: f64) -> Word {
        Word { text: text.into(), x, y, w: width, h: 10.0 }
    }

    #[test]
    fn resolves_single_tab_inside_merged_blender_menu_line() {
        let lines = vec![Line {
            text: "Layout Modeling Sculpting".into(),
            x: 270.0,
            y: 9.0,
            w: 176.0,
            h: 11.0,
            words: vec![w("Layout", 270.0, 9.0, 35.0), w("Modeling", 327.0, 9.0, 48.0), w("Sculpting", 396.0, 9.0, 50.0)],
        }];
        let hits = find_text(&lines, "Layout");
        assert_eq!(hits.len(), 1);
        assert!((hits[0].cx - 287.5).abs() < 0.5);
    }

    #[test]
    fn strips_punctuation_prefix_and_avoids_duplicate_span_on_same_word() {
        // Reproduces live F3 popup: "• @ Torus" must NOT create a duplicate hit next to "Torus".
        let lines = vec![Line {
            text: "Mesh* @ Torus".into(),
            x: 760.0,
            y: 438.0,
            w: 100.0,
            h: 10.0,
            words: vec![w("Mesh*", 760.0, 438.0, 34.0), w("@", 800.0, 438.0, 10.0), w("Torus", 815.0, 438.0, 44.0)],
        }];
        let hits = find_text(&lines, "Torus");
        assert_eq!(hits.len(), 1, "hits: {hits:?}");
        assert_eq!(hits[0].text, "Torus");
    }

    #[test]
    fn parses_zone_prefixes_and_prefers_standalone_render_over_render_engine() {
        assert_eq!(parse_zone_prefix("top_bar:Render"), (Some("top_bar"), "Render"));
        assert_eq!(parse_zone_prefix("right_panel:Samples"), (Some("right_panel"), "Samples"));
        assert_eq!(parse_zone_prefix("C:\\temp\\a.txt"), (None, "C:\\temp\\a.txt"));

        let lines = vec![
            Line {
                text: "Ren d er".into(),
                x: 102.0,
                y: 9.0,
                w: 36.0,
                h: 8.0,
                words: vec![w("Ren", 102.0, 9.0, 16.0), w("d", 120.0, 9.0, 6.0), w("er", 128.0, 9.0, 10.0)],
            },
            Line {
                text: "Render Engine".into(),
                x: 1367.0,
                y: 425.0,
                w: 77.0,
                h: 10.0,
                words: vec![w("Render", 1367.0, 425.0, 38.0), w("Engine", 1409.0, 425.0, 35.0)],
            },
        ];
        let hits = find_text(&lines, "Render");
        assert_eq!(hits[0].cx, 120.0, "standalone Render tab should rank #1: {hits:?}");
    }
}
