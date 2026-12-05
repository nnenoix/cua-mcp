//! The observe, vision and net tools.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Content, Driver, Engine, Kind, TEXT_MAX, TargetInfo, ToolOutput, arg_str};
use crate::model::{self, Snapshot};
use crate::session::Session;

impl Engine {
    // ---------- observe ----------

    pub(super) fn tool_observe(&self, session: u64, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("observe needs target_id")?;
        let (info, d) = self.resolve(id)?;
        self.touch_target(Some(session), id, true);
        let lock = self.op_lock(id);
        let _g = lock.lock().unwrap();
        let mode = arg_str(args, "mode").unwrap_or("auto");
        if mode == "text" {
            let t = d.text(&info.handle)?;
            let clipped = model::clip(&t, TEXT_MAX);
            let more = if t.chars().count() > TEXT_MAX { "\n(text clipped)" } else { "" };
            return Ok(ToolOutput::text(format!("{id} text:\n{clipped}{more}")));
        }
        if mode == "console" {
            return match d.console(&info.handle, id)? {
                Some(log) => Ok(ToolOutput::text(log)),
                None => Ok(ToolOutput::text(format!("{id} console: (only supported on browser tabs)"))),
            };
        }
        if mode == "layout" {
            if let Some(report) = d.layout(&info.handle, id)? {
                return Ok(ToolOutput::text(report));
            }
            let (rev, snap) = self.snap(id, &info, d.as_ref(), false)?;
            return Ok(ToolOutput::text(model::layout_audit(id, rev, &snap)));
        }
        let (rev, snap) = self.snap(id, &info, d.as_ref(), mode == "all")?;
        if let Some(find) = arg_str(args, "find") {
            let needle = find.to_lowercase();
            let mut out = format!("{id} rev {rev} find \"{find}\":\n");
            let mut n = 0;
            for e in &snap.elements {
                let hit = e.name.to_lowercase().contains(&needle)
                    || e.value.as_deref().is_some_and(|v| v.to_lowercase().contains(&needle));
                if hit {
                    model::format_element(e, &mut out);
                    out.push('\n');
                    n += 1;
                }
            }
            if n == 0 {
                out.push_str("(no match among visible elements; try mode=all)\n");
            }
            return Ok(ToolOutput::text(out));
        }
        let mut rendered = self.render_for(session, id, rev, &snap, mode == "full" || mode == "all");
        let errs = self.take_errors_for(session, id, d.as_ref(), &info.handle);
        if !errs.is_empty() {
            let _ = writeln!(rendered, "errors: {}", errs.join(" | "));
        }
        let dls = self.take_downloads_for(session, info.kind, d.as_ref());
        if !dls.is_empty() {
            let _ = writeln!(rendered, "downloads: {}", dls.join(" | "));
        }
        let mut content = Vec::new();
        if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp)
            && let Some((summary, data, mime)) = self.captcha_crop(&info, d.as_ref(), &snap)
        {
            let _ = writeln!(rendered, "{summary}");
            content.push(Content::Text(rendered));
            content.push(Content::Image { data, mime });
            return Ok(ToolOutput { content, is_error: false });
        }
        Ok(ToolOutput::text(rendered))
    }

    /// When a CAPTCHA image challenge is visible (either DOM tile grid `tile ...` or canvas-based
    /// challenge iframe such as modern hCaptcha), capture a tight JPEG crop (with Set-of-Mark `[id]`
    /// badges on tiles when present) so the model solves it in one turn without calling `vision`.
    pub(super) fn captcha_crop(&self, info: &TargetInfo, d: &dyn Driver, snap: &Snapshot) -> Option<(String, String, String)> {
        let tiles: Vec<&model::Element> = snap
            .elements
            .iter()
            .filter(|e| e.role == model::Role::Button && e.name.starts_with("tile "))
            .collect();
        let iframe_region = d.captcha_challenge_region(&info.handle);
        if tiles.len() < 4 && iframe_region.is_none() {
            return None;
        }
        let region = iframe_region.unwrap_or_else(|| {
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, 0.0f64, 0.0f64);
            for t in &tiles {
                min_x = min_x.min(t.rect.x);
                min_y = min_y.min(t.rect.y);
                max_x = max_x.max(t.rect.x + t.rect.w);
                max_y = max_y.max(t.rect.y + t.rect.h);
            }
            let x = (min_x - 20.0).max(0.0) as u32;
            let y = (min_y - 160.0).max(0.0) as u32;
            let x2 = (max_x + 20.0).ceil().max(1.0) as u32;
            let y2 = (max_y + 90.0).ceil().max(1.0) as u32;
            crate::vision::Region { x, y, w: x2.saturating_sub(x).max(1), h: y2.saturating_sub(y).max(1) }
        });
        let cap_t0 = Instant::now();
        let (frame, ox, oy) = d.capture_region(&info.handle, region).ok()?;
        let cap_ms = cap_t0.elapsed().as_millis();
        let local_region = crate::vision::Region {
            x: region.x.saturating_sub(ox),
            y: region.y.saturating_sub(oy),
            w: region.w.min(frame.width.saturating_sub(region.x.saturating_sub(ox))).max(1),
            h: region.h.min(frame.height.saturating_sub(region.y.saturating_sub(oy))).max(1),
        };
        let boxes: Vec<(u32, model::Rect, bool)> = tiles
            .iter()
            .map(|t| {
                (
                    t.id,
                    model::Rect { x: t.rect.x - ox as f64, y: t.rect.y - oy as f64, w: t.rect.w, h: t.rect.h },
                    t.flags.has(model::Flags::SELECTED),
                )
            })
            .collect();
        let (b64, mime, w, h) = crate::vision::captcha_crop_b64(&frame, local_region, &boxes).ok()?;
        crate::log!(
            "captcha crop {}: {}x{} {} ~{}B tiles={} cap={}ms",
            info.handle,
            w,
            h,
            mime,
            (b64.len() / 4) * 3,
            tiles.len(),
            cap_ms
        );
        let verify = snap.elements.iter().find(|e| {
            e.role == model::Role::Button && {
                let n = e.name.to_lowercase();
                n.contains("verify")
                    || n.contains("подтверд")
                    || n.contains("провер")
                    || n.contains("skip")
                    || n.contains("пропуст")
                    || n == "next"
                    || n == "далее"
            }
        });
        let verify_part = verify.map_or_else(String::new, |v| format!(" | submit: [{}] \"{}\"", v.id, v.name));
        let summary = if tiles.len() >= 4 {
            let tile_list: String = tiles
                .iter()
                .map(|t| format!("[{}] {}", t.id, t.name))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "captcha grid ({w}x{h}, ids stamped on tiles — click matching tile ids + submit in ONE act call, no vision/observe needed): {tile_list}{verify_part}"
            )
        } else {
            let tx = ox + local_region.x;
            let ty = oy + local_region.y;
            let map_note = if w == local_region.w && h == local_region.h {
                format!("Image pixel (px,py) = target ({tx} + px, {ty} + py)")
            } else {
                format!(
                    "Image pixel (px,py) = target ({tx} + px*{}/{w}, {ty} + py*{}/{h})",
                    local_region.w, local_region.h
                )
            };
            format!("captcha challenge ({w}x{h} — click target pixels + submit in ONE act call, no vision needed; {map_note}){verify_part}")
        };
        Some((summary, b64, mime.to_string()))
    }

    // ---------- vision ----------

    pub(super) fn tool_vision(&self, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("vision needs target_id")?;
        let mode = arg_str(args, "mode").ok_or("vision needs mode")?;
        let region = arg_str(args, "region").map(crate::vision::parse_region).transpose()?;
        let (info, d) = self.resolve(id)?;
        let lock = self.op_lock(id);
        let _g = lock.lock().unwrap();
        let (rev, snap) = self.snap(id, &info, d.as_ref(), false)?;
        let mut rendered_via_mirror: Option<String> = None;
        let (frame, cap_ox, cap_oy) = match if mode == "crop"
            && let Some(r) = region
        {
            d.capture_region(&info.handle, r)
        } else {
            d.capture(&info.handle).map(|f| (f, 0, 0))
        } {
            Ok(f) => f,
            Err(e) if info.kind == Kind::User && (e.contains("BACKGROUND_TAB") || e.contains("background tabs")) => {
                let host = d.page_host(&info.handle).unwrap_or_default();
                if !host.is_empty() && self.cfg.session_sync_allowed(&host) {
                    let sess = d.export_session(&info.handle)?;
                    // Re-verify actual exported URL and origin to prevent cross-origin redirect TOCTOU.
                    let url_host = crate::net::host_of(&sess.url);
                    let origin_host = crate::net::host_of(&sess.origin);
                    let verified_host = match (url_host, origin_host) {
                        (Some(uh), Some(oh)) if uh == oh && self.cfg.session_sync_allowed(&uh) => uh,
                        (Some(uh), None) if sess.origin.is_empty() && self.cfg.session_sync_allowed(&uh) => uh,
                        (uh, _) => {
                            let label = uh.unwrap_or_else(|| "unknown".into());
                            return Err(format!(
                                "refused to mirror background tab after navigation to non-allowlisted host ({label}); add \"{label}\" to session_sync_allowlist in config.json if intended"
                            ));
                        }
                    };
                    let web = self.driver(Kind::Tab)?;
                    let f = web.render_session(id, &sess)?;
                    rendered_via_mirror = Some(verified_host);
                    (f, 0, 0)
                } else {
                    let hint = if host.is_empty() {
                        "this tab of your browser is in the background; bring it to front or use observe mode=layout".to_string()
                    } else {
                        format!(
                            "this tab of your browser ({host}) is in the background and not drawn; add \"{host}\" to session_sync_allowlist in config.json to render it automatically in the hidden agent browser, bring the tab to front, use observe mode=layout, or sign in once with `cua-mcp browser login`"
                        )
                    };
                    return Err(hint);
                }
            }
            Err(e) => return Err(e),
        };
        let mut hint = info.title.clone();
        for e in snap.elements.iter().take(60) {
            hint.push(' ');
            hint.push_str(&e.name);
        }
        let mut out = if cap_ox != 0 || cap_oy != 0 {
            let req = region.unwrap();
            let local = crate::vision::Region {
                x: req.x.saturating_sub(cap_ox),
                y: req.y.saturating_sub(cap_oy),
                w: req.w.min(frame.width.saturating_sub(req.x.saturating_sub(cap_ox))).max(1),
                h: req.h.min(frame.height.saturating_sub(req.y.saturating_sub(cap_oy))).max(1),
            };
            crate::vision::run_crop_offset(id, rev, local, (cap_ox, cap_oy), &frame)?
        } else {
            crate::vision::run(id, rev, mode, region, &frame, &hint, &self.cfg.games)?
        };
        if let Some(host) = rendered_via_mirror {
            out.push_line(&format!("note: rendered via hidden agent browser (synced session for {host})"));
        }
        Ok(out)
    }

    // ---------- net ----------

    pub(super) fn tool_net(&self, sess: &Session, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("net needs target_id")?;
        let action = arg_str(args, "action").ok_or("net needs action")?;
        let (info, d) = self.resolve(id)?;
        if !matches!(info.kind, Kind::Tab | Kind::User) {
            return Err("net works on browser tabs only".into());
        }
        let tab_host = d.page_host(&info.handle);
        match action {
            "list" => Ok(ToolOutput::text(d.net_list(&info.handle, arg_str(args, "filter"))?)),
            "downloads" => Ok(ToolOutput::text(d.downloads_list()?)),
            "get" => {
                let n = args.get("n").and_then(Value::as_u64).ok_or("get needs n from net list")?;
                let (url, body) = d.net_body(&info.handle, n)?;
                let host = crate::net::host_of(&url).ok_or("request has no host")?;
                if !self.cfg.host_allowed(&host, tab_host.as_deref()) {
                    return Err(format!("{host} is not in net_allowlist (config.json)"));
                }
                Ok(ToolOutput::text(body))
            }
            "fetch" => {
                self.lease(sess.id, id)?;
                let url = arg_str(args, "url").ok_or("fetch needs url")?;
                let method = arg_str(args, "method").unwrap_or("GET").to_ascii_uppercase();
                let host = crate::net::host_of(url).ok_or("fetch needs an absolute http(s) url")?;
                if !self.cfg.host_allowed(&host, tab_host.as_deref()) {
                    return Err(format!("{host} is not in net_allowlist (config.json)"));
                }
                let body = arg_str(args, "body").unwrap_or("");
                let headers = arg_str(args, "headers").unwrap_or("");
                if !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS") {
                    let gkey = (sess.id, host.clone(), method.clone());
                    let now = Instant::now();
                    let granted = {
                        let mut g = self.net_write_grants.lock().unwrap();
                        g.retain(|_, exp| *exp > now);
                        g.get(&gkey).is_some_and(|exp| *exp > now)
                    };
                    if !granted {
                        let msg = format!(
                            "Allow the agent to send {method} {url}{}?",
                            if body.is_empty() { String::new() } else { format!(" with a {}-byte body", body.len()) }
                        );
                        match sess.elicit_confirm(&msg, Duration::from_secs(120)) {
                            Ok(true) => {
                                let ttl = self.cfg.auth_grant_secs;
                                if ttl > 0 {
                                    self.net_write_grants.lock().unwrap().insert(gkey, Instant::now() + Duration::from_secs(ttl));
                                }
                            }
                            Ok(false) => return Err(format!("the user declined {method} {url}")),
                            Err(e) => return Err(format!("{method} not sent: {e}")),
                        }
                    }
                }
                let (final_url, resp) = d.net_fetch(&info.handle, url, &method, headers, body)?;
                let final_host = crate::net::host_of(&final_url).ok_or("fetch redirected to an invalid URL")?;
                if !self.cfg.host_allowed(&final_host, tab_host.as_deref()) {
                    return Err(format!("fetch redirected to disallowed host {final_host} (not in net_allowlist)"));
                }
                Ok(ToolOutput::text(resp))
            }
            other => Err(format!("unknown net action '{other}'")),
        }
    }
}
