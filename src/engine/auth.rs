//! Password and CAPTCHA grants, and the elicitation that asks the user for them.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::Engine;
use crate::session::Session;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthScope {
    Password,
    Captcha,
}

impl AuthScope {
    fn label(self) -> &'static str {
        match self {
            AuthScope::Password => "entering a password",
            AuthScope::Captcha => "clicking/solving CAPTCHA",
        }
    }
}

pub(super) fn is_local_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    h == "localhost" || h == "127.0.0.1" || h == "::1"
}

/// A web host matches as `config::host_in_allowlist` does; a non-HTTP scope needs its own entry or `*`.
fn scope_in_allowlist(scope: &str, list: &[String]) -> bool {
    if !crate::net::is_app_scope(scope) {
        return crate::config::host_in_allowlist(scope, list);
    }
    list.iter().map(|e| e.trim()).any(|e| e == "*" || e.eq_ignore_ascii_case(scope.trim()))
}

/// What a permission given by the user is bound to. Many apps share a scope such as `file:local`, so an answer about
/// one also names the app: the CDP port in its `<port>:<page>` handle with the process that owns the port, or the
/// profile of the user's browser.
pub(super) fn grant_place(kind: super::Kind, scope: &str, handle: &str) -> String {
    if !crate::net::is_app_scope(scope) {
        return scope.to_string();
    }
    match (kind, crate::web::bridge_profile(handle)) {
        (super::Kind::AppCdp, _) => {
            let port = handle.split_once(':').map_or(handle, |(port, _)| port);
            let owner = port.parse().ok().and_then(crate::web::app_cdp::listener_pid).map_or(String::new(), |pid| format!("/{pid}"));
            format!("{scope} {port}{owner}")
        }
        (super::Kind::User, Some(profile)) => format!("{scope} profile p{profile}"),
        _ => format!("{scope} {handle}"),
    }
}

/// The scope in a `grant_place`; scopes hold no spaces.
fn place_scope(place: &str) -> &str {
    place.trim().split(' ').next().unwrap_or_default()
}

/// Release the target `op_lock` while waiting on user confirmation (`without_slot`), preventing
/// worker-pool deadlock when other calls queue on the same target.
pub(super) fn elicit_unlocked<'a>(
    sess: &Session,
    msg: &str,
    timeout: Duration,
    op_lock: Option<(&'a Mutex<()>, &mut Option<std::sync::MutexGuard<'a, ()>>)>,
) -> Result<bool, String> {
    if let Some((lock, guard)) = op_lock {
        let _ = guard.take();
        let res = sess.elicit_confirm(msg, timeout);
        *guard = Some(lock.lock().unwrap_or_else(|e| e.into_inner()));
        res
    } else {
        sess.elicit_confirm(msg, timeout)
    }
}

impl Engine {
    pub(super) fn eval_allowed(&self, scope: &str) -> bool {
        if !crate::net::is_app_scope(scope) && crate::net::is_loopback_host(scope) { return true; }
        if self.watch_config {
            let list = crate::config::eval_env().unwrap_or_else(|| crate::config::read_string_list(&self.data_dir, "eval_allowlist"));
            return scope_in_allowlist(scope, &list);
        }
        scope_in_allowlist(scope, &self.cfg.eval_allowlist)
    }

