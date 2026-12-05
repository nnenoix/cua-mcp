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
                let check = |ik: &str| {
                    format!(
                        "(() => {{ let e = __cua.el({}); let s = ''; for (let i = 0; i < 4 && e; i++, e = e.parentElement) {{ s += ' ' + (e.id||'') + ' ' + (typeof e.className === 'string' ? e.className : '') + ' ' + (e.getAttribute && (e.getAttribute('aria-label')||e.getAttribute('title')||e.getAttribute('name')||e.getAttribute('src')||'') || '') + ' ' + ((e.innerText||'').slice(0, 80)); }} return s; }})()",
                        js_str(ik)
                    )
                };
                let res = match parse_frame_key(key) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &check(ik), false, Duration::from_secs(2)),
                    None => self.eval(handle, &check(key), false, Duration::from_secs(2)),
                };
                res.ok().and_then(|v| v.as_str().map(is_captcha_hint)).unwrap_or(false)
            }
            Pointer::Pixel(x, y) => {
                let expr = format!(
                    "(() => {{ const dpr = window.devicePixelRatio || 1; let e = document.elementFromPoint({x}/dpr, {y}/dpr); let s = ''; for (let i = 0; i < 4 && e; i++, e = e.parentElement) {{ s += ' ' + (e.id||'') + ' ' + (typeof e.className === 'string' ? e.className : '') + ' ' + (e.getAttribute && (e.getAttribute('aria-label')||e.getAttribute('title')||e.getAttribute('name')||e.getAttribute('src')||'') || '') + ' ' + ((e.innerText||'').slice(0, 80)); }} return s; }})()"
                );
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

    pub(super) fn captcha_challenge_region(&self, handle: &str) -> Option<crate::vision::Region> {
        let (cdp, parent_sid, ps) = self.attach(handle).ok()?;
        let candidates: Vec<(String, String)> = ps
            .data
            .lock()
            .unwrap()
            .subframes
            .values()
            .filter(|sf| is_captcha_hint(&sf.url))
            .map(|sf| (sf.target_id.clone(), sf.url.to_ascii_lowercase()))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let dpr = self.view(handle).ok().map_or(1.0, |v| v.dpr);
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
        best.map(|(_, r)| r)
    }
}
