//! Reading a page: element snapshots with iframes and closed shadow roots, text, fingerprints, screenshots.

use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

use super::captcha::is_captcha_hint;
use super::cdp::{Cdp, PageState};
use super::nav::timed_out;
use super::{T_CALL, T_SETUP, View, WebDriver, WebMode, js_str};
use crate::engine::{Frame, Kind};
use crate::model::{Flags, RawElement, RawSnapshot, Rect, Role};

fn capture_timeout(live: bool) -> Duration {
    // An inactive tab draws about once a second; the extension asks again until it does.
    if live { Duration::from_secs(4) } else { Duration::from_secs(20) }
}

pub(super) fn cdp_clip_scale(cw: f64, ch: f64, dpr: f64, max_side: u32) -> f64 {
    let dpr = if dpr.is_finite() && dpr > 0.0 { dpr } else { 1.0 };
    1.0_f64.min(max_side.max(1) as f64 / (cw.max(ch).max(1.0) * dpr))
}

fn outside(vw: f64, vh: f64, dpr: f64) -> String {
    format!("region is outside the {}x{} target", (vw * dpr).round() as u32, (vh * dpr).round() as u32)
}

fn element_rows(snapshot: &Value) -> impl Iterator<Item = &Vec<Value>> {
    snapshot["els"].as_array().into_iter().flatten().filter_map(Value::as_array).filter(|row| row.len() >= 9)
}

pub(super) fn snapshot_elements(snapshot: &Value, dpr: f64) -> Vec<RawElement> {
    let mut elements = Vec::with_capacity(snapshot["els"].as_array().map_or(0, Vec::len));
    for a in element_rows(snapshot) {
        let num = |i: usize| a[i].as_f64().unwrap_or(0.0) * dpr;
        elements.push(RawElement {
            key: a[0].as_str().unwrap_or("").to_string(),
            role: Role::from_code(a[1].as_str().unwrap_or("")),
            name: a[2].as_str().unwrap_or("").to_string(),
            value: a[3].as_str().map(str::to_string),
            flags: Flags::from_names(a[4].as_array().into_iter().flatten().filter_map(Value::as_str)),
            rect: Rect { x: num(5), y: num(6), w: num(7), h: num(8) },
            locator: None,
        });
    }
    elements
}

