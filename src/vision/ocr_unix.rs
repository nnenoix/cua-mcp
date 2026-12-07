//! Unix OCR backed by `tesseract stdin stdout --psm 6 tsv` (encodes crop as PNG in memory; no temp files).

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use super::Region;
use crate::engine::Frame;

const OCR_PIXEL_BUDGET: f64 = 2.0e6;

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub words: Vec<Word>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    Latin,
    Cyrillic,
    Other,
}

pub fn wanted(hint: &str) -> Vec<Script> {
    let (mut latin, mut cyr) = (0usize, 0usize);
    for c in hint.chars() {
        if c.is_ascii_alphabetic() {
            latin += 1;
        } else if ('\u{0400}'..='\u{04FF}').contains(&c) {
            cyr += 1;
        }
    }
    let total = latin + cyr;
    if total >= 3 && cyr * 5 >= total * 4 {
        vec![Script::Cyrillic]
    } else if total >= 3 && latin * 5 >= total * 4 {
        vec![Script::Latin]
    } else {
        vec![Script::Latin, Script::Cyrillic]
    }
}

fn installed_langs() -> &'static [String] {
    static LANGS: OnceLock<Vec<String>> = OnceLock::new();
    LANGS
        .get_or_init(|| {
            let Ok(out) = Command::new("tesseract").arg("--list-langs").output() else {
                return Vec::new();
            };
            let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains(' ') && !l.contains(':'))
                .map(str::to_string)
                .collect()
        })
        .as_slice()
}

fn pick_lang(hint: &str, have: &[String]) -> Option<String> {
    let has = |l: &str| have.iter().any(|x| x == l);
    let want = wanted(hint);
    // Tesseract 5 LSTM supports multi-script recognition in a single pass; keep both eng and rus
    // active whenever both traineddata packs are installed so Cyrillic canvas/image text on a
    // Latin-titled page (or Latin UI on a Cyrillic page) still reads accurately.
    match (want.contains(&Script::Latin), want.contains(&Script::Cyrillic)) {
        (false, true) => match (has("rus"), has("eng")) {
            (true, true) => Some("rus+eng".into()),
            (true, false) => Some("rus".into()),
            (false, true) => Some("eng".into()),
            _ => None,
        },
        _ => match (has("eng"), has("rus")) {
            (true, true) => Some("eng+rus".into()),
            (true, false) => Some("eng".into()),
            (false, true) => Some("rus".into()),
            _ => None,
        },
    }
}

fn resample_rgb(frame: &Frame, r: Region, w: u32, h: u32) -> Vec<u8> {
    let stride = frame.width as usize * 4;
    if w == r.w && h == r.h {
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for y in r.y..r.y + r.h {
            let row = (y as usize) * stride;
            for x in r.x..r.x + r.w {
                let i = row + (x as usize) * 4;
                rgb.push(frame.bgra[i + 2]);
                rgb.push(frame.bgra[i + 1]);
                rgb.push(frame.bgra[i]);
            }
        }
        return rgb;
    }
    let mut rgb = vec![0u8; (w as usize) * (h as usize) * 3];
    let (sx, sy) = (r.w as f64 / w as f64, r.h as f64 / h as f64);
    let (maxx, maxy) = ((r.x + r.w).min(frame.width) - 1, (r.y + r.h).min(frame.height) - 1);
    for y in 0..h {
        let fy = (r.y as f64 + (y as f64 + 0.5) * sy - 0.5).max(r.y as f64);
        let y0 = (fy as u32).min(maxy);
        let y1 = (y0 + 1).min(maxy);
        let ty = fy - y0 as f64;
        for x in 0..w {
            let fx = (r.x as f64 + (x as f64 + 0.5) * sx - 0.5).max(r.x as f64);
            let x0 = (fx as u32).min(maxx);
            let x1 = (x0 + 1).min(maxx);
            let tx = fx - x0 as f64;
            let o = ((y * w + x) * 3) as usize;
            for (dst_c, src_c) in [(0, 2), (1, 1), (2, 0)] {
                let p = |xx: u32, yy: u32| frame.bgra[yy as usize * stride + xx as usize * 4 + src_c] as f64;
                let top = p(x0, y0) * (1.0 - tx) + p(x1, y0) * tx;
                let bot = p(x0, y1) * (1.0 - tx) + p(x1, y1) * tx;
                rgb[o + dst_c] = (top * (1.0 - ty) + bot * ty).round() as u8;
            }
        }
    }
    rgb
}

fn encode_crop_png(frame: &Frame, r: Region, w: u32, h: u32) -> Result<Vec<u8>, String> {
    let rgb = resample_rgb(frame, r, w, h);
    let mut buf = Vec::new();
    let mut enc = png::Encoder::new(&mut buf, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("ocr png header: {e}"))?;
    writer.write_image_data(&rgb).map_err(|e| format!("ocr png encode: {e}"))?;
    drop(writer);
    Ok(buf)
}

