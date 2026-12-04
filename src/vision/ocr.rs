//! Text from pixels with the OCR engine built into Windows (Windows.Media.Ocr).
//!
//! An engine reads one script well: the Russian one turns Latin "Open" into Cyrillic "Ореп". The
//! script of text already known about the target (title, element names) picks the engine; with no
//! clear script, the Latin and Cyrillic engines both run and each line keeps the reading that
//! shows letters only its script has.

use std::sync::OnceLock;

use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

use super::Region;
use crate::engine::Frame;

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    Latin,
    Cyrillic,
    Other,
}

fn script_of_tag(tag: &str) -> Script {
    let lang = tag.split('-').next().unwrap_or("").to_ascii_lowercase();
    match lang.as_str() {
        "ru" | "uk" | "be" | "bg" | "sr" | "mk" | "kk" | "ky" | "mn" | "tg" => Script::Cyrillic,
        "zh" | "ja" | "ko" | "ar" | "he" | "fa" | "hi" | "th" | "el" | "ka" | "hy" => Script::Other,
        _ => Script::Latin,
    }
}

/// The engines a target whose known text is `hint` asks for, installed or not.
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

/// Which engines to run for a target whose known text is `hint`: the wanted ones that are installed.
pub fn pick(hint: &str, have: &[Script]) -> Vec<Script> {
    let got: Vec<Script> = wanted(hint).into_iter().filter(|s| have.contains(s)).collect();
    if got.is_empty() { have.iter().take(1).copied().collect() } else { got }
}

/// Letters that only Cyrillic has: a reading with one of them is really Cyrillic. Letters that
/// look like Latin ones (а е о р с у х к м н п и т г ь в) prove nothing.
fn distinctly_cyrillic(s: &str) -> bool {
    s.chars().any(|c| "бдёжзйлфцчшщъыэюяБГДЁЖЗИЙЛПФЦЧШЩЪЫЬЭЮЯ".contains(c))
}

fn overlap(a: &Line, b: &Line) -> f64 {
    let ix = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
    let iy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
    if ix <= 0.0 || iy <= 0.0 {
        return 0.0;
    }
    let inter = ix * iy;
    inter / (a.w * a.h).min(b.w * b.h).max(1.0)
}

/// One line per place: the Cyrillic reading where it has Cyrillic-only letters, else the Latin one.
pub fn merge(latin: Vec<Line>, cyrillic: Vec<Line>) -> Vec<Line> {
    let mut used = vec![false; cyrillic.len()];
    let mut out = Vec::new();
    for l in latin {
        let pair = cyrillic.iter().enumerate().filter(|(i, _)| !used[*i]).max_by(|a, b| overlap(&l, a.1).total_cmp(&overlap(&l, b.1)));
        match pair {
            Some((i, c)) if overlap(&l, c) >= 0.5 => {
                used[i] = true;
                out.push(if distinctly_cyrillic(&c.text) { c.clone() } else { l });
            }
            _ => out.push(l),
        }
    }
    out.extend(cyrillic.into_iter().zip(used).filter(|(_, u)| !u).map(|(c, _)| c));
    out.sort_by(|a, b| (a.y / 8.0).floor().total_cmp(&(b.y / 8.0).floor()).then(a.x.total_cmp(&b.x)));
    out
}

/// One engine per script, user profile languages first.
fn engines() -> &'static Vec<(Script, OcrEngine)> {
    static ENGINES: OnceLock<Vec<(Script, OcrEngine)>> = OnceLock::new();
    ENGINES.get_or_init(|| {
        crate::desktop::ensure_mta();
        let mut out: Vec<(Script, OcrEngine)> = Vec::new();
        let mut tags: Vec<String> = Vec::new();
        if let Ok(t) = OcrEngine::TryCreateFromUserProfileLanguages().and_then(|e| e.RecognizerLanguage()).and_then(|l| l.LanguageTag()) {
            tags.push(t.to_string());
        }
        if let Ok(avail) = OcrEngine::AvailableRecognizerLanguages() {
            for l in avail {
                if let Ok(t) = l.LanguageTag() {
                    tags.push(t.to_string());
                }
            }
        }
        for tag in tags {
            let script = script_of_tag(&tag);
            if out.iter().any(|(s, _)| *s == script) {
                continue;
            }
            let Ok(lang) = Language::CreateLanguage(&tag.as_str().into()) else { continue };
            if !OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
                continue;
            }
            if let Ok(e) = OcrEngine::TryCreateFromLanguage(&lang) {
                out.push((script, e));
            }
        }
        out
    })
}

const OCR_PIXEL_BUDGET: f64 = 3.0e6;

/// Recognize text lines in a region. Coordinates are frame pixels.
pub fn recognize(frame: &Frame, r: Region, hint: &str) -> Result<Vec<Line>, String> {
    crate::desktop::ensure_mta();
    let max = OcrEngine::MaxImageDimension().unwrap_or(2600) as f64;
    // Small UI text (8-9 pt) reads far better enlarged and smoothed: up to 4x within a pixel
    // budget; regions past the engine's size limit shrink.
    let area = (r.w as f64 * r.h as f64).max(1.0);
    let k = (max / r.w.max(r.h) as f64).min(4.0).min((OCR_PIXEL_BUDGET / area).sqrt().max(1.0));
    recognize_scaled(frame, r, hint, k)
}