    pub(super) fn authorize_url<'a>(
        &self, kind: super::Kind, raw: &str, session: u64, sess: Option<&Session>,
        lock: Option<(&'a Mutex<()>, &mut Option<std::sync::MutexGuard<'a, ()>>)>,
    ) -> Result<String, String> {
        let Some((file, url)) = crate::web::local_file(kind, raw)? else { return Ok(raw.into()) };
        let path = std::path::Path::new(&file);
        let under = |dir: &std::path::Path| crate::config::path_in_allowlist(&file, &[dir.to_string_lossy().into_owned()]);
        if under(&self.data_dir) || self.cfg.user_chrome_dir.as_deref().is_some_and(|d| under(d.as_ref())) {
            return Err("blocked protected directory".into());
        }
        let dir = path.parent().ok_or("file has no parent")?.to_owned();
        if under(&std::env::temp_dir()) || self.upload_files_allowed(std::slice::from_ref(&file))
            || self.local_dirs.lock().unwrap().contains(&(session, dir.clone()))
        {
            return Ok(url);
        }
        let hint = format!("file access denied (or allow via: cua-mcp upload allow \"{}\")", dir.display());
        let msg = format!("Allow opening local files directly in {} in hidden agent tabs for this session?", dir.display());
        if !elicit_unlocked(sess.ok_or(&hint)?, &msg, Duration::from_secs(120), lock).unwrap_or(false) {
            return Err(hint);
        }
        self.local_dirs.lock().unwrap().insert((session, dir));
        Ok(url)
    }

    pub(super) fn confirm_host<'a>(
        &self, sess: &Session, grants: &super::HostGrants, host: &str, msg: &str,
        lock: &'a Mutex<()>, guard: &mut Option<std::sync::MutexGuard<'a, ()>>,
    ) -> Result<(), String> {
        let key = (sess.id, host.to_owned());
        {
            let mut active = grants.lock().unwrap();
            active.retain(|_, exp| *exp > Instant::now());
            if active.contains_key(&key) {
                return Ok(());
            }
        }
        if !elicit_unlocked(sess, msg, Duration::from_secs(120), Some((lock, guard)))? {
            return Err("user declined".into());
        }
        if self.cfg.auth_grant_secs > 0 {
            grants.lock().unwrap().insert(key, Instant::now() + Duration::from_secs(self.cfg.auth_grant_secs));
        }
        Ok(())
    }

    /// Grant CAPTCHA interaction for the full lifetime of `target_id` (or every live session other than `caller_id`).
    pub fn grant_captcha_sessions(&self, target_id: Option<u64>, caller_id: u64) -> Result<Vec<u64>, String> {
        let live = self.live_sessions.lock().unwrap();
        let mut granted = Vec::new();
        match target_id {
            Some(sid) => {
                if !live.contains_key(&sid) {
                    return Err(format!("session {sid} is not active"));
                }
                self.captcha_sessions.lock().unwrap().insert(sid);
                granted.push(sid);
            }
            None => {
                let mut cap = self.captcha_sessions.lock().unwrap();
                for &sid in live.keys() {
                    if sid != caller_id {
                        cap.insert(sid);
                        granted.push(sid);
                    }
                }
                granted.sort_unstable();
            }
        }
        Ok(granted)
    }

    /// Revoke CAPTCHA permission from `target_id` (or all sessions if None).
    pub fn revoke_captcha_sessions(&self, target_id: Option<u64>) -> Vec<u64> {
        let mut cap = self.captcha_sessions.lock().unwrap();
        let mut revoked = Vec::new();
        match target_id {
            Some(sid) => {
                if cap.remove(&sid) {
                    revoked.push(sid);
                }
            }
            None => {
                revoked.extend(cap.drain());
                revoked.sort_unstable();
            }
        }
        revoked
    }

    pub fn captcha_status(&self, caller_id: u64) -> Value {
        let live = self.live_sessions.lock().unwrap();
        let cap = self.captcha_sessions.lock().unwrap();
        let mut rows: Vec<(u64, String, bool)> = live
            .iter()
            .filter(|&(&sid, _)| sid != caller_id)
            .map(|(&sid, name)| (sid, name.clone(), cap.contains(&sid)))
            .collect();
        rows.sort_by_key(|(sid, _, _)| *sid);
        serde_json::json!({
            "sessions": rows.into_iter().map(|(id, client, captcha_allowed)| serde_json::json!({
                "id": id,
                "client": client,
                "captcha_allowed": captcha_allowed,
            })).collect::<Vec<_>>()
        })
    }

    fn auth_host_allowed(&self, host: &str) -> bool {
        if self.watch_config {
            let cfg_path = self.data_dir.join("config.json");
            let mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
            let mut cache = super::lock_or_recover(&self.live_auth_allow);
            if cache.0 != mtime {
                cache.1 = if mtime.is_some() { crate::config::read_auth_allowlist(&self.data_dir) } else { Vec::new() };
                cache.0 = mtime;
            }
            if mtime.is_some() {
                return scope_in_allowlist(host, &cache.1);
            }
        }
        scope_in_allowlist(host, &self.cfg.auth_allowlist)
    }

    pub(super) fn upload_files_allowed(&self, files: &[String]) -> bool {
        if files.is_empty() {
            return false;
        }
        if self.watch_config {
            let cfg_path = self.data_dir.join("config.json");
            let mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
            let mut cache = super::lock_or_recover(&self.live_upload_allow);
            if cache.0 != mtime {
                cache.1 = if mtime.is_some() { crate::config::read_string_list(&self.data_dir, "upload_allowlist") } else { Vec::new() };
                cache.0 = mtime;
            }
            if mtime.is_some() {
                return files.iter().all(|f| crate::config::path_in_allowlist(f, &cache.1));
            }
        }
        files.iter().all(|f| self.cfg.upload_path_allowed(f))
    }

    pub(super) fn net_write_host_allowed(&self, host: &str) -> bool {
        if self.watch_config {
            let cfg_path = self.data_dir.join("config.json");
            let mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
            let mut cache = super::lock_or_recover(&self.live_net_write_allow);
            if cache.0 != mtime {
                cache.1 = if mtime.is_some() { crate::config::read_string_list(&self.data_dir, "net_write_allowlist") } else { Vec::new() };
                cache.0 = mtime;
            }
            if mtime.is_some() {
                return crate::config::host_in_allowlist(host, &cache.1);
            }
        }
        self.cfg.net_write_allowed(host)
    }

    pub(super) fn password_already_allowed(&self, elicit: Option<&Session>, host: &str) -> bool {
        let host_key = host.trim().to_ascii_lowercase();
        if host_key.is_empty() {
            return false;
        }
        if is_local_host(&host_key) || self.auth_host_allowed(place_scope(&host_key)) {
            return true;
        }
        let Some(sess) = elicit else { return false };
        let key = (sess.id, host_key, AuthScope::Password);
        let now = Instant::now();
        self.auth_grants.lock().unwrap().get(&key).is_some_and(|exp| *exp > now)
    }

    /// Enforce user confirmation for password entry (per-site, allowlist or TTL grant) and CAPTCHA
    /// interaction (session-lifetime grant via elicitation or `cua-mcp captcha allow`, revoked on session close).
    /// Returns `Ok(true)` when interactive elicitation (`elicit_unlocked`) ran and re-acquired `op_lock`.
    pub(super) fn require_auth_grant<'a>(
        &self,
        elicit: Option<&Session>,
        host: &str,
        scope: AuthScope,
        op_lock: Option<(&'a Mutex<()>, &mut Option<std::sync::MutexGuard<'a, ()>>)>,
    ) -> Result<bool, String> {
        if is_local_host(host) {
            return Ok(false);
        }
        let host_key = host.trim().to_ascii_lowercase();
        let host_disp = if host_key.is_empty() { "<unknown host>" } else { host_key.as_str() };
        if scope == AuthScope::Captcha {
            let Some(sess) = elicit else {
                return Err(format!("{} on {host_disp} blocked: no active session to ask the user for confirmation", scope.label()));
            };
            if self.captcha_sessions.lock().unwrap().contains(&sess.id) {
                return Ok(false);
            }
            let msg = format!(
                "Allow {} for the entire lifetime of this agent session (session {}, revoked automatically when the session ends)?",
                scope.label(),
                sess.id
            );
            return match elicit_unlocked(sess, &msg, Duration::from_secs(120), op_lock) {
                Ok(true) => {
                    self.captcha_sessions.lock().unwrap().insert(sess.id);
                    Ok(true)
                }
                Ok(false) => Err(format!(
                    "the user declined {} for session {} (if your client auto-declines MCP elicitation, ask the user in chat and once approved call target action=\"allow_captcha\", or run cua-mcp captcha allow {})",
                    scope.label(),
                    sess.id,
                    sess.id
                )),
                Err(e) => Err(format!(
                    "{} on {host_disp} blocked: {e} (ask the user in chat and once approved call target action=\"allow_captcha\", or run cua-mcp captcha allow {})",
                    scope.label(),
                    sess.id
                )),
            };
        }
        if scope == AuthScope::Password && !host_key.is_empty() && self.auth_host_allowed(place_scope(&host_key)) {
            return Ok(false);
        }
        let allow_hint = if scope == AuthScope::Password && !host_key.is_empty() {
            format!(" (or allow this domain via: cua-mcp auth allow {})", place_scope(&host_key))
        } else {
            String::new()
        };
        let Some(sess) = elicit else {
            return Err(format!("{} on {host_disp} blocked: no active session to ask the user for confirmation{allow_hint}", scope.label()));
        };
        let key = (sess.id, host_key.clone(), scope);
        if !host_key.is_empty() {
            let now = Instant::now();
            let mut g = self.auth_grants.lock().unwrap();
            g.retain(|_, exp| *exp > now);
            if g.get(&key).is_some_and(|exp| *exp > now) {
                return Ok(false);
            }
        }
        let ttl_secs = self.cfg.auth_grant_secs;
        let ttl_desc = if ttl_secs >= 60 {
            format!("{} min", ttl_secs.div_ceil(60))
        } else {
            format!("{ttl_secs}s")
        };
        let msg = format!(
            "Allow {} on {host_disp} for this agent session (valid for {ttl_desc}, this site only)?",
            scope.label()
        );
        match elicit_unlocked(sess, &msg, Duration::from_secs(120), op_lock) {
            Ok(true) => {
                if ttl_secs > 0 && !host_key.is_empty() {
                    self.auth_grants.lock().unwrap().insert(key, Instant::now() + Duration::from_secs(ttl_secs));
                }
                Ok(true)
            }
            Ok(false) => Err(format!("the user declined {} on {host_disp}", scope.label())),
            Err(e) => Err(format!("{} on {host_disp} blocked: {e}{allow_hint}", scope.label())),
        }
    }
}
