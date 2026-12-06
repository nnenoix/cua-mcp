//! CAPTCHA detection on web pages, settling after a CAPTCHA click, and the Set-of-Mark crop region.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::{WebDriver, js_str, parse_frame_key};
use crate::engine::Pointer;

pub(crate) fn is_captcha_hint(text: &str) -> bool {
    let l = text.to_lowercase();
    const MARKERS: &[&str] = &[
        "recaptcha",
        "hcaptcha",
        "h-captcha",
        "turnstile",
        "challenges.cloudflare.com",
        "smartcaptcha",
        "arkoselabs",
        "funcaptcha",
        "geetest",
        "datadome",
        "px-captcha",
        "perimeterx",
        "aws-waf-captcha",
        "friendlycaptcha",
        "frc-captcha",
        "mcaptcha",
        "altcha",
        "g-recaptcha",
        "cf-turnstile",
        "captcha",
        "i'm not a robot",
        "i am not a robot",
        "not a robot",
        "verify you are human",
        "verify you're human",
        "confirm you are human",
        "prove you are human",
        "human verification",
        "are you human",
        "are you a robot",
        "я не робот",
        "вы не робот",
        "не робот",
        "подтвердите, что вы человек",
        "подтвердите что вы человек",
        "подтвердите, что вы не робот",
        "проверка, что вы не робот",
        "проверка, что вы человек",
        "проверка безопасности",
        "нажмите, чтобы подтвердить",
    ];
    MARKERS.iter().any(|m| l.contains(m))
}

fn captcha_attr_walk_js(start_expr: &str) -> String {
    format!(
        "(() => {{ let e = {start_expr}; let s = ''; for (let i = 0; i < 6 && e; i++, e = e.parentElement || (e.getRootNode && e.getRootNode().host) || (e.ownerDocument && e.ownerDocument.defaultView && e.ownerDocument.defaultView.frameElement) || null) {{ const attrs = e.getAttribute ? ['aria-label','title','name','src'].map(a => e.getAttribute(a) || '').join(' ') : ''; s += ' ' + (e.id||'') + ' ' + (typeof e.className === 'string' ? e.className : '') + ' ' + attrs + ' ' + ((e.innerText||'').slice(0, 80)); }} return s; }})()"
    )
}

