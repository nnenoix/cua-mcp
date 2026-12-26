//! The target tool (open, launch, isolate, attach, close, list, resize, vfocus) and the user tab pool.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{
    DAction, Driver, Engine, Kind, Lease, ResizeSpec, SETTLE_MS, TargetInfo, ToolOutput, app_wait, arg_str, compact_read_text, is_app_id,
    lock_or_recover, parse_resize_spec,
};
use crate::config::Isolate;
use crate::model;
use crate::session::Session;

#[derive(Clone, Copy)]
struct OpenUrlOpts<'a> {
    session: u64,
    kind: Kind,
    group: Option<&'a str>,
    read: bool,
    profile: Option<u32>,
    trim_now: bool,
    size: Option<&'a ResizeSpec>,
}

impl Engine {
    /// Where `target isolate` runs `app`: the mode asked for; else packaged apps and known real-input
    /// apps (`cfg.child_apps`) go to the child session when child sessions are on; else the configured mode.
    fn isolate_mode(&self, args: &Value, app: &str) -> Result<Isolate, String> {
        if let Some(m) = arg_str(args, "isolate") {
            return Isolate::from_name(m).ok_or_else(|| format!("isolate is desktop or child, not '{m}'"));
        }
        let child_on = || self.drivers.isolate.as_ref().is_some_and(|i| (i.child_enabled)());
        Ok(if (is_app_id(app) || self.cfg.prefers_child(app)) && child_on() {
            Isolate::Child
        } else {
            self.cfg.isolate
        })
    }

    /// Target kind for `launch` or `isolate`. When `cfg.launch_isolated` is on and isolation is
    /// available, `launch` isolates by default so newly started apps never touch the user's screen
    /// or focus (unless `isolate: "none"` is asked for, which is still refused while a game or
    /// full-screen app owns the screen).
    fn launch_kind(&self, action: &str, args: &Value, app: &str) -> Result<Kind, String> {
        let kind = if action == "isolate" {
            Kind::Session(self.isolate_mode(args, app)?)
        } else {
            match arg_str(args, "isolate") {
                Some("none") => Kind::Window,
                Some(m) => Kind::Session(Isolate::from_name(m).ok_or_else(|| format!("isolate is desktop, child or none, not '{m}'"))?),
                None if self.cfg.launch_isolated && self.drivers.isolate.is_some() => {
                    let child_on = self.drivers.isolate.as_ref().is_some_and(|i| (i.child_enabled)());
                    if is_app_id(app) && !child_on {
                        Kind::Window
                    } else {
                        Kind::Session(self.isolate_mode(args, app)?)
                    }
                }
                None => Kind::Window,
            }
        };
        if kind == Kind::Window
            && let Some(why) = (self.foreground_blocker)(&self.cfg.games)
        {
            return Err(format!(
                "refused to launch on your desktop while {why}; use isolate: \"desktop\" or \"child\" so the full-screen window is untouched"
            ));
        }
        Ok(kind)
    }

    /// Atomically claim an idle/reusable agent-opened user Chrome tab for `open_url browser=user`.
    /// Never claims tabs opened by the user themselves (only `reg.opened` entries).
    fn claim_reusable_user_tab(&self, session: u64, url: &str, profile: Option<u32>) -> Option<(String, TargetInfo)> {
        let want_host = crate::net::host_of(url);
        let now = Instant::now();
        let mut reg = self.reg.lock().unwrap();
        let mut leases = self.leases.lock().unwrap();
        let mut cands: Vec<(bool, Instant, String)> = Vec::new();
        for id in &reg.opened {
            let Some(info) = reg.entries.get(id) else { continue };
            if info.kind != Kind::User || crate::web::bridge_profile(&info.handle) != profile {
                continue;
            }
            let lease = leases.get(id);
            if lease.is_some_and(|l| l.session != session && l.until > now) {
                continue;
            }
            // Only reuse tabs owned by this session so live sessions never steal tabs from another session's group.
            if reg.opened_by.get(id).copied() != Some(session) {
                continue;
            }
            let free = reg.reusable.contains(id) || lease.is_none_or(|l| l.until <= now);
            if !free {
                continue;
            }
            let same_host = want_host.is_some() && crate::net::host_of(&info.app) == want_host;
            let last = reg.last_used.get(id).copied().unwrap_or(self.started);
            cands.push((same_host, last, id.clone()));
        }
        // Prefer same-host reusable tab, then least-recently-used so the most recent read stays warm.
        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let (_, _, chosen) = cands.into_iter().next()?;
        let info = reg.entries.get(&chosen)?.clone();
        reg.reusable.remove(&chosen);
        reg.opened_by.insert(chosen.clone(), session);
        reg.last_used.insert(chosen.clone(), now);
        leases.insert(chosen.clone(), Lease { session, until: now + Duration::from_secs(self.cfg.lease_secs) });
        Some((chosen, info))
    }