struct LineAcc {
    words: Vec<String>,
    word_boxes: Vec<Word>,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

fn parse_tsv(tsv: &str, r: Region, sx: f64, sy: f64) -> Vec<Line> {
    // Group words into lines keyed by (block_num, par_num, line_num).
    let mut groups: BTreeMap<(i32, i32, i32), LineAcc> = BTreeMap::new();
    for (idx, line) in tsv.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 || cols[0] != "5" {
            continue;
        }
        let txt = cols[11].trim();
        if txt.is_empty() {
            continue;
        }
        let block: i32 = cols[2].parse().unwrap_or(0);
        let par: i32 = cols[3].parse().unwrap_or(0);
        let lnum: i32 = cols[4].parse().unwrap_or(0);
        let left: f64 = cols[6].parse().unwrap_or(0.0);
        let top: f64 = cols[7].parse().unwrap_or(0.0);
        let width: f64 = cols[8].parse().unwrap_or(0.0);
        let height: f64 = cols[9].parse().unwrap_or(0.0);
        if width <= 0.0 || height <= 0.0 {
            continue;
        }
        let e = groups.entry((block, par, lnum)).or_insert_with(|| LineAcc {
            words: Vec::new(),
            word_boxes: Vec::new(),
            x0: f64::MAX,
            y0: f64::MAX,
            x1: f64::MIN,
            y1: f64::MIN,
        });
        e.words.push(txt.to_string());
        e.word_boxes.push(Word {
            text: txt.to_string(),
            x: r.x as f64 + left * sx,
            y: r.y as f64 + top * sy,
            w: width * sx,
            h: height * sy,
        });
        e.x0 = e.x0.min(left);
        e.y0 = e.y0.min(top);
        e.x1 = e.x1.max(left + width);
        e.y1 = e.y1.max(top + height);
    }
    let mut out: Vec<Line> = groups
        .into_values()
        .filter(|g| !g.words.is_empty() && g.x0 < f64::MAX)
        .map(|g| Line {
            text: g.words.join(" "),
            x: r.x as f64 + g.x0 * sx,
            y: r.y as f64 + g.y0 * sy,
            w: (g.x1 - g.x0) * sx,
            h: (g.y1 - g.y0) * sy,
            words: g.word_boxes,
        })
        .collect();
    out.sort_by(|a, b| (a.y / 8.0).floor().total_cmp(&(b.y / 8.0).floor()).then(a.x.total_cmp(&b.x)));
    out
}

pub fn recognize(frame: &Frame, r: Region, hint: &str) -> Result<Vec<Line>, String> {
    let area = (r.w as f64 * r.h as f64).max(1.0);
    // Upscale small UI crops up to 2x within the pixel budget so 9-11pt UI text reads cleanly.
    let k = (OCR_PIXEL_BUDGET / area).sqrt().clamp(1.0, 2.0);
    recognize_scaled(frame, r, hint, k)
}

pub fn recognize_scaled(frame: &Frame, r: Region, hint: &str, k: f64) -> Result<Vec<Line>, String> {
    let Some(cr) = r.clamp(frame) else {
        return Ok(Vec::new());
    };
    let k = if k.is_finite() && k > 0.0 { k } else { 1.0 };
    let (w, h) = (((cr.w as f64 * k).round() as u32).max(1), ((cr.h as f64 * k).round() as u32).max(1));
    let png_bytes = encode_crop_png(frame, cr, w, h)?;
    let mut cmd = Command::new("tesseract");
    cmd.args(["stdin", "stdout", "--psm", "6"]);
    if let Some(lang) = pick_lang(hint, installed_langs()) {
        cmd.args(["-l", &lang]);
    }
    cmd.arg("tsv").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "vision ocr on Linux needs `tesseract` (install `tesseract-ocr`); use `boxes` or `crop` meanwhile".into()
        } else {
            format!("start tesseract: {e}")
        }
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&png_bytes);
    }
    let out = child.wait_with_output().map_err(|e| format!("tesseract wait: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("tesseract failed: {}", err.trim()));
    }
    let (sx, sy) = (cr.w as f64 / w as f64, cr.h as f64 / h as f64);
    Ok(parse_tsv(&String::from_utf8_lossy(&out.stdout), cr, sx, sy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tesseract_tsv_into_grouped_lines() {
        let tsv = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
5\t1\t1\t1\t1\t1\t20\t40\t60\t24\t95\tHello
5\t1\t1\t1\t1\t2\t92\t42\t68\t22\t94\tworld
5\t1\t1\t1\t2\t1\t24\t80\t80\t24\t92\tNext
";
        let lines = parse_tsv(tsv, Region { x: 100, y: 50, w: 200, h: 100 }, 0.5, 0.5);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Hello world");
        assert_eq!((lines[0].x, lines[0].y, lines[0].w, lines[0].h), (110.0, 70.0, 70.0, 12.0));
        assert_eq!(lines[1].text, "Next");
    }

    #[test]
    fn picks_tesseract_language_from_script_hint() {
        let both = vec!["eng".to_string(), "rus".to_string()];
        assert_eq!(pick_lang("Settings panel", &both).as_deref(), Some("eng+rus"));
        assert_eq!(pick_lang("Настройки профиля", &both).as_deref(), Some("rus+eng"));
        assert_eq!(pick_lang("", &both).as_deref(), Some("eng+rus"));
        assert_eq!(pick_lang("Настройки", &["eng".to_string()]).as_deref(), Some("eng"));
    }
}
