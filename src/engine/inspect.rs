//! The observe, vision and net tools.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Content, Driver, Engine, Kind, TEXT_MAX, TargetInfo, ToolOutput, arg_str, lock_or_recover};
use crate::model::{self, Snapshot};
use crate::session::Session;

impl Engine {
    // ---------- observe ----------

    pub(super) fn tool_observe(&self, session: u64, args: &Value) -> Result<ToolOutput, String> {
        let ids = super::target_ops::arg_str_list(args, "target_ids", "target_id", "observe")?;
        if ids.len() > 12 {
            return Err("observe accepts at most 12 targets in one batch".into());
        }
        if ids.len() == 1 {
            return self.observe_one(session, &ids[0], args);
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let out_slots: std::sync::Mutex<Vec<Option<Result<ToolOutput, String>>>> =
            std::sync::Mutex::new((0..ids.len()).map(|_| None).collect());
        let workers = ids.len().min(crate::workers::POOL.effective_limit().max(2));
        crate::workers::without_slot(|| {
            std::thread::scope(|s| {
                for _ in 0..workers {
                    let next = &next;
                    let out_slots = &out_slots;
                    let ids = &ids;
                    s.spawn(move || loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= ids.len() {
                            break;
                        }
                        let res = self.observe_one(session, &ids[idx], args);
                        lock_or_recover(out_slots)[idx] = Some(res);
                    });
                }
            });
        });
        let results: Vec<Result<ToolOutput, String>> = out_slots
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err("observe worker panicked".into())))
            .collect();
        let mut combined = String::new();
        let mut images = Vec::new();
        let mut ok_count = 0usize;
        for (i, r) in results.into_iter().enumerate() {
            if i > 0 {
                combined.push_str("\n---\n");
            }
            match r {
                Ok(o) => {
                    ok_count += 1;
                    for c in o.content {
                        match c {
                            Content::Text(t) => combined.push_str(t.trim_end()),
                            Content::Image { data, mime } => images.push(Content::Image { data, mime }),
                        }
                    }
                }
                Err(e) => {
                    let _ = write!(combined, "error observing {}: {e}", ids[i]);
                }
            }
        }
        if ok_count == 0 {
            return Err(combined);
        }
        let mut content = vec![Content::Text(combined)];
        content.extend(images);
        Ok(ToolOutput { content, is_error: false })
    }

    fn observe_one(&self, session: u64, id: &str, args: &Value) -> Result<ToolOutput, String> {
        let (info, d) = self.resolve(id)?;
        self.touch_target(Some(session), id, true);
        let lock = self.op_lock(id);
        let _g = lock_or_recover(&lock);
        let mode = arg_str(args, "mode").unwrap_or("auto");
        if mode == "parse" {
            let query = arg_str(args, "find").map(str::trim).filter(|s| !s.is_empty()).unwrap_or("auto");
            return Ok(ToolOutput::text(d.parse(&info.handle, query)?.data.to_string()));
        }
        if mode == "styles" {
            let query = arg_str(args, "find").map(str::trim);
            let resolved = if let Some(q) = query
                && let Ok(n) = q.strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap_or(q).parse::<u32>()
            {
                Some(format!("key={}", self.key_of(id, n)?))
            } else { None };
            return d.styles(&info.handle, resolved.as_deref().or(query))?
                .map(ToolOutput::text).ok_or_else(|| "mode=styles works on browser/CDP targets only".into());
        }
        if mode == "text" {
            let mut t = if let Some(find) = arg_str(args, "find") {
                if let Some((px, py)) = parse_xy_find(find) {
                    d.text_at(&info.handle, &super::Pointer::Pixel(px, py))?
                } else {
                    let (_, snap) = self.snap(id, &info, d.as_ref(), false)?;
                    let needle = find.to_lowercase();
                    if let Some(el) = snap.elements.iter().find(|e| e.name.to_lowercase().contains(&needle))
                        && let Ok(key) = self.key_of(id, el.id)
                    {
                        d.text_at(&info.handle, &super::Pointer::Key(key))?
                    } else {
                        filter_text_by_find(&d.text(&info.handle)?, &needle)
                    }
                }
            } else {
                d.text(&info.handle)?
            };
            if t.trim().is_empty()
                && matches!(info.kind, Kind::Window | Kind::Session(_) | Kind::Tab | Kind::AppCdp)
                && let Ok(frame) = d.capture(&info.handle)
            {
                let full = crate::vision::Region { x: 0, y: 0, w: frame.width, h: frame.height };
                if let Ok(lines) = crate::vision::ocr_cached(id, &frame, full, &info.title) {
                    let joined = lines.into_iter().map(|l| l.text).filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("\n");
                    t = match arg_str(args, "find").filter(|f| parse_xy_find(f).is_none()) {
                        Some(find) => filter_text_by_find(&joined, &find.to_lowercase()),
                        None => joined,
                    };
                }
            }
            let clipped = model::clip_lines(&t, TEXT_MAX);
            let more = if clipped.ends_with('…') && !t.trim_end().ends_with('…') { "\n(text clipped)" } else { "" };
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
        let budget = if mode == "all" { Some(12_000) } else { Some(model::FULL_BUDGET_CHARS) };
        let force_full = mode == "full" || mode == "all";
        let mut rendered = self.render_for_budget(session, id, rev, &snap, force_full, budget);
        let pixel_only = match info.kind {
            Kind::Window | Kind::Session(_) => crate::profile::is_pixel_only_tree(&snap.elements),
            Kind::Tab | Kind::AppCdp => snap.elements.is_empty(),
            Kind::User => false,
        };
        if pixel_only && matches!(mode, "auto" | "full") {
            let pkey = (session, id.to_string());
            let prev_hash = if force_full { None } else { lock_or_recover(&self.pixel_baselines).get(&pkey).copied() };
            let remote_same = matches!(info.kind, Kind::Session(_))
                && prev_hash.is_some_and(|ph| d.region_hash(&info.handle, None).ok() == Some(ph));
            if remote_same {
                let _ = writeln!(rendered, "pixels: unchanged");
            } else if let Ok(frame) = d.capture(&info.handle) {
                let cur_hash = crate::vision::region_hash(&frame, None);
                if prev_hash == Some(cur_hash) {
                    let _ = writeln!(rendered, "pixels: unchanged");
                } else {
                    lock_or_recover(&self.pixel_baselines).insert(pkey, cur_hash);
                    if let Some(summary) = crate::vision::summarize_pixel_target(id, &frame, &info.title) {
                        let _ = writeln!(rendered, "{summary}");
                    }
                }
            }
        }
        let errs = self.take_errors_for(session, id, d.as_ref(), &info.handle);
        if !errs.is_empty() {
            let _ = writeln!(rendered, "errors: {}", errs.join(" | "));
        }
        let dls = self.take_downloads_for(session, &info, d.as_ref());
        if !dls.is_empty() {
            let _ = writeln!(rendered, "downloads: {}", dls.join(" | "));
        }
        let mut content = Vec::new();
        if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp)
            && let Some((summary, data, mime)) = self.captcha_crop(&info, d.as_ref(), &snap, false)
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
    pub(super) fn captcha_crop(&self, info: &TargetInfo, d: &dyn Driver, snap: &Snapshot, had_captcha_action: bool) -> Option<(String, String, String)> {
        let tiles: Vec<&model::Element> = snap
            .elements
            .iter()
            .filter(|e| e.role == model::Role::Button && e.name.starts_with("tile "))
            .collect();
        let iframe_region = d.captcha_challenge_region(&info.handle, had_captcha_action);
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
        if tiles.len() >= 4 {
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
            let tile_list: String = tiles
                .iter()
                .map(|t| format!("[{}] {}", t.id, t.name))
                .collect::<Vec<_>>()
                .join(", ");
            let summary = format!(
                "captcha grid ({w}x{h}, ids stamped on tiles — click matching tile ids + submit in ONE act call, no vision/observe needed): {tile_list}{verify_part}"
            );
            return Some((summary, b64, mime.to_string()));
        }
        let rc = crate::vision::captcha_crop_ruled_b64(&frame, local_region, (ox, oy)).ok()?;
        let (b64, mime, w, h, lp, tp) = (rc.b64, rc.mime, rc.width, rc.height, rc.left_pad, rc.top_pad);
        let gap_hint = crate::vision::gap::detect_puzzle_gap(&frame, local_region, (ox, oy)).map_or_else(String::new, |g| {
            format!(" | hint: likely 2D puzzle slot x≈{} (piece x≈{}, dx≈{:+}px, conf={:.2}; verify visually)", g.slot_x, g.piece_x, g.dx, g.confidence)
        });
        crate::log!(
            "captcha crop ruled {}: {}x{} {} ~{}B cap={}ms{}",
            info.handle,
            w,
            h,
            mime,
            (b64.len() / 4) * 3,
            cap_ms,
            if gap_hint.is_empty() { "" } else { " gap_hint=yes" }
        );
        let summary = format!(
            "captcha challenge ({w}x{h} with outer target-px ruler — read x,y straight from the top/left ruler borders and pass directly to act click/drag, no vision needed; inner image starts at {lp},{tp}){gap_hint}{verify_part}"
        );
        Some((summary, b64, mime.to_string()))
    }

    // ---------- vision ----------

    pub(super) fn tool_vision(&self, session: &Session, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("vision needs target_id")?;
        let mode = arg_str(args, "mode").ok_or("vision needs mode")?;
        let region = arg_str(args, "region").map(crate::vision::parse_region).transpose()?;
        let (info, d) = self.resolve(id)?;
        let lock = self.op_lock(id);
        let mut guard = Some(lock_or_recover(&lock));
        let max_side = args.get("max_side").and_then(Value::as_u64)
            .map_or(crate::vision::CROP_MAX_SIDE, |n| n.clamp(256, 1920) as u32);
        // Decouple pixel capture from UIA/DOM: desktop/isolated windows never block vision on a
        // busy UI thread (e.g. OpenGL shader compilation); web tabs reuse cached snapshot when present.
        let (rev, cached_snap): (u64, Option<std::sync::Arc<Snapshot>>) = {
            let cached = self.views.lock().unwrap().get(id).and_then(|v| v.latest());
            match cached {
                Some((r, s)) => (r, Some(s)),
                None if matches!(info.kind, Kind::Window | Kind::Session(_)) => (0, None),
                None => match self.snap(id, &info, d.as_ref(), false) {
                    Ok((r, s)) => (r, Some(s)),
                    Err(_) => (0, None),
                },
            }
        };
        let mut rendered_via_mirror: Option<String> = None;
        let mut mirror_err: Option<String> = None;
        if mode == "crop"
            && let Some(fast) = d.capture_crop_encoded(&info.handle, region, max_side)
        {
            match fast {
                Ok(ec) => {
                    let fmt = ec.mime.strip_prefix("image/").unwrap_or(ec.mime);
                    let note = if ec.out_w == ec.tw && ec.out_h == ec.th {
                        format!(
                            "{id} rev {rev} crop {},{} {}x{} ({} bytes {fmt}). Image pixel (px,py) = target ({} + px, {} + py)",
                            ec.tx, ec.ty, ec.tw, ec.th, ec.byte_len, ec.tx, ec.ty
                        )
                    } else {
                        format!(
                            "{id} rev {rev} crop {},{} {}x{} -> {}x{} ({} bytes {fmt}). Image pixel (px,py) = target ({} + px*{}/{}, {} + py*{}/{})",
                            ec.tx, ec.ty, ec.tw, ec.th, ec.out_w, ec.out_h, ec.byte_len, ec.tx, ec.tw, ec.out_w, ec.ty, ec.th, ec.out_h
                        )
                    };
                    return Ok(ToolOutput {
                        content: vec![
                            Content::Text(note),
                            Content::Image { data: ec.data_b64, mime: ec.mime.into() },
                        ],
                        is_error: false,
                    });
                }
                Err(e) if info.kind == Kind::User && (e.contains("BACKGROUND_TAB") || e.contains("background tabs")) => {
                    mirror_err = Some(e);
                }
                // A second capture of a stuck tab would only wait out the same timeout again.
                Err(e) if e.contains("no answer in") || e.contains("timed out") => return Err(e),
                Err(_) => {}
            }
        }
        let (frame, cap_ox, cap_oy) = match if let Some(e) = mirror_err {
            Err(e)
        } else if mode == "crop"
            && let Some(r) = region
        {
            d.capture_region(&info.handle, r)
        } else {
            d.capture(&info.handle).map(|f| (f, 0, 0))
        } {
            Ok(f) => f,
            Err(e) if info.kind == Kind::User && (e.contains("BACKGROUND_TAB") || e.contains("background tabs")) => {
                let host = d.page_host(&info.handle).unwrap_or_default();
                let allowed = !host.is_empty() && (self.cfg.session_sync_allowed(&host) || self.confirm_host(
                    session, &self.session_sync_grants, &host,
                    &format!("Allow cua-mcp to copy cookies and storage for {host} into an ephemeral hidden browser context to render this background tab?"),
                    &lock, &mut guard,
                ).is_ok());
                if allowed && d.page_host(&info.handle).as_deref() == Some(&host) {
                    let sess = d.export_session(&info.handle)?;
                    let permit = super::MirrorPermit(&host);
                    if !permit.allows(&sess.url, &sess.origin) {
                        let label = crate::net::host_of(&sess.url).unwrap_or_else(|| "unknown".into());
                        return Err(format!("refused to mirror background tab after navigation to non-allowlisted host ({label}) or origin mismatch; check session_sync_allowlist"));
                    }
                    crate::log!("vision: {id} rendered through the mirror: {e}");
                    let web = self.driver(Kind::Tab)?;
                    let f = web.render_session(permit, &sess)?;
                    rendered_via_mirror = Some(host);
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
        if let Some(snap) = cached_snap.as_ref() {
            for e in snap.elements.iter().take(60) {
                hint.push(' ');
                hint.push_str(&e.name);
            }
        }
        let mut out = if mode == "crop" {
            let req = region.unwrap_or(crate::vision::Region { x: 0, y: 0, w: frame.width, h: frame.height });
            let local = crate::vision::Region {
                x: req.x.saturating_sub(cap_ox),
                y: req.y.saturating_sub(cap_oy),
                w: req.w.min(frame.width.saturating_sub(req.x.saturating_sub(cap_ox))).max(1),
                h: req.h.min(frame.height.saturating_sub(req.y.saturating_sub(cap_oy))).max(1),
            };
            crate::vision::run_crop_offset(id, rev, local, (cap_ox, cap_oy), &frame, max_side)?
        } else {
            crate::vision::run(id, rev, mode, region, &frame, &hint, &self.cfg.games)?
        };
        if let Some(host) = rendered_via_mirror {
            out.push_line(&format!("note: rendered via hidden agent browser (synced session for {host})"));
        }
        if let Some(os_now) = d.desktop_state(&info.handle) {
            let last_act = self.last_act_os.lock().unwrap().get(id).cloned();
            out.push_line(&super::format_vision_os_summary(&os_now, last_act.as_ref()));
        }
        Ok(out)
    }

    // ---------- net ----------

    pub(super) fn tool_net(&self, sess: &Session, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("net needs target_id")?;
        let action = arg_str(args, "action").ok_or("net needs action")?;
        let (info, d) = self.resolve(id)?;
        if !(matches!(info.kind, Kind::Tab | Kind::User)
            || info.kind == Kind::AppCdp && matches!(action, "get" | "list" | "block" | "mock"))
        {
            return Err("net works on browser tabs only".into());
        }
        let tab_host = d.page_host(&info.handle);
        match action {
            "list" => Ok(ToolOutput::text(d.net_list(&info.handle, arg_str(args, "filter"))?)),
            "downloads" => Ok(ToolOutput::text(d.downloads_list(&info.handle)?)),
            "block" => {
                let url = arg_str(args, "url").map(str::trim).filter(|s| !s.is_empty());
                let filter = arg_str(args, "filter").map(str::trim).filter(|s| !s.is_empty());
                if !lists_rules(url, filter) {
                    self.lease(sess.id, id)?;
                }
                d.net_block(&info.handle, url, filter).map(ToolOutput::text)
            }
            "mock" => {
                let url = arg_str(args, "url").map(str::trim).filter(|s| !s.is_empty());
                let filter = arg_str(args, "filter").map(str::trim).filter(|s| !s.is_empty());
                let method = arg_str(args, "method").map(str::trim).filter(|s| !s.is_empty());
                let headers = arg_str(args, "headers").map(str::trim).filter(|s| !s.is_empty());
                let body = arg_str(args, "body");
                let status = match args.get("n") {
                    Some(v) => {
                        let code = v.as_u64().ok_or("mock status n must be an integer 100..599")?;
                        if !(100..=599).contains(&code) {
                            return Err("mock status n must be in 100..599".into());
                        }
                        Some(code as u16)
                    }
                    None => None,
                };
                if !lists_rules(url, filter) {
                    self.lease(sess.id, id)?;
                }
                let spec = super::NetMockSpec { url, method, status, headers, body, filter };
                d.net_mock(&info.handle, &spec).map(ToolOutput::text)
            }
            "cookies" => {
                let url = arg_str(args, "url").map(str::trim).filter(|s| !s.is_empty());
                let filter = arg_str(args, "filter").map(str::trim).filter(|s| !s.is_empty());
                let headers = arg_str(args, "headers").map(str::trim).filter(|s| !s.is_empty());
                let body = arg_str(args, "body").map(str::trim).filter(|s| !s.is_empty());
                let op = filter.unwrap_or("list").to_ascii_lowercase();
                let mutating = matches!(op.as_str(), "set" | "delete" | "del" | "remove" | "clear");
                if mutating {
                    self.lease(sess.id, id)?;
                }
                let host = url
                    .and_then(crate::net::host_of)
                    .or_else(|| tab_host.clone())
                    .unwrap_or_default();
                if info.kind == Kind::User && !super::auth::is_local_host(&host) && !self.net_write_host_allowed(&host) {
                    let verb = if mutating { format!("modify ({op})") } else { "read".into() };
                    let target_label = if host.is_empty() { "your live Chrome tab".into() } else { host.clone() };
                    let allow_hint = if host.is_empty() {
                        String::new()
                    } else {
                        format!(" (or allow via: cua-mcp net allow {host})")
                    };
                    let gkey = (sess.id, host.clone(), format!("COOKIES:{op}"));
                    let now = Instant::now();
                    let granted = {
                        let mut g = lock_or_recover(&self.net_write_grants);
                        g.retain(|_, exp| *exp > now);
                        g.get(&gkey).is_some_and(|exp| *exp > now)
                    };
                    if !granted {
                        let msg = format!("Allow the agent to {verb} browser cookies for {target_label}?");
                        match sess.elicit_confirm(&msg, Duration::from_secs(120)) {
                            Ok(true) => {
                                let ttl = self.cfg.auth_grant_secs;
                                if ttl > 0 {
                                    lock_or_recover(&self.net_write_grants).insert(gkey, Instant::now() + Duration::from_secs(ttl));
                                }
                            }
                            Ok(false) => return Err(format!("the user declined cookie access on {target_label}{allow_hint}")),
                            Err(e) => return Err(format!("cookies blocked: {e}{allow_hint}")),
                        }
                    }
                }
                d.net_cookies(&info.handle, url, filter, headers, body, info.kind == Kind::Tab)
                    .map(ToolOutput::text)
            }
            "get" => {
                let filter = arg_str(args, "filter").unwrap_or("").trim();
                if let Some(value) = args.get("n") {
                    let n = value.as_u64().ok_or("get needs a numeric request n")?;
                    let (entry, body) = d.net_body(&info.handle, n)?;
                    return crate::web::bodies::display(&entry, &body, filter, tab_host.as_deref(), &self.cfg).map(ToolOutput::text);
                }
                if filter.is_empty() || filter.eq_ignore_ascii_case("full") {
                    return Err("get needs n from net list or a search filter".into());
                }
                d.net_grep(&info.handle, filter, tab_host.as_deref(), &self.cfg).map(ToolOutput::text)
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
                if !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS") && !self.net_write_host_allowed(&host) {
                    let allow_hint = format!(" (or allow non-GET on this domain via: cua-mcp net allow {host})");
                    let gkey = (sess.id, host.clone(), method.clone());
                    let now = Instant::now();
                    let granted = {
                        let mut g = lock_or_recover(&self.net_write_grants);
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
                                    lock_or_recover(&self.net_write_grants).insert(gkey, Instant::now() + Duration::from_secs(ttl));
                                }
                            }
                            Ok(false) => return Err(format!("the user declined {method} {url}{allow_hint}")),
                            Err(e) => return Err(format!("{method} not sent: {e}{allow_hint}")),
                        }
                    }
                }
                let (final_url, resp) = {
                    let _permit = self.net_guard.acquire(url, info.kind == Kind::User, true)?;
                    d.net_fetch(&info.handle, url, &method, headers, body)?
                };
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

fn parse_xy_find(s: &str) -> Option<(f64, f64)> {
    let (xs, ys) = s.trim().split_once(',')?;
    let x: f64 = xs.trim().parse().ok()?;
    let y: f64 = ys.trim().parse().ok()?;
    (x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0).then_some((x, y))
}

fn filter_text_by_find(full: &str, needle: &str) -> String {
    let lines: Vec<&str> = full.lines().collect();
    let mut keep = vec![false; lines.len()];
    for (i, line) in lines.iter().enumerate() {
        if line.to_lowercase().contains(needle) {
            let start = i.saturating_sub(2);
            let end = (i + 2).min(lines.len().saturating_sub(1));
            for slot in &mut keep[start..=end] {
                *slot = true;
            }
        }
    }
    let out: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| keep[i].then_some(*l))
        .collect();
    if out.is_empty() {
        format!("(no lines matching \"{needle}\")")
    } else {
        out.join("\n")
    }
}

/// Whether a `net` block or mock call only shows the rules.
fn lists_rules(url: Option<&str>, filter: Option<&str>) -> bool {
    filter.map_or(url.is_none(), |f| f.eq_ignore_ascii_case("list"))
}
