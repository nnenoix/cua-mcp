//! Navigation and tabs: URLs, history, open/close/list, tab groups, settle and waits, viewport resize.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::cdp::{self, Cdp};
use super::{NAV_TIMEOUT, T_CALL, T_SETUP, WebDriver, WebMode, park_browser_windows, parse_frame_key};
use crate::config::ChromeMode;
use crate::engine::{DCond, Kind, TargetInfo};

pub(super) fn normalize_url(u: &str) -> String {
    let u = u.trim();
    let low = u.to_ascii_lowercase();
    if u.contains("://") || low.starts_with("about:") || low.starts_with("data:") || low.starts_with("file:") {
        u.to_string()
    } else {
        format!("https://{u}")
    }
}

pub(super) fn validate_nav_url(u: &str) -> Result<String, String> {
    if u.chars().any(char::is_control) {
        return Err("blocked URL: contains control characters".into());
    }
    let raw = u.trim();
    if raw.is_empty() {
        return Err("blocked URL: empty navigation URL".into());
    }
    let raw_low = raw.to_ascii_lowercase();
    if let Some((scheme, rest)) = raw_low.split_once(':') {
        let is_port = !rest.starts_with("//") && rest.chars().next().is_some_and(|c| c.is_ascii_digit());
        let valid_scheme = !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        let allowed = matches!(scheme, "http" | "https" | "data") || raw_low == "about:blank";
        if !is_port && valid_scheme && !allowed {
            return Err(format!("blocked URL scheme '{scheme}:': only http://, https://, data:, and about:blank are allowed"));
        }
    }
    let norm = normalize_url(raw);
    let low = norm.to_ascii_lowercase();
    if low.starts_with("http://") || low.starts_with("https://") || low == "about:blank" || low.starts_with("data:") {
        Ok(norm)
    } else {
        Err(format!("blocked URL scheme in '{u}': only http://, https://, data:, and about:blank are allowed"))
    }
}

pub(crate) fn local_file(kind: Kind, raw: &str) -> Result<Option<(String, String)>, String> {
    let url = raw.trim();
    if !url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        return Ok(None);
    }
    if kind != Kind::Tab {
        return Err("blocked URL: file:// is only available in isolated agent tabs (t*)".into());
    }
    // Split before decoding: `%3F` and `%23` belong to the file name.
    let (url, suffix) = url.split_at(url.find(['?', '#']).unwrap_or(url.len()));
    let rest = url[5..].strip_prefix("//").ok_or("blocked non-local file authority")?;
    let encoded = match rest.get(..9) {
        Some(host) if host.eq_ignore_ascii_case("localhost") => &rest[9..],
        _ => rest,
    };
    if !encoded.starts_with('/') {
        return Err("blocked non-local file authority".into());
    }
    let mut bytes = encoded.bytes();
    let mut decoded = Vec::new();
    while let Some(b) = bytes.next() {
        decoded.push(if b == b'%' {
            let mut hex = || bytes.next().and_then(|b| (b as char).to_digit(16)).ok_or("bad file URL escape");
            (hex()? * 16 + hex()?) as u8
        } else { b });
    }
    let path = String::from_utf8(decoded).map_err(|_| "invalid UTF-8 file URL")?;
    if raw.chars().any(char::is_control) || path.chars().any(char::is_control)
        || path.starts_with("//") || path.contains('\\') || path.split('/').any(|v| v == "..")
    {
        return Err("blocked UNC, traversal or control character in file URL".into());
    }
    #[cfg(windows)]
    let path = {
        let p = &path[1..];
        if !p.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || p.get(1..3) != Some(":/") || p[3..].contains(':')
        {
            return Err("expected file:///C:/... on a local drive".into());
        }
        p.to_owned()
    };
    // Windows drops trailing dots and spaces, so such a name opens another file than it says.
    if path.ends_with(|c: char| c.is_whitespace() || cfg!(windows) && c == '.') || !std::path::Path::new(&path).is_file() {
        return Err("file URL must point to a regular local file".into());
    }
    let mut canonical = super::parse_upload_paths(&path)?.remove(0);
    // The canonical name too: a symbolic link may lead to a shortcut.
    if [&path, &canonical].iter().any(|p| std::path::Path::new(p).extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))) {
        return Err("blocked file URL: Chrome follows a .lnk shortcut to another file".into());
    }
    if cfg!(windows) {
        canonical[..1].make_ascii_uppercase();
    }
    let mut clean = String::from(if cfg!(windows) { "file:///" } else { "file://" });
    let path = canonical.replace('\\', "/");
    let path = path.bytes().map(|b| (b, b.is_ascii_alphanumeric() || b"-_.~/:".contains(&b)));
    for (b, plain) in path.chain(suffix.bytes().map(|b| (b, b.is_ascii_graphic()))) {
        if plain {
            clean.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(clean, "%{b:02X}");
        }
    }
    Ok(Some((canonical, clean)))
}