impl WebDriver {
    pub(super) fn is_captcha_target(&self, handle: &str, at: &Pointer) -> bool {
        match at {
            Pointer::Key(key) => {
                if let Some((fid, _)) = parse_frame_key(key)
                    && let Ok(ps) = self.page_state(handle)
                    && let Some(sf) = ps.data.lock().unwrap().subframes.get(fid)
                    && is_captcha_hint(&sf.url)
                {
                    return true;
                }
                let check = |ik: &str| captcha_attr_walk_js(&format!("__cua.el({})", js_str(ik)));
                let res = match parse_frame_key(key) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &check(ik), false, Duration::from_secs(2)),
                    None => self.eval(handle, &check(key), false, Duration::from_secs(2)),
                };
                res.ok().and_then(|v| v.as_str().map(is_captcha_hint)).unwrap_or(false)
            }
            Pointer::Pixel(x, y) => {
                if let Ok((cdp, parent_sid, ps)) = self.attach(handle) {
                    self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
                    let dpr = self.view(handle).ok().map_or(1.0, |v| v.dpr);
                    let (cx, cy) = (*x / dpr, *y / dpr);
                    let subframes: Vec<(String, String)> = ps
                        .data
                        .lock()
                        .unwrap()
                        .subframes
                        .values()
                        .map(|sf| (sf.target_id.clone(), sf.url.clone()))
                        .collect();
                    for (fid, url) in subframes {
                        if let Some((ox, oy, ow, oh)) = self.subframe_box(&cdp, &parent_sid, &fid)
                            && cx >= ox
                            && cx <= ox + ow
                            && cy >= oy
                            && cy <= oy + oh
                        {
                            if is_captcha_hint(&url) {
                                return true;
                            }
                            let inner_expr = captcha_attr_walk_js(&format!(
                                "((h => h && h.el)(__cua.deepElementFromPoint({}, {})))",
                                cx - ox,
                                cy - oy
                            ));
                            if self
                                .eval_subframe(handle, &fid, &inner_expr, false, Duration::from_secs(2))
                                .ok()
                                .and_then(|v| v.as_str().map(is_captcha_hint))
                                .unwrap_or(false)
                            {
                                return true;
                            }
                        }
                    }
                }
                let expr = captcha_attr_walk_js(&format!(
                    "((h => h && h.el)(__cua.deepElementFromPoint({x} / (window.devicePixelRatio || 1), {y} / (window.devicePixelRatio || 1))))"
                ));
                self.eval(handle, &expr, false, Duration::from_secs(2))
                    .ok()
                    .and_then(|v| v.as_str().map(is_captcha_hint))
                    .unwrap_or(false)
            }
        }
    }

    pub(super) fn settle_captcha(&self, handle: &str, timeout: Duration) {
        let Ok((cdp, parent_sid, ps)) = self.attach(handle) else { return };
        let start = Instant::now();
        let deadline = start + timeout;
        // Network round-trip to reCAPTCHA/hCaptcha verification servers typically takes 0.7-1.6s;
        // wait up to `pending_grace` for either `checked` or a loaded tile grid before concluding idle.
        let pending_grace = Duration::from_millis(2000).min(timeout);
        let mut quiet_polls = 0u32;
        while Instant::now() < deadline {
            if ps.data.lock().unwrap().closed || ps.data.lock().unwrap().dialog.is_some() {
                return;
            }
            self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
            let mut any_checked = false;
            let mut any_loading = false;
            let mut any_ready = false;
            let mut inspect = |v: &Value| {
                if v["checked"].as_bool() == Some(true) {
                    any_checked = true;
                }
                if v["loading"].as_bool() == Some(true) {
                    any_loading = true;
                }
                if v["ready"].as_bool() == Some(true) {
                    any_ready = true;
                }
            };
            if let Ok(v) = self.eval(handle, "__cua.captchaState()", false, Duration::from_millis(500)) {
                inspect(&v);
            }
            let fids: Vec<String> = ps
                .data
                .lock()
                .unwrap()
                .subframes
                .values()
                .filter(|sf| is_captcha_hint(&sf.url))
                .map(|sf| sf.target_id.clone())
                .collect();
            for fid in &fids {
                if let Ok(v) = self.eval_subframe(handle, fid, "__cua.captchaState()", false, Duration::from_millis(500)) {
                    inspect(&v);
                }
            }
            if (any_checked || any_ready) && !any_loading {
                crate::log!(
                    "captcha settle {handle}: {}ms checked={any_checked} ready={any_ready} frames={}",
                    start.elapsed().as_millis(),
                    fids.len()
                );
                return;
            }
            if !any_loading && start.elapsed() >= pending_grace {
                quiet_polls += 1;
                if quiet_polls >= 2 {
                    crate::log!(
                        "captcha settle {handle}: {}ms quiet checked={any_checked} ready={any_ready} frames={}",
                        start.elapsed().as_millis(),
                        fids.len()
                    );
                    return;
                }
            } else {
                quiet_polls = 0;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                crate::log!(
                    "captcha settle {handle}: {}ms timeout checked={any_checked} ready={any_ready} loading={any_loading} frames={}",
                    start.elapsed().as_millis(),
                    fids.len()
                );
                return;
            }
            std::thread::sleep(left.min(Duration::from_millis(80)));
        }
    }

    pub(super) fn captcha_challenge_region(&self, handle: &str, had_captcha_action: bool) -> Option<crate::vision::Region> {
        let (cdp, parent_sid, ps) = self.attach(handle).ok()?;
        self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
        let dpr = self.view(handle).ok().map_or(1.0, |v| v.dpr);
        let candidates: Vec<(String, String)> = ps
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subframes
            .values()
            .filter(|sf| is_captcha_hint(&sf.url))
            .map(|sf| (sf.target_id.clone(), sf.url.to_ascii_lowercase()))
            .collect();
        let mut best: Option<(f64, crate::vision::Region)> = None;
        for (fid, url) in candidates {
            let Some((ox, oy, ow, oh)) = self.subframe_box(&cdp, &parent_sid, &fid) else { continue };
            if ow < 180.0 || oh < 180.0 {
                continue;
            }
            let is_challenge = url.contains("bframe") || url.contains("challenge") || oh >= 260.0;
            let score = ow * oh + if is_challenge { 1e9 } else { 0.0 };
            let reg = crate::vision::Region {
                x: (ox * dpr).max(0.0).floor() as u32,
                y: (oy * dpr).max(0.0).floor() as u32,
                w: (ow * dpr).round().max(1.0) as u32,
                h: (oh * dpr).round().max(1.0) as u32,
            };
            if best.is_none_or(|(bs, _)| score > bs) {
                best = Some((score, reg));
            }
        }
        if let Some((_, r)) = best {
            return Some(r);
        }
        // Fallback for main-DOM / Shadow-DOM slider & modal CAPTCHAs (GeeTest, Yandex, custom puzzles)
        // that render outside an iframe. Strict size + interactive-challenge gates prevent false crops
        // on decorative footer badges like `grecaptcha-badge` (256x60).
        let dom_js = format!(
            r#"(() => {{
  const hadAction = {had_captcha_action};
  const vw = window.innerWidth || 0, vh = window.innerHeight || 0;
  if (vw < 200 || vh < 150) return null;
  const rx = /geetest|datadome|smartcaptcha|captcha|funcaptcha|arkose|puzzle|slider-captcha|verify-box|slide-verify|turnstile/i;
  const bad = /grecaptcha-badge|cookie|consent|banner|footer/i;
  const roots = [document];
  const walkRoots = (r, d) => {{
    if (d > 4) return;
    const all = r.querySelectorAll ? r.querySelectorAll('*') : [];
    for (let i = 0; i < all.length && roots.length < 32; i++) {{
      if (all[i].shadowRoot) {{ roots.push(all[i].shadowRoot); walkRoots(all[i].shadowRoot, d + 1); }}
    }}
  }};
  walkRoots(document, 0);
  let best = null;
  const seen = new Set();
  for (const root of roots) {{
    const els = root.querySelectorAll ? root.querySelectorAll('div,section,dialog,form,article') : [];
    for (let i = 0; i < els.length; i++) {{
      const el = els[i];
      if (seen.has(el)) continue;
      seen.add(el);
      const idCls = (el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '') + ' ' + (el.getAttribute('aria-label') || '') + ' ' + (el.getAttribute('role') || '');
      if (bad.test(idCls)) continue;
      const hintMatch = rx.test(idCls);
      if (!hintMatch && !hadAction) continue;
      const r = el.getBoundingClientRect();
      if (r.width < 200 || r.height < 140 || r.width > vw * 0.92 || r.height > vh * 0.92) continue;
      if (r.right <= 0 || r.bottom <= 0 || r.left >= vw || r.top >= vh) continue;
      const cs = getComputedStyle(el);
      if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity || '1') < 0.15) continue;
      const hasCanvas = Array.from(el.querySelectorAll('canvas')).some(c => {{
        const cr = c.getBoundingClientRect();
        return cr.width >= 150 && cr.height >= 80;
      }});
      const hasSlider = !!el.querySelector('[role="slider"],input[type="range"],[class*="slider" i],[class*="drag" i],[class*="knob" i],[class*="handle" i]');
      const hasImg = Array.from(el.querySelectorAll('img')).some(im => {{
        const ir = im.getBoundingClientRect();
        return ir.width >= 150 && ir.height >= 80;
      }});
      const hasBtn = !!el.querySelector('button,[role="button"]');
      if (!(hasCanvas || (hasSlider && (hasImg || hintMatch)) || (hintMatch && hasImg && hasBtn))) continue;
      const modalBonus = (cs.position === 'fixed' || cs.position === 'absolute' || el.getAttribute('role') === 'dialog') ? 2e6 : 0;
      const hintBonus = hintMatch ? 4e6 : 0;
      const canvasBonus = hasCanvas ? 1e6 : 0;
      // Prefer the tightest interactive modal container around the challenge rather than page wrappers.
      const score = hintBonus + modalBonus + canvasBonus - (r.width * r.height);
      if (!best || score > best.score) {{
        best = {{ score, x: r.left, y: r.top, w: r.width, h: r.height }};
      }}
    }}
  }}
  if (!best) return null;
  const pad = 28;
  const x = Math.max(0, best.x - pad);
  const y = Math.max(0, best.y - pad);
  const x2 = Math.min(vw, best.x + best.w + pad);
  const y2 = Math.min(vh, best.y + best.h + pad);
  return {{ x, y, w: Math.max(1, x2 - x), h: Math.max(1, y2 - y) }};
}})()"#
        );
        let v = self.eval(handle, &dom_js, false, Duration::from_millis(600)).ok()?;
        let (x, y, w, h) = (v["x"].as_f64()?, v["y"].as_f64()?, v["w"].as_f64()?, v["h"].as_f64()?);
        if w < 180.0 || h < 120.0 {
            return None;
        }
        Some(crate::vision::Region {
            x: (x * dpr).max(0.0).floor() as u32,
            y: (y * dpr).max(0.0).floor() as u32,
            w: (w * dpr).round().max(1.0) as u32,
            h: (h * dpr).round().max(1.0) as u32,
        })
    }
}