/// OCR of the region enlarged `k` times (bilinear).
pub fn recognize_scaled(frame: &Frame, r: Region, hint: &str, k: f64) -> Result<Vec<Line>, String> {
    crate::desktop::ensure_mta();
    let all = engines();
    if all.is_empty() {
        return Err("no Windows OCR language is installed (Settings > Time & language > Language > Optical character recognition)".into());
    }
    let (w, h) = (((r.w as f64 * k) as u32).max(1), ((r.h as f64 * k) as u32).max(1));
    let buf = resample(frame, r, w, h);
    let writer = DataWriter::new().map_err(|e| e.to_string())?;
    writer.WriteBytes(&buf).map_err(|e| e.to_string())?;
    let ibuf = writer.DetachBuffer().map_err(|e| e.to_string())?;
    let bmp = SoftwareBitmap::CreateCopyFromBuffer(&ibuf, BitmapPixelFormat::Bgra8, w as i32, h as i32).map_err(|e| format!("bitmap: {e}"))?;
    let k = r.w as f64 / w as f64;
    let have: Vec<Script> = all.iter().map(|(s, _)| *s).collect();
    let (mut latin, mut cyr, mut other) = (None, None, None);
    for script in pick(hint, &have) {
        let engine = &all.iter().find(|(s, _)| *s == script).expect("picked from available").1;
        let lines = Some(read(engine, &bmp, r, k)?);
        match script {
            Script::Latin => latin = lines,
            Script::Cyrillic => cyr = lines,
            Script::Other => other = lines,
        }
    }
    Ok(match (latin, cyr) {
        (Some(l), Some(c)) => merge(l, c),
        (Some(l), None) => l,
        (None, Some(c)) => c,
        (None, None) => other.unwrap_or_default(),
    })
}

/// The region as a w x h BGRA image, bilinear.
fn resample(frame: &Frame, r: Region, w: u32, h: u32) -> Vec<u8> {
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let stride = frame.width as usize * 4;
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
            let o = ((y * w + x) * 4) as usize;
            for c in 0..3 {
                let p = |xx: u32, yy: u32| frame.bgra[yy as usize * stride + xx as usize * 4 + c] as f64;
                let top = p(x0, y0) * (1.0 - tx) + p(x1, y0) * tx;
                let bot = p(x0, y1) * (1.0 - tx) + p(x1, y1) * tx;
                buf[o + c] = (top * (1.0 - ty) + bot * ty).round() as u8;
            }
            buf[o + 3] = 255;
        }
    }
    buf
}

fn read(engine: &OcrEngine, bmp: &SoftwareBitmap, r: Region, k: f64) -> Result<Vec<Line>, String> {
    let result = engine.RecognizeAsync(bmp).map_err(|e| e.to_string())?.join().map_err(|e| format!("ocr: {e}"))?;
    let lines = result.Lines().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for i in 0..lines.Size().unwrap_or(0) {
        let Ok(line) = lines.GetAt(i) else { continue };
        let text = line.Text().map(|t| t.to_string()).unwrap_or_default();
        let Ok(words) = line.Words() else { continue };
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for j in 0..words.Size().unwrap_or(0) {
            if let Ok(b) = words.GetAt(j).and_then(|wd| wd.BoundingRect()) {
                x0 = x0.min(b.X as f64);
                y0 = y0.min(b.Y as f64);
                x1 = x1.max((b.X + b.Width) as f64);
                y1 = y1.max((b.Y + b.Height) as f64);
            }
        }
        if x0 == f64::MAX {
            continue;
        }
        out.push(Line { text, x: r.x as f64 + x0 * k, y: r.y as f64 + y0 * k, w: (x1 - x0) * k, h: (y1 - y0) * k });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f64, y: f64) -> Line {
        Line { text: text.into(), x, y, w: 50.0, h: 16.0 }
    }

    #[test]
    fn known_text_picks_the_engine() {
        let both = [Script::Cyrillic, Script::Latin];
        assert_eq!(pick("FX Canvas Test", &both), vec![Script::Latin]);
        assert_eq!(pick("Сохранить документ", &both), vec![Script::Cyrillic]);
        assert_eq!(pick("Настройки Settings", &both), vec![Script::Latin, Script::Cyrillic]);
        assert_eq!(pick("", &both), vec![Script::Latin, Script::Cyrillic]);
        assert_eq!(pick("FX Canvas Test", &[Script::Cyrillic]), vec![Script::Cyrillic]);
    }

    #[test]
    fn merged_lines_keep_the_reading_of_their_script() {
        let latin = vec![line("Open", 100.0, 100.0), line("Npnbet", 100.0, 200.0)];
        let cyr = vec![line("Ореп", 101.0, 100.0), line("Привет", 99.0, 201.0), line("Выход", 300.0, 300.0)];
        let m = merge(latin, cyr);
        let texts: Vec<&str> = m.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["Open", "Привет", "Выход"]);
    }

    #[test]
    fn resample_keeps_corners_and_blends_between() {
        let mut f = Frame { width: 2, height: 1, bgra: vec![0, 0, 0, 255, 200, 200, 200, 255] };
        let out = resample(&f, Region { x: 0, y: 0, w: 2, h: 1 }, 4, 1);
        let b: Vec<u8> = out.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(b[0], 0);
        assert_eq!(b[3], 200);
        assert!(b[1] > 0 && b[1] < b[2] && b[2] < 200, "{b:?}");
        f.bgra[4] = 0;
        let same = resample(&f, Region { x: 1, y: 0, w: 1, h: 1 }, 3, 3);
        assert!(same.chunks_exact(4).all(|p| p[0] == 0 && p[1] == 200));
    }

    #[test]
    fn tags_map_to_scripts() {
        assert_eq!(script_of_tag("en-US"), Script::Latin);
        assert_eq!(script_of_tag("ru"), Script::Cyrillic);
        assert_eq!(script_of_tag("ja"), Script::Other);
    }
}