impl WebDriver {
    fn checked_url(&self, url: &str) -> Result<String, String> {
        match local_file(self.kind(), url)? {
            Some((_, clean)) if clean == url => Ok(clean),
            Some(_) => Err("file path changed during authorization".into()),
            None => validate_nav_url(url),
        }
    }

    /// One awaited `__cua.waitQuiet` (resolved by the page's own mutations) in place of polling the
    /// fingerprint; false when the page could not run it and the caller should poll.
    fn wait_quiet(&self, handle: &str, deadline: Instant) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        let Ok((cdp, sid, ps)) = self.attach(handle) else { return false };
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(ctx) = self.context(&cdp, &sid, &ps, left.min(T_SETUP)) else { return false };
        let left = deadline.saturating_duration_since(Instant::now());
        // Only the user's Chrome throttles a background tab's timers; the agent's runs with them off.
        let expr = format!("__cua.waitQuiet(80, {}, 30, {})", left.as_millis(), self.is_live());
        let params = json!({"expression": expr, "contextId": ctx, "returnByValue": true, "awaitPromise": true});
        let r = cdp.call_unless(Some(&sid), "Runtime.evaluate", params, left + Duration::from_millis(100), || {
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            d.closed || d.dialog.is_some() || crate::workers::is_cancelled()
        });
        quiet_settled(&r)
    }

    pub(super) fn navigate(&self, target: &str, url: &str) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let (loads, dom_loads, prev_url) = {
            let d = ps.data.lock().unwrap();
            (d.loads, d.dom_loads, d.url.clone())
        };
        let cmd = url.trim().to_ascii_lowercase();
        let wait_nav = |cdp_loads: u64, cdp_dom: u64, allow_spa: bool| {
            ps.wait_until(Instant::now() + NAV_TIMEOUT, |d| {
                d.loads > cdp_loads || d.dom_loads > cdp_dom || (allow_spa && d.url != prev_url) || d.closed
            });
            let need_load = {
                let d = ps.data.lock().unwrap();
                d.loads == cdp_loads && !d.closed
            };
            if need_load {
                ps.wait_until(Instant::now() + Duration::from_millis(400), |d| d.loads > cdp_loads || d.closed);
            }
        };
        if cmd == "reload" {
            cdp.call(Some(&sid), "Page.reload", json!({}), NAV_TIMEOUT)?;
            wait_nav(loads, dom_loads, false);
            return Ok(());
        }
        if cmd == "back" || cmd == "forward" {
            let h = cdp.call(Some(&sid), "Page.getNavigationHistory", json!({}), T_CALL)?;
            let idx = h["currentIndex"].as_i64().ok_or("no navigation history")?;
            let entries = h["entries"].as_array().ok_or("no navigation history entries")?;
            let want = if cmd == "back" { idx - 1 } else { idx + 1 };
            if want < 0 || (want as usize) >= entries.len() {
                return Err(format!("no {cmd} history entry"));
            }
            let entry_id = entries[want as usize]["id"].as_i64().ok_or("bad history entry id")?;
            cdp.call(Some(&sid), "Page.navigateToHistoryEntry", json!({"entryId": entry_id}), NAV_TIMEOUT)?;
            wait_nav(loads, dom_loads, true);
            return Ok(());
        }
        let target_url = self.checked_url(url)?;
        let r = cdp.call(Some(&sid), "Page.navigate", json!({"url": target_url}), NAV_TIMEOUT)?;
        if let Some(e) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("navigation failed: {e}"));
        }
        if r.get("loaderId").is_some() {
            // Wake as soon as the DOM is parsed (`domContentEventFired`) or full load finishes,
            // then give `loadEventFired` at most 400ms grace so slow third-party images/analytics
            // never block navigation for 5-7s; `settle()` handles SPA hydration afterwards.
            wait_nav(loads, dom_loads, false);
        }
        Ok(())
    }

    fn cond_js(&self, c: &DCond) -> String {
        let v = match c {
            DCond::Text(t) => json!({"k": "text", "v": t}),
            DCond::NoText(t) => json!({"k": "notext", "v": t}),
            DCond::Url(t) => json!({"k": "url", "v": t}),
            DCond::Title(t) => json!({"k": "title", "v": t}),
            DCond::Exists(k) => json!({"k": "exists", "key": k}),
            DCond::Gone(k) => json!({"k": "gone", "key": k}),
            DCond::Value(k, v) => json!({"k": "value", "key": k, "v": v}),
            DCond::Changed(fp) => json!({"k": "changed", "v": fp.split('|').next().unwrap_or(fp.as_str())}),
        };
        v.to_string()
    }

    pub(super) fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let cdp = self.cdp()?;
        let r = cdp.call(None, "Target.getTargets", json!({}), T_CALL)?;
        let keep = self.keepalive();
        let hidden_mirrors: HashSet<String> = self.mirrors.lock().unwrap().clone();
        let f = filter.map(str::to_lowercase);
        Ok(r["targetInfos"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t["type"] == "page")
            .filter(|t| t["targetId"].as_str() != keep.as_deref())
            .filter(|t| t["targetId"].as_str().is_none_or(|id| !hidden_mirrors.contains(id)))
            .filter(|t| !t["url"].as_str().unwrap_or("").starts_with("devtools://"))
            .map(|t| TargetInfo {
                kind: self.kind(),
                handle: t["targetId"].as_str().unwrap_or("").to_string(),
                title: t["title"].as_str().unwrap_or("").to_string(),
                app: t["url"].as_str().unwrap_or("").to_string(),
            })
            .filter(|t| f.as_ref().is_none_or(|f| t.title.to_lowercase().contains(f) || t.app.to_lowercase().contains(f)))
            .collect())
    }

    /// Wait until a tab created with its URL shows it. Asks again instead of waiting for an event:
    /// Chrome swaps the renderer here and may never send `Page.frameNavigated`.
    pub(super) fn wait_first_document(&self, target: &str, deadline: Instant) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        loop {
            {
                let d = ps.data.lock().unwrap();
                if d.closed {
                    return Err(cdp::TAB_CLOSED.into());
                }
                if !matches!(d.url.as_str(), "" | "about:blank") {
                    return Ok(());
                }
            }
            if ps.wait_until(deadline.min(Instant::now() + Duration::from_millis(25)), |d| d.closed) {
                return Err(cdp::TAB_CLOSED.into());
            }
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the page did not open in time".into());
            }
            let ft = super::setup_call(&cdp, &sid, &ps, "Page.getFrameTree", json!({}), left.min(T_SETUP));
            let mut d = ps.data.lock().unwrap();
            // An alert can only come from the document itself.
            if d.dialog.is_some() {
                return Ok(());
            }
            let ft = match ft {
                Err(e) if timed_out(&e) && Instant::now() >= deadline => return Err("the page did not open in time".into()),
                ft => ft?,
            };
            let frame = &ft["frameTree"]["frame"];
            if let (Some(id), Some(url)) = (frame["id"].as_str(), frame["url"].as_str())
                && matches!(d.url.as_str(), "" | "about:blank")
            {
                d.main_frame = id.to_string();
                d.url = url.to_string();
            }
        }
    }

    pub(super) fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
        let validated_url = self.checked_url(url)?;
        let cdp = self.cdp()?;
        struct TargetGuard<'a> {
            driver: &'a WebDriver,
            cdp: &'a Cdp,
            tid: Option<String>,
        }
        impl Drop for TargetGuard<'_> {
            fn drop(&mut self) {
                if let Some(tid) = self.tid.take() {
                    let _ = self.cdp.call(None, "Target.closeTarget", json!({"targetId": tid}), Duration::from_secs(2));
                    self.driver.release_target(&tid, Some(self.cdp));
                }
            }
        }
        if self.is_live() {
            // Open an inactive background tab inside the user's existing browser window (no new
            // window, no focus steal). `Page.captureScreenshot` with `fromSurface: true` renders
            // inactive tabs directly while the browser window is not minimized.
            // Chrome lets an extension open a data: URL only together with a new tab.
            let with_tab = matches!(self.mode, WebMode::LiveBridge(_)) && validated_url.to_ascii_lowercase().starts_with("data:");
            let mut params = json!({"url": if with_tab { &validated_url } else { "about:blank" }, "background": true});
            if matches!(self.mode, WebMode::LiveBridge(_))
                && let Some(g) = group
            {
                params["cuaGroup"] = Value::from(g);
            }
            let r = cdp.call(None, "Target.createTarget", params, T_CALL)?;
            let tid = r["targetId"].as_str().ok_or("createTarget: no id")?.to_string();
            let mut guard = TargetGuard { driver: self, cdp: &cdp, tid: Some(tid.clone()) };
            self.opened.lock().unwrap().insert(tid.clone());
            self.attach(&tid)?;
            if !with_tab {
                self.navigate(&tid, &validated_url)?;
            }
            let ps = self.page_state(&tid)?;
            if with_tab {
                self.wait_first_document(&tid, Instant::now() + T_CALL)?;
            }
            let d = ps.data.lock().unwrap();
            let info = TargetInfo { kind: Kind::User, handle: tid, title: d.title.clone(), app: d.url.clone() };
            guard.tid = None;
            return Ok(info);
        }
        let mut p = json!({"url": "about:blank", "newWindow": true, "background": true});
        if let Some((_, ChromeMode::Parked)) = self.chrome_pid() {
            p["left"] = Value::from(crate::win::PARK_X);
            p["top"] = Value::from(crate::win::PARK_Y);
            p["width"] = Value::from(1280);
            p["height"] = Value::from(900);
        }
        let r = cdp.call(None, "Target.createTarget", p, T_CALL)?;
        let tid = r["targetId"].as_str().ok_or("createTarget: no id")?.to_string();
        let mut guard = TargetGuard { driver: self, cdp: &cdp, tid: Some(tid.clone()) };
        if let Some((pid, ChromeMode::Parked)) = self.chrome_pid() {
            park_browser_windows(pid);
        }
        self.attach(&tid)?;
        self.navigate(&tid, &validated_url)?;
        let ps = self.page_state(&tid)?;
        let d = ps.data.lock().unwrap();
        let info = TargetInfo { kind: Kind::Tab, handle: tid, title: d.title.clone(), app: d.url.clone() };
        guard.tid = None;
        Ok(info)
    }

    pub(super) fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
        if !matches!(self.mode, WebMode::LiveBridge(_)) {
            return;
        }
        if let Ok(cdp) = self.cdp() {
            let _ = cdp.send_pipelined(
                None,
                "Cua.setTabGroup",
                json!({"targetId": handle, "group": group, "move": move_tab}),
            );
        }
    }

    pub(super) fn close_tab_group(&self, group: &str) {
        if !matches!(self.mode, WebMode::LiveBridge(_)) {
            return;
        }
        let cdp = self.browser.lock().unwrap().as_ref().filter(|b| b.cdp.alive()).map(|b| b.cdp.clone());
        if let Some(cdp) = cdp {
            let _ = cdp.call(None, "Cua.closeGroup", json!({"group": group}), Duration::from_secs(3));
        }
    }

    pub(super) fn close(&self, handle: &str) -> Result<(), String> {
        if matches!(self.mode, WebMode::LiveCdp) && !self.opened.lock().unwrap().contains(handle) {
            return Err("this is one of your own tabs; cua-mcp closes only the tabs it opened".into());
        }
        let cdp = self.cdp()?;
        let reply = cdp.call(None, "Target.closeTarget", json!({"targetId": handle}), T_CALL)?;
        if reply["success"].as_bool() == Some(false) {
            return Err("browser did not close the tab".into());
        }
        self.release_target(handle, Some(&cdp));
        Ok(())
    }

    pub(super) fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let ps = self.page_state(handle)?;
        let deadline = Instant::now() + timeout;
        if let DCond::Url(u) = cond
            && ps.data.lock().unwrap().url.contains(u.as_str()) {
                return Ok(true);
            }
        if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
            return Ok(match cond {
                DCond::Text(t) => d.message.to_lowercase().contains(&t.to_lowercase()),
                DCond::Changed(_) => true,
                _ => false,
            });
        }
        // Element conditions targeting a cross-origin OOPIF run directly inside that iframe.
        let subframe_cond = match cond {
            DCond::Exists(k) => parse_frame_key(k).map(|(f, i)| (f.to_string(), json!({"k": "exists", "key": i}).to_string())),
            DCond::Gone(k) => parse_frame_key(k).map(|(f, i)| (f.to_string(), json!({"k": "gone", "key": i}).to_string())),
            DCond::Value(k, v) => parse_frame_key(k).map(|(f, i)| (f.to_string(), json!({"k": "value", "key": i, "v": v}).to_string())),
            _ => None,
        };
        if let Some((fid, sc)) = subframe_cond {
            loop {
                if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
                let left = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(250));
                let expr = if left.is_zero() { format!("__cua.check({sc})") } else { format!("__cua.wait({sc}, {})", left.as_millis()) };
                match self.eval_subframe(handle, &fid, &expr, !left.is_zero(), left + Duration::from_secs(1)) {
                    Ok(v) if v.as_bool() == Some(true) => return Ok(true),
                    Ok(_) if Instant::now() >= deadline => return Ok(false),
                    Ok(_) => {}
                    Err(e) if matches!(cond, DCond::Gone(_)) && (e.contains("iframe is gone") || e.contains(cdp::TAB_CLOSED)) => {
                        return Ok(true);
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        let subframe_has_text = |kind: &str, want: &str| -> bool {
            let expr = format!("__cua.check({})", json!({"k": kind, "v": want}));
            let ids: Vec<String> = ps.data.lock().unwrap().subframes.keys().cloned().collect();
            ids.iter().any(|fid| {
                self.eval_subframe(handle, fid, &expr, false, Duration::from_secs(1))
                    .is_ok_and(|v| v.as_bool() == Some(kind == "text"))
            })
        };
        let c = self.cond_js(cond);
        loop {
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            match cond {
                DCond::Text(needle) if subframe_has_text("text", needle) => return Ok(true),
                DCond::Changed(fp) if self.fingerprint(handle).is_ok_and(|cur| cur != *fp) => return Ok(true),
                _ => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let has_subframes = !ps.data.lock().unwrap_or_else(|e| e.into_inner()).subframes.is_empty();
            let slice = match cond {
                // Always slice Text (a dynamically mounted OOPIF can appear mid-wait).
                DCond::Text(_) => left.min(Duration::from_millis(250)),
                DCond::Changed(fp) if has_subframes || fp.contains('|') => left.min(Duration::from_millis(250)),
                DCond::NoText(_) if has_subframes => left.min(Duration::from_millis(250)),
                _ => left.min(Duration::from_millis(250)),
            };
            let expr = if slice.is_zero() { format!("__cua.check({c})") } else { format!("__cua.wait({c}, {})", slice.as_millis()) };
            match self.eval(handle, &expr, !slice.is_zero(), slice + Duration::from_secs(1)) {
                Ok(v) => {
                    if v.as_bool() == Some(true) {
                        if let DCond::NoText(needle) = cond
                            && subframe_has_text("notext", needle)
                        {
                            if Instant::now() >= deadline {
                                return Ok(false);
                            }
                            std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                            continue;
                        }
                        return Ok(true);
                    }
                    if Instant::now() >= deadline {
                        return Ok(match cond {
                            DCond::Text(needle) => subframe_has_text("text", needle),
                            DCond::Changed(fp) => self.fingerprint(handle).is_ok_and(|cur| cur != *fp),
                            _ => false,
                        });
                    }
                }
                Err(e) if e.contains("dialog") => return Ok(matches!(cond, DCond::Changed(_))),
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) fn settle(&self, handle: &str, timeout: Duration) {
        let Ok(ps) = self.page_state(handle) else { return };
        if crate::workers::is_cancelled() {
            return;
        }
        let deadline = Instant::now() + timeout;
        // Wait for DOMContentLoaded or full load (never stall on slow ads/images once DOM is ready).
        let nav_deadline = deadline.min(Instant::now() + Duration::from_millis(800));
        ps.wait_until(nav_deadline, |d| !d.loading || d.dom_loads > 0 || d.closed || d.dialog.is_some() || crate::workers::is_cancelled());
        // XHR/fetch quiet: wait briefly for fresh API requests, capping so long-polls never stall clicks.
        let xhr_deadline = deadline.min(Instant::now() + Duration::from_millis(450));
        ps.wait_until(xhr_deadline, |d| {
            d.closed
                || d.dialog.is_some()
                || crate::workers::is_cancelled()
                || d.inflight.values().all(|t| t.elapsed() > Duration::from_millis(1200))
        });
        if crate::workers::is_cancelled() || self.wait_quiet(handle, deadline) {
            return;
        }
        // Poll DOM mutation fingerprint from Rust rather than JS setTimeout: Chrome throttles
        // setTimeout in inactive background tabs to 1000 ms per tick.
        let mut last_fp: Option<String> = None;
        let mut last_change = Instant::now();
        let mut saw_mutation = false;
        loop {
            if crate::workers::is_cancelled() {
                return;
            }
            {
                let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
                if d.closed || d.dialog.is_some() {
                    return;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let left = deadline.saturating_duration_since(now).min(Duration::from_millis(500));
            let state = self
                .eval(handle, "document.readyState + '|' + __cua.fp()", false, left)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string));
            let Some(cur) = state else { return };
            let loading = cur.starts_with("loading|");
            match &last_fp {
                None => {
                    last_fp = Some(cur);
                    last_change = now;
                }
                Some(prev) if *prev != cur => {
                    last_fp = Some(cur);
                    last_change = now;
                    saw_mutation = true;
                }
                Some(_) => {
                    let quiet = if saw_mutation { Duration::from_millis(80) } else { Duration::from_millis(30) };
                    if !loading && now.duration_since(last_change) >= quiet {
                        return;
                    }
                }
            }
            let next = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(10));
            if next.is_zero() {
                return;
            }
            std::thread::sleep(next);
        }
    }

    pub(super) fn resize(&self, handle: &str, spec: &crate::engine::ResizeSpec) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        match spec {
            crate::engine::ResizeSpec::Reset => {
                cdp.call(Some(&sid), "Emulation.clearDeviceMetricsOverride", json!({}), T_CALL)?;
                ps.data.lock().unwrap().metrics = None;
                let _ = cdp.call(Some(&sid), "Emulation.setTouchEmulationEnabled", json!({"enabled": false}), T_CALL);
                Ok(())
            }
            crate::engine::ResizeSpec::Size { width, height, dpr, mobile } => {
                let metrics = json!({"width": width, "height": height, "deviceScaleFactor": dpr, "mobile": mobile});
                cdp.call(Some(&sid), "Emulation.setDeviceMetricsOverride", metrics.clone(), T_CALL)?;
                ps.data.lock().unwrap().metrics = Some(metrics);
                let _ = cdp.call(Some(&sid), "Emulation.setTouchEmulationEnabled", json!({"enabled": mobile}), T_CALL);
                Ok(())
            }
        }
    }
}

/// Whether an awaited `__cua.waitQuiet` ended the settle: it resolved, a dialog or a closed tab cut
/// it short, or the deadline passed. An exception (an older agent) or a lost context means poll.
pub(super) fn quiet_settled(r: &Result<Option<Value>, String>) -> bool {
    match r {
        Ok(Some(v)) => v.get("exceptionDetails").is_none(),
        Ok(None) => true,
        Err(e) => timed_out(e),
    }
}

/// A CDP call that got no reply: ours ran out, or the bridge extension's did.
pub(super) fn timed_out(e: &str) -> bool {
    e.contains("no answer in") || e.contains("timed out")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_the_extension_gave_up_on_ends_the_settle_too() {
        assert!(quiet_settled(&Err("Runtime.evaluate: timed out after 10000ms".into())));
        assert!(!quiet_settled(&Err("Runtime.evaluate: Execution context was destroyed.".into())));
    }

    #[test]
    fn waiting_for_the_first_document_ends_with_its_own_reason() {
        let mode = || WebMode::AppCdp { port: 1, ws_path: "/test".into() };
        let empty = |req: &Value| match req["method"].as_str().unwrap() {
            "Target.attachToTarget" => json!({"sessionId": "s1"}),
            "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "main", "url": ""}}}),
            _ => json!({}),
        };
        let d = super::super::peer_driver(mode(), move |req, _| Some(Ok(empty(req))));
        for left in [Duration::ZERO, Duration::from_millis(120)] {
            let start = Instant::now();
            assert_eq!(d.wait_first_document("7", start + left).unwrap_err(), "the page did not open in time");
            assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        }

        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let _call = crate::workers::install_call_context(cancelled, "1".into());
            let e = d.wait_first_document("7", Instant::now() + Duration::from_secs(5)).unwrap_err();
            assert!(e.contains("cancelled"), "{e}");
        }

        let mut trees = 0;
        let d = super::super::peer_driver(mode(), move |req, _| {
            if req["method"] == "Page.getFrameTree" { trees += 1; }
            (trees < 2).then(|| Ok(empty(req)))
        });
        assert_eq!(d.wait_first_document("7", Instant::now() + Duration::from_millis(300)).unwrap_err(), "the page did not open in time");

        let mut trees = 0;
        let d = super::super::peer_driver(mode(), move |req, events| {
            if req["method"] == "Page.getFrameTree" {
                trees += 1;
                if trees == 3 { events.push(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "s1", "targetId": "7"}})); }
            }
            Some(Ok(empty(req)))
        });
        assert!(d.wait_first_document("7", Instant::now() + Duration::from_secs(5)).unwrap_err().ends_with(cdp::TAB_CLOSED));
    }

    #[test]
    fn file_urls_have_one_clean_form_that_keeps_query_and_fragment() {
        let dir = std::env::temp_dir().join(format!("cua-file-url-{}", std::process::id()));
        let sub = dir.join("Program Files (x86)").join("Тест");
        std::fs::create_dir_all(&sub).unwrap();
        for name in ["page 1.html", "a#b.html"] {
            std::fs::write(sub.join(name), "x").unwrap();
        }
        let slash = if cfg!(windows) { "/" } else { "" };
        let raw_dir = format!("{slash}{}", sub.display().to_string().replace('\\', "/"));
        let clean_of = |raw: &str| {
            let (file, clean) = local_file(Kind::Tab, raw).unwrap_or_else(|e| panic!("{raw}: {e}")).unwrap();
            assert!(std::path::Path::new(&file).is_file(), "{file}");
            assert_eq!(local_file(Kind::Tab, &clean).unwrap(), Some((file, clean.clone())), "{raw}");
            clean
        };
        let page = clean_of(&format!("file://{raw_dir}/page 1.html"));
        assert!(page.ends_with("/Program%20Files%20%28x86%29/%D0%A2%D0%B5%D1%81%D1%82/page%201.html"), "{page}");
        let base = page.strip_suffix("page%201.html").unwrap();
        for raw in [
            format!("file://{raw_dir}/page%201.html"),
            format!("file://localhost{raw_dir}/page 1.html"),
            format!("FILE://LocalHost{raw_dir}/page%201.html"),
            page.replace("%D0", "%d0").replace("%28x86%29", "(x86)"),
        ] {
            assert_eq!(clean_of(&raw), page);
        }
        for (suffix, clean) in [("?q=1#frag", "?q=1#frag"), ("#t=1:20", "#t=1:20"), ("?q=../a%20b", "?q=../a%20b"), ("?q=тест x", "?q=%D1%82%D0%B5%D1%81%D1%82%20x")] {
            assert_eq!(clean_of(&format!("file://{raw_dir}/page 1.html{suffix}")), format!("{page}{clean}"));
        }
        assert_eq!(clean_of(&format!("file://{raw_dir}/a%23b.html#top")), format!("{base}a%23b.html#top"));
        let missing = |raw: &str| assert!(local_file(Kind::Tab, raw).unwrap_err().contains("regular local file"), "{raw}");
        missing(&format!("file://{raw_dir}/a#b.html"));
        if cfg!(windows) {
            // A Windows name cannot hold `?`: the escape must not turn into a query of an existing file.
            missing(&format!("file://{raw_dir}/page%201.html%3Fq=1"));
            let drive = &page[8..9];
            assert_eq!(clean_of(&page.replacen(drive, &drive.to_ascii_lowercase(), 1)), page);
        } else {
            std::fs::write(sub.join("a?b.html"), "x").unwrap();
            assert_eq!(clean_of(&format!("file://{raw_dir}/a%3Fb.html?c")), format!("{base}a%3Fb.html?c"));
        }
        missing(&format!("file://{raw_dir}"));
        missing(&format!("file://{raw_dir}/nothing.html"));
        missing(&format!("file://{raw_dir}/page%201.html%20"));
        std::fs::write(sub.join("page.LNK"), "x").unwrap();
        assert!(local_file(Kind::Tab, &format!("file://{raw_dir}/page.LNK#a")).unwrap_err().contains("shortcut"));
        if cfg!(windows) {
            for tail in [".", "..", "%2E", ".%20", "%20."] {
                missing(&format!("file://{raw_dir}/page.LNK{tail}"));
                missing(&format!("file://{raw_dir}/page 1.html{tail}#a"));
            }
        }

        let d = WebDriver::new(crate::config::Config::default());
        let url = format!("{page}?q=1#frag");
        assert_eq!(d.checked_url(&url).unwrap(), url);
        assert!(d.checked_url(&format!("file://{raw_dir}/page 1.html")).is_err(), "only the authorized form may be opened");
        assert!(local_file(Kind::User, &url).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_urls_to_servers_and_devices_are_refused_by_their_text() {
        for raw in [
            "file://server/share", "file://localhost.test/x", "file:////server/share", "file://localhost//server/share",
            "file:///%5C%5Cserver/share", "file:///%2Fserver/share", "file:////?/UNC/server/share", "file:////./pipe/x",
            "file:///%5C%5C.%5Cpipe%5Cx", "file:C:/x", "file:///C:/a/%2e%2E/b", "file:///C:/a%00",
        ] {
            let err = local_file(Kind::Tab, raw).unwrap_err();
            assert!(err.starts_with("blocked "), "{raw}: {err}");
        }
        if cfg!(windows) {
            for raw in ["file:///%3F%3F/UNC/server/share", "file:///server/share", "file:///C:/a.html:stream", "file:///C|/a.html"] {
                let err = local_file(Kind::Tab, raw).unwrap_err();
                assert!(err.contains("on a local drive"), "{raw}: {err}");
            }
        }
    }
}