    pub(super) fn close_pooled_targets(&self, ids: Vec<(String, TargetInfo)>, min_idle: Option<Duration>) {
        if ids.is_empty() {
            return;
        }
        let Some(d) = self.running(Kind::User) else { return };
        for (id, info) in ids {
            let lock = self.op_lock(&id);
            let _g = match lock.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };
            let still_pooled = {
                let now = Instant::now();
                let reg = self.reg.lock().unwrap();
                let leases = self.leases.lock().unwrap();
                let same_entry = reg.opened.contains(&id)
                    && reg
                        .entries
                        .get(&id)
                        .is_some_and(|cur| cur.kind == Kind::User && cur.handle == info.handle);
                let unleased_or_reusable = reg.reusable.contains(&id) || leases.get(&id).is_none_or(|l| l.until <= now);
                let idle_ok = min_idle.is_none_or(|ttl| {
                    reg.last_used
                        .get(&id)
                        .is_some_and(|last| now.saturating_duration_since(*last) >= ttl)
                });
                same_entry && unleased_or_reusable && idle_ok
            };
            if !still_pooled {
                continue;
            }
            let _ = d.close(&info.handle);
            drop(_g);
            self.forget(&id);
        }
    }

    /// Close all agent-opened `Kind::User` tabs owned by a session that just finished.
    /// Never touches user-owned tabs (only entries in `reg.opened`).
    pub(super) fn close_session_user_tabs(&self, tabs: Vec<(String, TargetInfo)>) {
        if tabs.is_empty() {
            return;
        }
        let Some(d) = self.running(Kind::User) else { return };
        for (id, info) in tabs {
            let lock = self.op_lock(&id);
            let _g = lock_or_recover(&lock);
            let still_owned = {
                let reg = lock_or_recover(&self.reg);
                reg.opened.contains(&id)
                    && !reg.opened_by.contains_key(&id)
                    && reg
                        .entries
                        .get(&id)
                        .is_some_and(|cur| cur.kind == Kind::User && cur.handle == info.handle)
            };
            if !still_owned {
                continue;
            }
            let _ = d.close(&info.handle);
            drop(_g);
            self.forget(&id);
        }
    }

    /// Close excess idle/reusable agent-opened user Chrome tabs beyond `cfg.user_tab_pool`.
    pub fn trim_user_tab_pool(&self) {
        let now = Instant::now();
        let excess: Vec<(String, TargetInfo)> = {
            let reg = self.reg.lock().unwrap();
            let leases = self.leases.lock().unwrap();
            let mut idle: Vec<(Instant, String, TargetInfo)> = Vec::new();
            for id in &reg.opened {
                let Some(info) = reg.entries.get(id) else { continue };
                if info.kind != Kind::User {
                    continue;
                }
                let lease = leases.get(id);
                let is_idle = reg.reusable.contains(id)
                    || !reg.opened_by.contains_key(id)
                    || lease.is_none_or(|l| l.until <= now);
                if is_idle {
                    let last = reg.last_used.get(id).copied().unwrap_or(self.started);
                    idle.push((last, id.clone(), info.clone()));
                }
            }
            if idle.len() <= self.cfg.user_tab_pool {
                return;
            }
            idle.sort_by_key(|(t, _, _)| *t);
            let drop_n = idle.len() - self.cfg.user_tab_pool;
            idle.into_iter().take(drop_n).map(|(_, id, info)| (id, info)).collect()
        };
        self.close_pooled_targets(excess, None);
    }

    /// Reap idle agent-opened user Chrome tabs whose `last_used` exceeded `cfg.user_tab_ttl_secs`,
    /// and enforce `cfg.user_tab_pool`. Never touches user-owned tabs.
    pub fn reap_idle_user_tabs(&self) {
        self.trim_user_tab_pool();
        if self.cfg.user_tab_ttl_secs == 0 {
            return;
        }
        let ttl = Duration::from_secs(self.cfg.user_tab_ttl_secs);
        let now = Instant::now();
        let expired: Vec<(String, TargetInfo)> = {
            let reg = self.reg.lock().unwrap();
            let leases = self.leases.lock().unwrap();
            let mut out = Vec::new();
            for id in &reg.opened {
                let Some(info) = reg.entries.get(id) else { continue };
                if info.kind != Kind::User {
                    continue;
                }
                let lease = leases.get(id);
                let is_idle = reg.reusable.contains(id)
                    || !reg.opened_by.contains_key(id)
                    || lease.is_none_or(|l| l.until <= now);
                if is_idle
                    && let Some(last) = reg.last_used.get(id)
                    && now.saturating_duration_since(*last) >= ttl
                {
                    out.push((id.clone(), info.clone()));
                }
            }
            out
        };
        self.close_pooled_targets(expired, Some(ttl));
        self.reap_idle_session_groups(ttl);
    }

    // ---------- target ----------

    /// Attach the CDP endpoint of the app whose window `id` is.
    fn attach_window_cdp(&self, id: &str) -> Result<Vec<TargetInfo>, String> {
        let kind = lock_or_recover(&self.reg).entries.get(id).map(|i| i.kind);
        if let Some(kind) = kind.filter(|k| !matches!(k, Kind::Window | Kind::Session(_))) {
            return Err(format!("attach_cdp takes the target_id of an app window (w*, s*); '{id}' is a browser page ({})", kind.label()));
        }
        let (info, d) = self.resolve(id)?;
        let pid = d.window_pid(&info.handle).map_err(|e| format!("attach_cdp {id}: {e}"))?;
        self.app_cdp.attach_process(pid).map_err(|e| format!("attach_cdp {id} ({}): {e}", model::clip(&info.app, 60)))
    }

    pub(super) fn tool_target(&self, sess: &Session, args: &Value) -> Result<ToolOutput, String> {
        let action = arg_str(args, "action").ok_or("target needs action")?;
        match action {
            "list" => self.target_list(arg_str(args, "filter")),
            "allow_captcha" => {
                self.captcha_sessions.lock().unwrap().insert(sess.id);
                crate::log!("session {} enabled CAPTCHA for session lifetime via target allow_captcha", sess.id);
                Ok(ToolOutput::text(format!(
                    "CAPTCHA interaction allowed for the lifetime of session {} (auto-revoked when this session closes; passwords remain gated)",
                    sess.id
                )))
            }
            "user" => {
                let user = self.driver(Kind::User)?;
                user.prepare_user()?;
                if self.cfg.user_chrome_dir.is_none() && crate::web::bridge::connected() {
                    let query = arg_str(args, "filter");
                    let selected = query.and_then(crate::web::bridge::select_link);
                    let mut out = String::new();
                    if let Some(link) = &selected {
                        lock_or_recover(&self.session_user_profile).insert(sess.id, link.link_id());
                    }
                    if let Some(g) = arg_str(args, "group") {
                        self.set_session_group(sess.id, g, true);
                    }
                    let active = lock_or_recover(&self.session_user_profile).get(&sess.id).copied();
                    for link in crate::web::bridge::links() {
                        let mark = if active == Some(link.link_id()) { " (selected)" } else { "" };
                        if let Some((dir, name)) = link.profile() {
                            let _ = writeln!(out, "p{} {dir} {}{mark}", link.link_id(), model::clip(name, 80));
                        } else {
                            let _ = writeln!(out, "p{}{mark}", link.link_id());
                        }
                    }
                    let tabs = user.list(if selected.is_some() { None } else { query })?;
                    for tab in tabs {
                        if selected.as_ref().is_some_and(|l| crate::web::bridge_profile(&tab.handle) != Some(l.link_id())) { continue; }
                        let id = self.register(tab.clone());
                        let _ = writeln!(out, "{id} user {} {}", model::clip(&tab.title, 70), model::clip(&tab.app, 80));
                    }
                    return Ok(ToolOutput::text(out));
                }
                if let Some(g) = arg_str(args, "group") {
                    self.set_session_group(sess.id, g, true);
                }
                self.target_list(arg_str(args, "filter"))
            }
            "attach_cdp" => {
                let given = |k| arg_str(args, k).map(str::trim).filter(|s| !s.is_empty());
                let items = match (given("url"), given("target_id")) {
                    (None, Some(id)) => self.attach_window_cdp(id)?,
                    (url, _) => self.app_cdp.attach(url)?,
                };
                let mut out = String::new();
                let mut reg = self.reg.lock().unwrap();
                for info in items {
                    let id = reg.id_for(info.clone());
                    let _ = writeln!(
                        out,
                        "{id} {} \"{}\" {}",
                        info.kind.label(),
                        model::clip(&info.title, 70).replace('"', "'"),
                        model::clip(&info.app, 80)
                    );
                }
                if out.is_empty() {
                    out.push_str("(attached, no page targets)\n");
                }
                Ok(ToolOutput::text(out))
            }
            "open_url" => {
                let size = arg_str(args, "size").map(parse_resize_spec).transpose()?;
                let size = size.as_ref();
                let urls = arg_str_list(args, "urls", "url", "open_url")?;
                if urls.len() > 12 {
                    return Err("open_url accepts at most 12 urls in one batch".into());
                }
                let read = args.get("read").and_then(Value::as_bool).unwrap_or(false);
                let kind = if arg_str(args, "browser") == Some("user") { Kind::User } else { Kind::Tab };
                let urls = urls.iter().map(|u| self.authorize_url(kind, u, sess.id, Some(sess), None))
                    .collect::<Result<Vec<_>, _>>()?;
                let group = (kind == Kind::User)
                    .then(|| self.resolve_session_group(sess.id, arg_str(args, "group"), urls.first().map(String::as_str), None));
                let d = self.driver(kind)?;
                let profile = if kind == Kind::User {
                    d.prepare_user()?;
                    if let Some(query) = arg_str(args, "filter") {
                        let link = crate::web::bridge::select_link(query)
                            .filter(|_| self.cfg.user_chrome_dir.is_none())
                            .ok_or("no unique connected user profile matches filter; select pN with target user")?;
                        Some(link.link_id())
                    } else {
                        lock_or_recover(&self.session_user_profile).get(&sess.id).copied()
                            .or_else(|| self.cfg.user_chrome_dir.is_none().then(crate::web::bridge::default_id).flatten())
                    }
                } else { None };
                if urls.len() == 1 {
                    let opts = OpenUrlOpts { session: sess.id, kind, group: group.as_deref(), read, size, profile, trim_now: true };
                    return self.open_or_reuse_url(&urls[0], opts, d);
                }
                let next = std::sync::atomic::AtomicUsize::new(0);
                let out_slots: Mutex<Vec<Option<Result<String, String>>>> = Mutex::new(vec![None; urls.len()]);
                let workers = urls.len().min(crate::workers::POOL.effective_limit().max(2));
                crate::workers::without_slot(|| {
                    std::thread::scope(|s| {
                        for _ in 0..workers {
                            let d = d.clone();
                            let next = &next;
                            let out_slots = &out_slots;
                            let urls = &urls;
                            let group_ref = group.as_deref();
                            s.spawn(move || loop {
                                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if idx >= urls.len() {
                                    break;
                                }
                                let opts = OpenUrlOpts { session: sess.id, kind, group: group_ref, read, size, profile, trim_now: false };
                                let res = self
                                    .open_or_reuse_url(&urls[idx], opts, d.clone())
                                    .map(|o| o.first_text().to_string());
                                lock_or_recover(out_slots)[idx] = Some(res);
                            });
                        }
                    });
                });
                let results: Vec<Result<String, String>> = out_slots
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                    .into_iter()
                    .map(|r| r.unwrap_or_else(|| Err("open_url worker panicked".into())))
                    .collect();
                if kind == Kind::User && read {
                    self.trim_user_tab_pool();
                }
                let mut out = String::new();
                let mut ok_count = 0usize;
                for (i, r) in results.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str("\n---\n");
                    }
                    match r {
                        Ok(txt) => {
                            ok_count += 1;
                            out.push_str(txt.trim_end());
                        }
                        Err(e) => {
                            let _ = write!(out, "error opening {}: {e}", urls[i]);
                        }
                    }
                }
                if ok_count == 0 {
                    return Err(out);
                }
                Ok(ToolOutput::text(out))
            }
            "launch" | "isolate" => {
                if action == "isolate"
                    && arg_str(args, "app").is_none()
                    && args.get("apps").is_none()
                    && let Some(tid) = arg_str(args, "target_id")
                {
                    let mode = match arg_str(args, "isolate") {
                        Some(m) => Isolate::from_name(m).ok_or_else(|| format!("isolate is desktop or child, not '{m}'"))?,
                        None => Isolate::Child,
                    };
                    return self.promote_target_tool(sess.id, tid, mode);
                }
                let apps = arg_str_list(args, "apps", "app", action)?;
                if apps.len() > 8 {
                    return Err(format!("{action} accepts at most 8 apps in one batch"));
                }
                let launch_args = arg_str(args, "args").unwrap_or("");
                if apps.len() == 1 {
                    let app = &apps[0];
                    let kind = self.launch_kind(action, args, app)?;
                    let d = self.driver(kind)?;
                    // Yield worker slot when launching out-of-process isolated apps (master thread only waits on pipe I/O).
                    let info = if matches!(kind, Kind::Session(_)) {
                        crate::workers::without_slot(|| d.launch(app, launch_args))?
                    } else {
                        d.launch(app, launch_args)?
                    };
                    let out = self.opened_launched(sess.id, info, d, Some((app.clone(), launch_args.to_string())))?;
                    return Ok(out);
                }
                let next = std::sync::atomic::AtomicUsize::new(0);
                let out_slots: Mutex<Vec<Option<Result<String, String>>>> = Mutex::new(vec![None; apps.len()]);
                let workers = apps.len().min(crate::workers::POOL.effective_limit().max(2));
                crate::workers::without_slot(|| {
                    std::thread::scope(|s| {
                        for _ in 0..workers {
                            let next = &next;
                            let out_slots = &out_slots;
                            let apps = &apps;
                            s.spawn(move || loop {
                                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if idx >= apps.len() {
                                    break;
                                }
                                let app = &apps[idx];
                                let res = (|| -> Result<String, String> {
                                    let kind = self.launch_kind(action, args, app)?;
                                    let d = self.driver(kind)?;
                                    let info = d.launch(app, launch_args)?;
                                    let out = self.opened_launched(sess.id, info, d, Some((app.clone(), launch_args.to_string())))?;
                                    Ok(out.first_text().to_string())
                                })();
                                lock_or_recover(out_slots)[idx] = Some(res);
                            });
                        }
                    });
                });
                let results: Vec<Result<String, String>> = out_slots
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                    .into_iter()
                    .map(|r| r.unwrap_or_else(|| Err("launch worker panicked".into())))
                    .collect();
                let mut out = String::new();
                let mut ok_count = 0usize;
                for (i, r) in results.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str("\n---\n");
                    }
                    match r {
                        Ok(txt) => {
                            ok_count += 1;
                            out.push_str(txt.trim_end());
                        }
                        Err(e) => {
                            let _ = write!(out, "error launching {}: {e}", apps[i]);
                        }
                    }
                }
                if ok_count == 0 {
                    return Err(out);
                }
                Ok(ToolOutput::text(out))
            }
            "close" => {
                let ids = arg_str_list(args, "target_ids", "target_id", "close")?;
                if ids.len() == 1 {
                    let id = &ids[0];
                    let (info, d) = self.resolve(id)?;
                    self.lease(sess.id, id)?;
                    let lock = self.op_lock(id);
                    let _g = lock_or_recover(&lock);
                    d.close(&info.handle)?;
                    self.forget(id);
                    return Ok(ToolOutput::text(format!("closed {id}")));
                }
                let next = std::sync::atomic::AtomicUsize::new(0);
                let out_slots = Mutex::new(vec![None; ids.len()]);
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
                                let id = &ids[idx];
                                let res = (|| -> Result<(), String> {
                                    let (info, d) = self.resolve(id)?;
                                    self.lease(sess.id, id)?;
                                    let lock = self.op_lock(id);
                                    let _g = lock_or_recover(&lock);
                                    d.close(&info.handle)?;
                                    self.forget(id);
                                    Ok(())
                                })();
                                lock_or_recover(out_slots)[idx] = Some((id.clone(), res));
                            });
                        }
                    });
                });
                let results: Vec<(String, Result<(), String>)> = out_slots
                    .into_inner()
                    .unwrap_or_else(|e| e.into_inner())
                    .into_iter()
                    .map(|r| r.unwrap_or_else(|| ("?".into(), Err("close worker panicked".into()))))
                    .collect();
                let mut closed = Vec::new();
                let mut errs = Vec::new();
                for (id, r) in results {
                    match r {
                        Ok(()) => closed.push(id),
                        Err(e) => errs.push(format!("{id}: {e}")),
                    }
                }
                if closed.is_empty() {
                    return Err(errs.join("; "));
                }
                let mut text = format!("closed {}", closed.join(", "));
                if !errs.is_empty() {
                    let _ = write!(text, "\nerrors: {}", errs.join("; "));
                }
                Ok(ToolOutput::text(text))
            }
            "resize" => {
                let id = arg_str(args, "target_id").ok_or("resize needs target_id")?;
                let raw = arg_str(args, "size").ok_or("resize needs size (e.g. \"1280x800\", \"390x844 mobile\", or \"reset\")")?;
                let spec = parse_resize_spec(raw)?;
                let (info, d) = self.resolve(id)?;
                self.lease(sess.id, id)?;
                let lock = self.op_lock(id);
                let _g = lock_or_recover(&lock);
                d.resize(&info.handle, &spec)?;
                crate::vision::forget(id);
                let desc = match spec {
                    ResizeSpec::Reset => format!("reset viewport of {id}"),
                    ResizeSpec::Size { width, height, dpr, mobile } => {
                        format!("resized {id} to {width}x{height}{}{}", if mobile { " mobile" } else { "" }, if (dpr - 1.0).abs() > 0.01 { format!(" @{dpr}x") } else { String::new() })
                    }
                };
                Ok(ToolOutput::text(desc))
            }
            "vfocus" => {
                let id = arg_str(args, "target_id").ok_or("vfocus needs target_id")?;
                let (info, d) = self.resolve(id)?;
                if info.kind != Kind::Window {
                    return Err(format!("vfocus applies only to Session 1 desktop windows (w*), not {id}"));
                }
                self.lease(sess.id, id)?;
                let lock = self.op_lock(id);
                let _g = lock_or_recover(&lock);
                d.attach_vfocus(&info.handle, &self.cfg.games)?;
                Ok(ToolOutput::text(format!("vfocus attached to {id} ({})", info.app)))
            }
            "vfocus_detach" => {
                let id = arg_str(args, "target_id").ok_or("vfocus_detach needs target_id")?;
                let (info, d) = self.resolve(id)?;
                self.lease(sess.id, id)?;
                let lock = self.op_lock(id);
                let _g = lock_or_recover(&lock);
                d.detach_vfocus(&info.handle)?;
                Ok(ToolOutput::text(format!("vfocus detached from {id}")))
            }
            other => Err(format!("unknown target action '{other}'")),
        }
    }

    /// Open the start target of a skill and return its id.
    pub fn open_for_skill(&self, session: u64, skill_name: &str, start: &crate::skill::Start) -> Result<String, String> {
        let kind = start.target_kind()?;
        if kind == Kind::Window
            && let Some(why) = (self.foreground_blocker)(&self.cfg.games)
        {
            return Err(format!("refused to launch on your desktop while {why}; re-record the skill on an isolated target"));
        }
        let d = self.driver(kind)?;
        let info = match kind {
            Kind::Tab => {
                let _permit = self.net_guard.acquire(&start.open, false, true)?;
                d.open_url(&self.authorize_url(kind, &start.open, session, None, None)?)?
            }
            Kind::User => {
                let _permit = self.net_guard.acquire(&start.open, true, true)?;
                let grp = self.resolve_session_group(session, None, Some(&start.open), Some(skill_name));
                let profile = lock_or_recover(&self.session_user_profile).get(&session).copied();
                d.open_url_profile(&start.open, Some(&grp), profile)?
            }
            Kind::Window | Kind::Session(_) => d.launch(&start.open, "")?,
            Kind::AppCdp => return Err("skills cannot reopen an external CDP app; attach it first with target attach_cdp".into()),
        };
        app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        let id = self.register_opened_by(info, session);
        self.lease(session, &id)?;
        Ok(id)
    }

    /// A new target is ready: register it and return its first element list right away.
    fn opened_launched(
        &self,
        session: u64,
        info: TargetInfo,
        d: Arc<dyn Driver>,
        launch: Option<(String, String)>,
    ) -> Result<ToolOutput, String> {
        let out = self.opened_with_read(session, info.clone(), d, false)?;
        if let Some((app, args)) = launch {
            let mut reg = self.reg.lock().unwrap();
            if let Some(id) = reg.by_handle.get(&(info.kind, info.handle)).cloned() {
                reg.launch_meta.insert(id, (app, args));
            }
        }
        Ok(out)
    }

    /// Re-launch an existing target in `mode` (e.g. promoting `desktop` -> `child` for real input),
    /// keeping the same `target_id`. Closes the previous instance only if cua-mcp opened it.
    pub(super) fn promote_in_place(&self, id: &str, mode: Isolate) -> Result<(TargetInfo, Arc<dyn Driver>), String> {
        let (old_info, old_drv) = self.resolve(id)?;
        if old_info.kind == Kind::Session(mode) {
            return Ok((old_info, old_drv));
        }
        let (app, launch_args, was_opened) = {
            let reg = self.reg.lock().unwrap();
            let opened = reg.opened.contains(id);
            let meta = reg
                .launch_meta
                .get(id)
                .cloned()
                .unwrap_or_else(|| (old_info.app.clone(), String::new()));
            (meta.0, meta.1, opened)
        };
        if app.is_empty() || matches!(old_info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
            return Err(format!("cannot promote {id} to isolate: {}", mode.name()));
        }
        let new_drv = self.driver(Kind::Session(mode))?;
        let new_info = new_drv.launch(&app, &launch_args)?;
        app_wait(|| new_drv.settle(&new_info.handle, Duration::from_millis(SETTLE_MS)));
        if was_opened {
            let _ = old_drv.close(&old_info.handle);
        }
        old_drv.forget(&old_info.handle);
        {
            let mut reg = self.reg.lock().unwrap();
            reg.replace(id, new_info.clone());
            reg.opened.insert(id.to_string());
            reg.launch_meta.insert(id.to_string(), (app, launch_args));
            reg.mutated.remove(id);
        }
        self.views.lock().unwrap().remove(id);
        crate::vision::forget(id);
        Ok((new_info, new_drv))
    }

    fn promote_target_tool(&self, session: u64, id: &str, mode: Isolate) -> Result<ToolOutput, String> {
        self.lease(session, id)?;
        let lock = self.op_lock(id);
        let _g = lock_or_recover(&lock);
        let (info, d) = self.promote_in_place(id, mode)?;
        let (rev, snap) = self.snap(id, &info, d.as_ref(), false)?;
        let mut out = ToolOutput::text(self.render_for(session, id, rev, &snap, true));
        out.push_line(&format!("note: promoted {id} to isolate: {}", mode.name()));
        Ok(out)
    }

    /// True when an error from a hidden-desktop (`Isolate::Desktop`) target means the action needs
    /// real keyboard/mouse/clipboard in the child session.
    pub(super) fn is_desktop_capability_refusal(err: &str) -> bool {
        err.contains("needs a real keyboard state")
            || err.contains("needs the real pointer")
            || err.contains("has no background action")
            || err.contains("takes no background input")
            || err.contains("clipboard is blocked on WinSta0")
    }

    pub(super) fn can_auto_promote_to_child(&self, id: &str, kind: Kind) -> bool {
        if kind != Kind::Session(Isolate::Desktop) {
            return false;
        }
        if !self.drivers.isolate.as_ref().is_some_and(|i| (i.child_enabled)()) {
            return false;
        }
        let reg = self.reg.lock().unwrap();
        reg.opened.contains(id) && reg.launch_meta.contains_key(id) && !reg.mutated.contains(id)
    }

    fn render_opened_locked(&self, session: u64, id: &str, info: &TargetInfo, d: &dyn Driver, read: bool) -> Result<ToolOutput, String> {
        app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        let (mut rev, mut snap) = self.snap(id, info, d, false)?;
        let mut raw = if read { d.text(&info.handle).unwrap_or_default() } else { String::new() };
        // On SPAs (Telegram, Discord, Notion, React/Next), the initial HTML shell can settle
        // with 0 elements and no visible text before JS hydration renders; wait briefly for first paint.
        let is_http = snap.location.starts_with("http://") || snap.location.starts_with("https://");
        if is_http && snap.elements.is_empty() {
            let text_empty = if read { raw.trim().is_empty() } else { d.text(&info.handle).unwrap_or_default().trim().is_empty() };
            if text_empty
                && let Ok(fp) = d.fingerprint(&info.handle)
                && crate::workers::without_slot(|| app_wait(|| d.wait(&info.handle, &super::DCond::Changed(fp), Duration::from_millis(3_500))))
                    .unwrap_or(false)
            {
                app_wait(|| d.settle(&info.handle, Duration::from_millis(800)));
                if let Ok(fresh) = self.snap(id, info, d, false) {
                    rev = fresh.0;
                    snap = fresh.1;
                }
                if read {
                    raw = d.text(&info.handle).unwrap_or_default();
                }
            }
        }
        let mut out = if read {
            let body = compact_read_text(&raw, 3_500);
            let mut s = format!(
                "{id} rev {rev} \"{}\" {} ({} elements)\n{body}",
                model::clip(&snap.title, 80).replace('"', "'"),
                snap.location,
                snap.elements.len()
            );
            if body.is_empty() {
                s.push_str("(no visible text)");
            }
            s.push_str(&controls_digest(&snap));
            lock_or_recover(&self.baselines).insert((session, id.to_owned()), rev);
            ToolOutput::text(s)
        } else {
            ToolOutput::text(self.render_for(session, id, rev, &snap, true))
        };
        if let Some(n) = d.take_note(&info.handle) {
            out.push_line(&format!("note: {n}"));
        }
        Ok(out)
    }

    fn opened_with_read(&self, session: u64, info: TargetInfo, d: Arc<dyn Driver>, read: bool) -> Result<ToolOutput, String> {
        let id = self.register_opened_by(info.clone(), session);
        let lock = self.op_lock(&id);
        let _g = lock_or_recover(&lock);
        self.render_opened_locked(session, &id, &info, d.as_ref(), read)
    }

    /// Open `url`, or on `Kind::User` reuse an idle/reusable agent-opened tab via `Navigate` to avoid
    /// tab pile-up in the user's Chrome. Never touches tabs opened by the user themselves.
    fn open_or_reuse_url(&self, url: &str, opts: OpenUrlOpts<'_>, d: Arc<dyn Driver>) -> Result<ToolOutput, String> {
        let OpenUrlOpts { session, kind, group, read, size, profile, trim_now } = opts;
        let net_permit = self.net_guard.acquire(url, kind == Kind::User, true)?;
        if kind == Kind::User {
            self.reap_idle_user_tabs();
            // Chrome loads a data: URL for an extension only together with a new tab.
            let may_reuse = !url.trim_start().get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:"));
            while may_reuse && let Some((id, info)) = self.claim_reusable_user_tab(session, url, profile) {
                let lock = self.op_lock(&id);
                let g = lock_or_recover(&lock);
                if !d.alive(&info.handle) {
                    drop(g);
                    self.forget(&id);
                    continue;
                }
                if let Some(grp) = group {
                    d.assign_tab_group(&info.handle, grp, true);
                    lock_or_recover(&self.reg).tab_groups.insert(id.clone(), grp.to_string());
                }
                let nav_res = d.perform(&info.handle, &DAction::Navigate { url: url.to_string() });
                if let Err(e) = nav_res {
                    if !d.alive(&info.handle) {
                        drop(g);
                        self.forget(&id);
                        continue;
                    }
                    drop(net_permit);
                    drop(g);
                    if read {
                        self.reg.lock().unwrap().reusable.insert(id.clone());
                    }
                    return Err(e);
                }
                drop(net_permit);
                if let Some(spec) = size {
                    d.resize(&info.handle, spec)?;
                }
                let out = self.render_opened_locked(session, &id, &info, d.as_ref(), read);
                drop(g);
                if read {
                    self.reg.lock().unwrap().reusable.insert(id);
                    if trim_now {
                        self.trim_user_tab_pool();
                    }
                }
                return out;
            }
        }
        let info = d.open_url_profile(url, group, profile)?;
        drop(net_permit);
        let id = self.register_opened_by(info.clone(), session);
        if kind == Kind::User
            && let Some(grp) = group
        {
            lock_or_recover(&self.reg).tab_groups.insert(id.clone(), grp.to_string());
        }
        let _ = self.lease(session, &id);
        let lock = self.op_lock(&id);
        let g = lock_or_recover(&lock);
        if let Some(spec) = size {
            d.resize(&info.handle, spec)?;
        }
        let out = self.render_opened_locked(session, &id, &info, d.as_ref(), read);
        drop(g);
        if kind == Kind::User && read {
            self.reg.lock().unwrap().reusable.insert(id);
            if trim_now {
                self.trim_user_tab_pool();
            }
        }
        out
    }

    pub(super) fn target_list(&self, filter: Option<&str>) -> Result<ToolOutput, String> {
        self.reap_idle_user_tabs();
        let pre_existing: Vec<(String, Kind, String)> = if filter.is_none() {
            self.reg
                .lock()
                .unwrap()
                .entries
                .iter()
                // A profile that comes back while the lists are read would look as if it had no tabs.
                .filter(|(_, i)| !crate::web::bridge_profile(&i.handle).is_some_and(crate::web::bridge::reconnecting))
                .map(|(id, i)| (id.clone(), i.kind, i.handle.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let mut found: Vec<TargetInfo> = Vec::new();
        let mut listed_kinds: std::collections::HashSet<Kind> = std::collections::HashSet::new();
        let mut notes = Vec::new();
        if let Some(w) = self.web(false)? {
            match w.list(filter) {
                Ok(v) => {
                    listed_kinds.insert(Kind::Tab);
                    found.extend(v);
                }
                Err(e) => notes.push(format!("browser: {e}")),
            }
        } else {
            notes.push("no agent browser yet (target open_url starts it)".to_string());
        }
        if let Some(d) = &self.drivers.desktop {
            match d.list(filter) {
                Ok(v) => {
                    listed_kinds.insert(Kind::Window);
                    found.extend(v);
                }
                Err(e) => notes.push(format!("desktop: {e}")),
            }
        }
        for mode in Isolate::ALL {
            if let Some(s) = self.running(Kind::Session(mode)) {
                match s.list(filter) {
                    Ok(v) => {
                        listed_kinds.insert(Kind::Session(mode));
                        found.extend(v);
                    }
                    Err(e) => notes.push(format!("isolated ({}): {e}", mode.name())),
                }
            }
        }
        match self.user_driver(false)? {
            Some(u) => match u.list(filter) {
                Ok(v) => {
                    listed_kinds.insert(Kind::User);
                    found.extend(v);
                }
                Err(e) => notes.push(format!("your browser: {e}")),
            },
            None if self.drivers.user.is_some() && self.cfg.user_chrome_dir.is_none() && crate::web::bridge::connected() => {
                notes.push("your browser MV3 bridge is connected (zero Allow dialogs): target action=user lists its tabs".to_string())
            }
            None if self.drivers.user.is_some() && crate::web::chrome::user_endpoint(&self.cfg).is_ok() => {
                notes.push("your browser allows remote debugging: target action=user connects to its tabs".to_string())
            }
            None => {}
        }
        if self.app_cdp.has_attached() {
            match self.app_cdp.list(filter) {
                Ok(v) => {
                    listed_kinds.insert(Kind::AppCdp);
                    found.extend(v);
                }
                Err(e) => notes.push(format!("app cdp: {e}")),
            }
        }
        let mut out = String::new();
        let stale: Vec<String> = {
            let mut reg = self.reg.lock().unwrap();
            let live: std::collections::HashSet<(Kind, String)> = found.iter().map(|i| (i.kind, i.handle.clone())).collect();
            let stale = if filter.is_none() {
                pre_existing
                    .into_iter()
                    .filter(|(id, kind, handle)| {
                        listed_kinds.contains(kind)
                            && !crate::web::bridge_profile(handle).is_some_and(crate::web::bridge::reconnecting)
                            && !live.contains(&(*kind, handle.clone()))
                            && reg.entries.get(id).is_some_and(|cur| cur.kind == *kind && cur.handle == *handle)
                    })
                    .map(|(id, _, _)| id)
                    .collect()
            } else {
                Vec::new()
            };
            for info in found {
                let id = reg.id_for(info.clone());
                let _ = writeln!(
                    out,
                    "{id} {} \"{}\" {}",
                    info.kind.label(),
                    model::clip(&info.title, 70).replace('"', "'"),
                    model::clip(&info.app, 80)
                );
            }
            stale
        };
        for id in stale {
            self.forget(&id);
        }
        if out.is_empty() {
            out.push_str("(no targets)\n");
        }
        for n in notes {
            let _ = writeln!(out, "({n})");
        }
        Ok(ToolOutput::text(out))
    }
}

/// Extract a non-empty string list from `array_key` (falling back to single `single_key`).
pub(super) fn arg_str_list(args: &Value, array_key: &str, single_key: &str, action: &str) -> Result<Vec<String>, String> {
    if let Some(arr) = args.get(array_key) {
        let items = arr.as_array().ok_or_else(|| format!("{action} {array_key} must be an array of strings"))?;
        let mut out = Vec::with_capacity(items.len());
        for v in items {
            let s = v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| format!("{action} {array_key} entries must be non-empty strings"))?;
            out.push(s.to_string());
        }
        if out.is_empty() {
            return Err(format!("{action} {array_key} must not be empty"));
        }
        return Ok(out);
    }
    let one = arg_str(args, single_key).ok_or_else(|| format!("{action} needs {single_key} or {array_key}"))?;
    Ok(vec![one.to_string()])
}

fn controls_digest(snap: &model::Snapshot) -> String {
    use model::Role;
    let controls = snap.elements.iter().filter(|e| !e.name.trim().is_empty()
        && matches!(e.role, Role::Button | Role::Link | Role::Input | Role::Combo | Role::Check | Role::Radio | Role::Switch | Role::Tab));
    let total = controls.clone().count();
    if total == 0 { return String::new(); }
    let mut line = String::from("\ncontrols:");
    let mut shown = 0;
    for e in controls.take(12) {
        let label = model::clip(&e.name.split_whitespace().collect::<Vec<_>>().join(" "), 40).replace('"', "'");
        let entry = format!(" [{}] {} \"{label}\"", e.id, e.role.code());
        if line.chars().count() + entry.chars().count() > 284 { break; }
        line.push_str(&entry);
        shown += 1;
    }
    if shown < total {
        let _ = write!(line, " (+{} more; observe for full list)", total - shown);
    }
    line
}