impl WebDriver {
    /// Discover closed Shadow DOM roots via CDP `DOM.getDocument(pierce: true)` once per page load
    /// epoch and register them into `window.__cua` so `snap`/`text`/`point`/`click`/`type` pierce
    /// closed shadow trees transparently without hurting incremental `observe` latency.
    pub(super) fn sync_closed_shadows(&self, target: &str, force: bool) {
        let Ok((cdp, sid, ps)) = self.attach(target) else { return };
        let epoch = {
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            let ep = (d.loads, d.dom_loads, d.contexts_epoch);
            if d.shadow_synced == Some(ep)
                && (!force || d.shadow_synced_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5)))
            {
                return;
            }
            ep
        };
        let Ok(ctx) = self.context(&cdp, &sid, &ps, T_SETUP) else { return };
        // On LiveBridge (Native Messaging 1 MB limit + multi-hop IPC), keep the DOM walk budget tight
        // and record the epoch even on timeout so giant SPAs never stall every snapshot.
        let doc_timeout = if matches!(self.mode, WebMode::LiveBridge(_)) {
            Duration::from_millis(600)
        } else {
            Duration::from_secs(2)
        };
        // On only for this walk: with the whole tree sent, Chrome would stream every DOM mutation to us.
        let _ = cdp.send_pipelined(Some(&sid), "DOM.enable", json!({}));
        let doc = cdp.call(Some(&sid), "DOM.getDocument", json!({"depth": -1, "pierce": true}), doc_timeout);
        let _ = cdp.send_pipelined(Some(&sid), "DOM.disable", json!({}));
        let Ok(doc) = doc else {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            d.shadow_synced = Some(epoch);
            d.shadow_synced_at = Some(Instant::now());
            return;
        };
        let mut closed_ids = Vec::new();
        collect_closed_shadow_roots(&doc["root"], &mut closed_ids);
        for bid in closed_ids {
            if let Ok(resolved) = cdp.call(
                Some(&sid),
                "DOM.resolveNode",
                json!({"backendNodeId": bid, "executionContextId": ctx}),
                Duration::from_secs(1),
            ) && let Some(oid) = resolved["object"]["objectId"].as_str()
            {
                let _ = cdp.call(
                    Some(&sid),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": oid,
                        "functionDeclaration": "function() { if (window.__cua) window.__cua.addShadowRoot(this); }",
                        "returnByValue": true
                    }),
                    Duration::from_secs(1),
                );
                let _ = cdp.send_pipelined(Some(&sid), "Runtime.releaseObject", json!({"objectId": oid}));
            }
        }
        let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
        d.shadow_synced = Some(epoch);
        d.shadow_synced_at = Some(Instant::now());
    }

    fn dialog_snapshot(&self, ps: &PageState) -> Option<RawSnapshot> {
        let d = ps.data.lock().unwrap();
        let dlg = d.dialog.clone()?;
        let mut els = vec![RawElement {
            key: "__dlg_ok".into(),
            role: Role::Button,
            name: format!("OK ({}: {})", dlg.kind, dlg.message),
            value: None,
            flags: Flags::default(),
            rect: Rect::default(),
            locator: None,
        }];
        if dlg.kind != "alert" {
            els.push(RawElement { key: "__dlg_cancel".into(), role: Role::Button, name: "Cancel".into(), value: None, flags: Flags::default(), rect: Rect::default(), locator: None });
        }
        if dlg.kind == "prompt" {
            els.push(RawElement {
                key: "__dlg_input".into(),
                role: Role::Input,
                name: "prompt".into(),
                value: Some(d.prompt_text.clone().unwrap_or(dlg.default_prompt.clone())),
                flags: Flags::default(),
                rect: Rect::default(),
                locator: None,
            });
        }
        Some(RawSnapshot { title: d.title.clone(), location: d.url.clone(), elements: els, offscreen: 0, scale: 1.0 })
    }

    pub(super) fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        let ps = self.page_state(handle)?;
        if let Some(s) = self.dialog_snapshot(&ps) {
            return Ok(s);
        }
        self.sync_closed_shadows(handle, all);
        let v = self.eval(handle, &format!("__cua.snap({all})"), false, T_CALL)?;
        let view = View::from_page(&v);
        let dpr = view.map_or(1.0, |w| w.dpr);
        let mut elements = snapshot_elements(&v, dpr);
        let title = v["t"].as_str().unwrap_or("").to_string();
        let url = v["u"].as_str().unwrap_or("").to_string();
        let mut offscreen = v["off"].as_u64().unwrap_or(0) as u32;
        let (cdp, parent_sid, _) = self.attach(handle)?;
        let need_frame_sync = all || ps.data.lock().unwrap_or_else(|e| e.into_inner()).frames_dirty;
        if need_frame_sync {
            self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
        }
        let now = Instant::now();
        let mut subframes: Vec<_> = {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            d.title = title.clone();
            d.url = url.clone();
            d.subframes
                .iter()
                .filter(|(_, sf)| all || sf.skip_until.is_none_or(|until| now >= until))
                .map(|(fid, sf)| (fid.clone(), sf.url.clone(), sf.context_epoch))
                .collect()
        };
        subframes.sort_by(|a, b| a.0.cmp(&b.0));
        for (frame_id, frame_url, epoch) in subframes {
            let is_cap = is_captcha_hint(&frame_url);
            let Some((ox, oy, ow, oh)) = self.subframe_box(&cdp, &parent_sid, &frame_id) else {
                if !is_cap {
                    ps.defer_subframe(&frame_id, epoch, Instant::now() + Duration::from_secs(3));
                }
                continue;
            };
            if ow < 4.0 || oh < 4.0 {
                if !is_cap {
                    ps.defer_subframe(&frame_id, epoch, Instant::now() + Duration::from_secs(3));
                }
                continue;
            }
            let sf_timeout = if is_cap { Duration::from_secs(3) } else { Duration::from_millis(1200) };
            let Ok(sv) = self.eval_subframe(handle, &frame_id, &format!("__cua.snap({all})"), false, sf_timeout) else {
                if !is_cap {
                    ps.defer_subframe(&frame_id, epoch, Instant::now() + Duration::from_secs(2));
                }
                continue;
            };
            offscreen += sv["off"].as_u64().unwrap_or(0) as u32;
            for a in element_rows(&sv) {
                let inner_k = a[0].as_str().unwrap_or("");
                if inner_k.is_empty() {
                    continue;
                }
                let num = |i: usize| a[i].as_f64().unwrap_or(0.0);
                let (ex, ey, ew, eh) = (num(5) + ox, num(6) + oy, num(7), num(8));
                if !all
                    && let Some(vw) = view
                    && (ex + ew <= 0.0 || ey + eh <= 0.0 || ex >= vw.vw || ey >= vw.vh)
                {
                    offscreen += 1;
                    continue;
                }
                elements.push(RawElement {
                    key: format!("f:{frame_id}:{inner_k}"),
                    role: Role::from_code(a[1].as_str().unwrap_or("")),
                    name: a[2].as_str().unwrap_or("").to_string(),
                    value: a[3].as_str().map(str::to_string),
                    flags: Flags::from_names(a[4].as_array().into_iter().flatten().filter_map(Value::as_str)),
                    rect: Rect { x: ex * dpr, y: ey * dpr, w: ew * dpr, h: eh * dpr },
                    locator: None,
                });
            }
        }
        Ok(RawSnapshot { title, location: url, elements, offscreen, scale: dpr })
    }

    pub(super) fn text(&self, handle: &str) -> Result<String, String> {
        let mut out = self.eval(handle, "__cua.text()", false, T_CALL)?.as_str().unwrap_or("").to_string();
        let now = Instant::now();
        let subframe_ids: Vec<String> = self
            .page_state(handle)
            .ok()
            .map(|ps| {
                ps.data
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .subframes
                    .iter()
                    .filter(|(_, sf)| sf.skip_until.is_none_or(|u| now >= u))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        for frame_id in subframe_ids {
            if let Ok(v) = self.eval_subframe(handle, &frame_id, "__cua.text()", false, Duration::from_millis(1200))
                && let Some(t) = v.as_str().map(str::trim).filter(|t| !t.is_empty())
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        Ok(out)
    }

    pub(super) fn text_at(&self, handle: &str, at: &crate::engine::Pointer) -> Result<String, String> {
        let v = match at {
            crate::engine::Pointer::Key(k) => match super::parse_frame_key(k) {
                Some((fid, ik)) => self.eval_subframe(handle, fid, &format!("__cua.textIn({}, null, null)", js_str(ik)), false, T_CALL)?,
                None => self.eval(handle, &format!("__cua.textIn({}, null, null)", js_str(k)), false, T_CALL)?,
            },
            crate::engine::Pointer::Pixel(x, y) => {
                let (cx, cy) = self.view(handle).map(|v| v.css(*x, *y)).unwrap_or((*x, *y));
                // If (cx, cy) falls inside a cross-origin OOPIF iframe, read that subframe's container directly.
                if let Ok(ps) = self.page_state(handle) {
                    let now = Instant::now();
                    let fids: Vec<String> = ps
                        .data
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .subframes
                        .iter()
                        .filter(|(_, sf)| sf.skip_until.is_none_or(|u| now >= u))
                        .map(|(fid, _)| fid.clone())
                        .collect();
                    if !fids.is_empty()
                        && let Ok((cdp, parent_sid, _)) = self.attach(handle)
                    {
                        for fid in fids {
                            if let Some((ox, oy, ow, oh)) = self.subframe_box(&cdp, &parent_sid, &fid)
                                && cx >= ox
                                && cx <= ox + ow
                                && cy >= oy
                                && cy <= oy + oh
                                && let Ok(sv) = self.eval_subframe(
                                    handle,
                                    &fid,
                                    &format!("__cua.textIn(null, {:.2}, {:.2})", cx - ox, cy - oy),
                                    false,
                                    Duration::from_millis(1200),
                                )
                                && let Some(s) = sv.as_str().map(str::trim).filter(|s| !s.is_empty())
                            {
                                return Ok(s.to_string());
                            }
                        }
                    }
                }
                self.eval(handle, &format!("__cua.textIn(null, {cx:.2}, {cy:.2})"), false, T_CALL)?
            }
        };
        Ok(v.as_str().unwrap_or("").to_string())
    }

    pub(super) fn fingerprint(&self, handle: &str) -> Result<String, String> {
        let ps = self.page_state(handle)?;
        if let Some(d) = ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.clone() {
            return Ok(format!("dialog:{}", d.message));
        }
        let mut fp = self.eval(handle, "__cua.fp()", false, T_CALL)?.as_str().unwrap_or("").to_string();
        let now = Instant::now();
        let mut subframe_ids: Vec<String> = ps
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subframes
            .iter()
            .filter(|(_, sf)| sf.skip_until.is_none_or(|u| now >= u))
            .map(|(k, _)| k.clone())
            .collect();
        subframe_ids.sort();
        for fid in subframe_ids {
            if let Ok(v) = self.eval_subframe(handle, &fid, "__cua.fp()", false, Duration::from_millis(500))
                && let Some(s) = v.as_str()
            {
                fp.push('|');
                fp.push_str(s);
            }
        }
        Ok(fp)
    }

    /// Marks a timed-out call on a tab of the user's Chrome, the only kind with a mirror to render it.
    fn background_tab(&self, e: String) -> String {
        if self.kind() == Kind::User && timed_out(&e) { format!("BACKGROUND_TAB: {e}") } else { e }
    }

    /// The visual viewport of a page that tells it. A tab of the user's that gives no answer will not draw either.
    fn read_viewport(&self, cdp: &Cdp, sid: &str) -> Result<Option<(f64, f64, f64, f64)>, String> {
        match cdp.call(Some(sid), "Page.getLayoutMetrics", json!({}), Duration::from_secs(3)) {
            Ok(m) => self.visual_viewport(&m),
            Err(e) => match self.background_tab(e) {
                e if e.starts_with("BACKGROUND_TAB:") => Err(e),
                _ => Ok(None),
            },
        }
    }

    /// The size of what `capture` returns, given the viewport without scrollbars: only a live tab is shot without them.
    fn frame_size(&self, vw: f64, vh: f64, view: Option<&super::View>) -> (f64, f64) {
        match view {
            Some(v) if !self.is_live() && vw >= 1.0 && vh >= 1.0 => (vw.max(v.vw), vh.max(v.vh)),
            _ => (vw, vh),
        }
    }

    /// `(page_x, page_y, width, height)` of the visual viewport in CSS pixels without scrollbars, if it is usable.
    fn visual_viewport(&self, metrics: &Value) -> Result<Option<(f64, f64, f64, f64)>, String> {
        let vp = &metrics["cssVisualViewport"];
        let (Some(w), Some(h)) = (vp["clientWidth"].as_f64(), vp["clientHeight"].as_f64()) else { return Ok(None) };
        if w >= 1.0 && h >= 1.0 {
            return Ok(Some((vp["pageX"].as_f64().unwrap_or(0.0).max(0.0), vp["pageY"].as_f64().unwrap_or(0.0).max(0.0), w, h)));
        }
        if self.kind() == Kind::User { Err("BACKGROUND_TAB: viewport is 0x0".into()) } else { Ok(None) }
    }

    pub(super) fn capture(&self, handle: &str) -> Result<Frame, String> {
        let t0 = Instant::now();
        let (cdp, sid, _) = self.attach(handle)?;
        // On live user tabs, `captureBeyondViewport: true` clipped to `cssVisualViewport` uses
        // Chromium's offscreen compositor path, capturing inactive tabs even in occluded or
        // minimized windows without opening a second window or stealing focus.
        let params = if self.is_live()
            && let Some((x, y, w, h)) = self.read_viewport(&cdp, &sid)?
        {
            json!({
                "format": "png",
                "fromSurface": true,
                "captureBeyondViewport": true,
                "clip": {"x": x, "y": y, "width": w, "height": h, "scale": 1}
            })
        } else {
            json!({"format": "png", "fromSurface": true, "captureBeyondViewport": false})
        };
        let timeout = capture_timeout(self.is_live());
        let r = cdp
            .call(Some(&sid), "Page.captureScreenshot", params, timeout)
            .map_err(|e| self.background_tab(e))?;
        let b64 = r["data"].as_str().ok_or("no screenshot data")?;
        let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
        let frame = crate::vision::decode_png(&png)?;
        let elapsed = t0.elapsed().as_millis();
        if elapsed >= 300 {
            crate::log!("web: capture {}x{} png={}KB in {}ms", frame.width, frame.height, png.len().div_ceil(1024), elapsed);
        }
        Ok(frame)
    }

    pub(super) fn capture_region(&self, handle: &str, region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        let t0 = Instant::now();
        let (cdp, sid, _) = self.attach(handle)?;
        let view = self.view(handle).ok();
        let dpr = view.as_ref().map_or(1.0, |v| v.dpr);
        let (page_x, page_y, vw, vh) = self.read_viewport(&cdp, &sid)?.unwrap_or((0.0, 0.0, 0.0, 0.0));
        let (vw, vh) = self.frame_size(vw, vh, view.as_ref());
        let mut cx = (region.x as f64 / dpr).max(0.0);
        let mut cy = (region.y as f64 / dpr).max(0.0);
        let mut cw = (region.w as f64 / dpr).max(1.0);
        let mut ch = (region.h as f64 / dpr).max(1.0);
        if vw >= 1.0 && vh >= 1.0 {
            if cx >= vw || cy >= vh {
                return Err(outside(vw, vh, dpr));
            }
            cw = cw.min((vw - cx).max(1.0));
            ch = ch.min((vh - cy).max(1.0));
        }
        cx = cx.floor();
        cy = cy.floor();
        let params = json!({
            "format": "png",
            "fromSurface": true,
            "captureBeyondViewport": true,
            "clip": {"x": page_x + cx, "y": page_y + cy, "width": cw.ceil(), "height": ch.ceil(), "scale": 1}
        });
        let timeout = capture_timeout(self.is_live());
        let r = cdp
            .call(Some(&sid), "Page.captureScreenshot", params, timeout)
            .map_err(|e| self.background_tab(e))?;
        let b64 = r["data"].as_str().ok_or("no screenshot data")?;
        let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
        let frame = crate::vision::decode_png(&png)?;
        let elapsed = t0.elapsed().as_millis();
        if elapsed >= 300 {
            crate::log!(
                "web: capture_region {}x{} png={}KB in {}ms",
                frame.width,
                frame.height,
                png.len().div_ceil(1024),
                elapsed
            );
        }
        Ok((frame, (cx * dpr).round() as u32, (cy * dpr).round() as u32))
    }

    /// Fast direct JPEG screenshot via CDP `Page.captureScreenshot` with native `clip` + `scale`,
    /// avoiding full-resolution PNG transport, decode, software downscale, and re-encode.
    pub(super) fn capture_crop_encoded(
        &self,
        handle: &str,
        region: Option<crate::vision::Region>,
        max_side: u32,
    ) -> Result<crate::engine::EncodedCrop, String> {
        let t0 = Instant::now();
        let (cdp, sid, _) = self.attach(handle)?;
        let view = self.view(handle).ok();
        let dpr = view.as_ref().map_or(1.0, |v| v.dpr);
        let metrics = cdp
            .call(Some(&sid), "Page.getLayoutMetrics", json!({}), Duration::from_secs(3))
            .map_err(|e| self.background_tab(e))?;
        let (page_x, page_y, vw, vh) = self.visual_viewport(&metrics)?.ok_or("no usable viewport")?;
        let (cx, cy, cw, ch) = match region {
            Some(r) => {
                let (vw, vh) = self.frame_size(vw, vh, view.as_ref());
                let rx = (r.x as f64 / dpr).floor().max(0.0);
                let ry = (r.y as f64 / dpr).floor().max(0.0);
                if rx >= vw || ry >= vh {
                    return Err(outside(vw, vh, dpr));
                }
                let rw = (r.w as f64 / dpr).ceil().max(1.0).min((vw - rx).max(1.0));
                let rh = (r.h as f64 / dpr).ceil().max(1.0).min((vh - ry).max(1.0));
                (rx, ry, rw, rh)
            }
            None => (0.0, 0.0, vw, vh),
        };
        let scale = cdp_clip_scale(cw, ch, dpr, max_side);
        let params = json!({
            "format": "jpeg",
            "quality": 78,
            "fromSurface": true,
            "captureBeyondViewport": true,
            "clip": {"x": page_x + cx, "y": page_y + cy, "width": cw, "height": ch, "scale": scale}
        });
        let timeout = capture_timeout(self.is_live());
        let r = cdp
            .call(Some(&sid), "Page.captureScreenshot", params, timeout)
            .map_err(|e| self.background_tab(e))?;
        let b64 = r["data"].as_str().ok_or("no screenshot data")?.to_string();
        let bytes = base64::engine::general_purpose::STANDARD.decode(&b64).map_err(|e| e.to_string())?;
        let (out_w, out_h) = jpeg_dimensions(&bytes).ok_or("could not parse jpeg dimensions")?;
        let elapsed = t0.elapsed().as_millis();
        if elapsed >= 300 {
            crate::log!(
                "web: capture_crop {}x{} jpeg={}KB in {}ms",
                out_w,
                out_h,
                bytes.len().div_ceil(1024),
                elapsed
            );
        }
        Ok(crate::engine::EncodedCrop {
            data_b64: b64,
            byte_len: bytes.len(),
            mime: "image/jpeg",
            tx: (cx * dpr).round() as u32,
            ty: (cy * dpr).round() as u32,
            tw: (cw * dpr).round().max(1.0) as u32,
            th: (ch * dpr).round().max(1.0) as u32,
            out_w,
            out_h,
        })
    }

    pub(super) fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        if let Some(k) = self.eval(handle, &format!("__cua.findLoc({})", js_str(locator)), false, T_CALL)?.as_str() {
            return Ok(Some(k.to_string()));
        }
        let subframe_ids: Vec<String> = self.page_state(handle).ok().map(|ps| ps.data.lock().unwrap().subframes.keys().cloned().collect()).unwrap_or_default();
        for fid in subframe_ids {
            if let Ok(v) = self.eval_subframe(handle, &fid, &format!("__cua.findLoc({})", js_str(locator)), false, Duration::from_secs(2))
                && let Some(k) = v.as_str()
            {
                return Ok(Some(format!("f:{fid}:{k}")));
            }
        }
        Ok(None)
    }
}

fn has_attr(node: &Value, name: &str) -> bool {
    let Some(attrs) = node["attributes"].as_array() else { return false };
    let mut i = 0;
    while i + 1 < attrs.len() {
        if attrs[i].as_str() == Some(name) {
            return true;
        }
        i += 2;
    }
    false
}

/// Recursively collect `backendNodeId` of every closed ShadowRoot in a `DOM.getDocument(pierce: true)`
/// tree, skipping cua-mcp's own `[data-cua-overlay]` closed shadow root.
pub(super) fn collect_closed_shadow_roots(node: &Value, out: &mut Vec<i64>) {
    if has_attr(node, "data-cua-overlay") {
        return;
    }
    if let Some(roots) = node["shadowRoots"].as_array() {
        for sr in roots {
            if sr["shadowRootType"].as_str() == Some("closed")
                && let Some(bid) = sr["backendNodeId"].as_i64()
            {
                out.push(bid);
            }
            collect_closed_shadow_roots(sr, out);
        }
    }
    if let Some(children) = node["children"].as_array() {
        for ch in children {
            collect_closed_shadow_roots(ch, out);
        }
    }
    if let Some(doc) = node.get("contentDocument")
        && doc.is_object()
    {
        collect_closed_shadow_roots(doc, out);
    }
}

/// Extract `(width, height)` from a JPEG byte stream by scanning SOF0/SOF1/SOF2 markers.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        while i < bytes.len() && bytes[i] != 0xFF {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers without length
        if marker == 0xD9 || marker == 0xDA || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(marker, 0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB) && seg_len >= 7 {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Flags, WebDriver, WebMode, element_rows, jpeg_dimensions, snapshot_elements};
    use crate::config::Config;
    use serde_json::json;

    #[test]
    fn only_the_users_tabs_are_sent_to_the_mirror() {
        let metrics = |w: f64, h: f64| json!({"cssVisualViewport": {"clientWidth": w, "clientHeight": h, "pageX": -3.0, "pageY": 40.0}});
        let late = "Page.captureScreenshot: no answer in 1500ms";
        for (mode, user) in [(WebMode::Agent, false), (WebMode::AppCdp { port: 1, ws_path: "/test".into() }, false), (WebMode::LiveCdp, true)] {
            let d = WebDriver::with(Config::default(), mode);
            assert_eq!(d.visual_viewport(&metrics(800.0, 600.0)), Ok(Some((0.0, 40.0, 800.0, 600.0))));
            assert_eq!(d.visual_viewport(&json!({})), Ok(None));
            let empty = if user { Err("BACKGROUND_TAB: viewport is 0x0".to_string()) } else { Ok(None) };
            assert_eq!(d.visual_viewport(&metrics(0.0, 0.0)), empty);
            assert_eq!(d.background_tab(late.into()), if user { format!("BACKGROUND_TAB: {late}") } else { late.into() });
            assert_eq!(d.background_tab("no screenshot data".into()), "no screenshot data");
        }
    }

    /// A page of 800x600 at a ratio of 2 with a scrollbar 15 wide, or one that gives no answer about its layout. Returns the clips it was asked for.
    fn page(mode: WebMode, drawn: bool) -> (std::sync::Arc<WebDriver>, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let clips = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = clips.clone();
        let d = super::super::peer_driver(mode, move |req, _| {
            Some(match req["method"].as_str().unwrap() {
                "Target.attachToTarget" => Ok(json!({"sessionId": "s1"})),
                "Page.getFrameTree" => Ok(json!({"frameTree": {"frame": {"id": "main", "url": "https://a.test/"}}})),
                "Page.createIsolatedWorld" => Ok(json!({"executionContextId": 1})),
                "Runtime.evaluate" => Ok(json!({"result": {"value": {"dpr": 2, "vw": 815, "vh": 600}}})),
                "Page.getLayoutMetrics" if !drawn => Err("timed out after 3000ms"),
                "Page.getLayoutMetrics" => Ok(json!({"cssVisualViewport": {"clientWidth": 800, "clientHeight": 600, "pageX": 0, "pageY": 100}})),
                "Page.captureScreenshot" => {
                    log.lock().unwrap().push(req["params"]["clip"].clone());
                    Err("no frame")
                }
                _ => Ok(json!({})),
            })
        });
        (d, clips)
    }

    #[test]
    fn a_region_outside_the_page_is_refused_the_same_way_everywhere() {
        let region = |x, y, w, h| crate::vision::Region { x, y, w, h };
        let app = || WebMode::AppCdp { port: 1, ws_path: "/test".into() };
        // Only the frame of an agent's own tab shows the scrollbar.
        for (mode, width) in [(WebMode::Agent, 1630), (app(), 1600), (WebMode::LiveCdp, 1600)] {
            let (d, clips) = page(mode, true);
            for r in [region(width, 0, 10, 10), region(0, 1200, 10, 10), region(5000, 5000, 10, 10)] {
                let want = format!("region is outside the {width}x1200 target");
                assert_eq!(d.capture_region("7", r).err().unwrap(), want);
                assert_eq!(d.capture_crop_encoded("7", Some(r), 512).err().unwrap(), want);
            }
            assert!(clips.lock().unwrap().is_empty(), "nothing was shot");
            // The edge pixel is inside, and a region that hangs over is cut.
            for r in [region(width - 2, 1198, 100, 100), region(width - 2, 1198, 2, 2)] {
                assert!(d.capture_region("7", r).err().unwrap().contains("no frame"));
                assert!(d.capture_crop_encoded("7", Some(r), 512).err().unwrap().contains("no frame"));
            }
            for clip in clips.lock().unwrap().iter() {
                assert_eq!([&clip["x"], &clip["y"], &clip["width"], &clip["height"]].map(|v| v.as_f64().unwrap()), [f64::from(width) / 2.0 - 1.0, 699.0, 1.0, 1.0]);
            }
        }
    }

    #[test]
    fn a_users_tab_without_a_layout_goes_to_the_mirror_and_another_page_is_still_shot() {
        let region = crate::vision::Region { x: 0, y: 0, w: 10, h: 10 };
        let (d, clips) = page(WebMode::LiveCdp, false);
        for e in [d.capture("7").err(), d.capture_region("7", region).err(), d.capture_crop_encoded("7", None, 512).err()] {
            let e = e.unwrap();
            assert!(e.starts_with("BACKGROUND_TAB:"), "{e}");
        }
        assert!(clips.lock().unwrap().is_empty());
        let (d, clips) = page(WebMode::AppCdp { port: 1, ws_path: "/test".into() }, false);
        assert!(d.capture_region("7", region).err().unwrap().contains("no frame"));
        assert_eq!(clips.lock().unwrap().len(), 1);
    }

    #[test]
    fn snapshot_rows_borrow_the_payload_and_skip_malformed_entries() {
        let v = json!({"els": [null, ["short"], ["k", "btn", "Купить", null, ["disabled", 0, "focused"], -2, 4, 8, 12]]});
        let row = element_rows(&v).next().unwrap();
        assert!(std::ptr::eq(row, v["els"][2].as_array().unwrap()));
        let elements = snapshot_elements(&v, 1.25);
        assert_eq!(elements.len(), 1);
        let e = &elements[0];
        assert_eq!(e.name, "Купить");
        assert_eq!(e.flags.0, Flags::DISABLED | Flags::FOCUSED);
        assert_eq!((e.rect.x, e.rect.y, e.rect.w, e.rect.h), (-2.5, 5.0, 10.0, 15.0));
        assert!(snapshot_elements(&json!({"els": false}), 1.0).is_empty());
    }

    #[test]
    fn jpeg_dimensions_parses_real_encoded_jpeg() {
        let (w, h) = (320u16, 180u16);
        let rgba = vec![128u8; (w as usize) * (h as usize) * 4];
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 80)
            .encode(&rgba, w, h, jpeg_encoder::ColorType::Rgba)
            .unwrap();
        assert_eq!(jpeg_dimensions(&out), Some((320, 180)));
        assert_eq!(jpeg_dimensions(b"not a jpeg"), None);
    }
}

#[test]
fn crop_scale_counts_device_pixels_once() {
    for dpr in [1.0, 1.25, 2.0, 3.0] {
        let scale = cdp_clip_scale(1100., 1720., dpr, 1280);
        assert_eq!((1720. * dpr * scale).round(), 1280.);
        assert_eq!(cdp_clip_scale(400., 300., dpr, 1280), 1.);
    }
    assert_eq!(cdp_clip_scale(512., 300., f64::NAN, 256), 0.5);
    assert_eq!(capture_timeout(true), Duration::from_secs(4));
    assert_eq!(capture_timeout(false), Duration::from_secs(20));
}
