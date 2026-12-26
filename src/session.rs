//! One MCP client connection, independent of the transport (stdio, pipe, HTTP).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::engine::{Content, Engine, ToolOutput};
use crate::protocol::{self, Incoming, RpcError};

/// Where a session writes messages to its client.
pub trait Outbox: Send + Sync {
    fn send(&self, msg: Value);

    /// Send a server-initiated request (e.g. elicitation) targeting a specific in-flight request id.
    fn send_for(&self, _req_key: Option<&str>, msg: Value) {
        self.send(msg);
    }

    /// True when the transport can deliver server-initiated requests on the given in-flight call.
    fn supports_server_requests(&self, _req_key: Option<&str>) -> bool {
        true
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
    pub elicitation: bool,
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
static TIMINGS: Mutex<Option<HashMap<String, Vec<u32>>>> = Mutex::new(None);

/// Engine-side duration of a tool call, for `cua/stats`.
fn record_timing(tool: &str, us: u32) {
    let mut g = TIMINGS.lock().unwrap_or_else(|e| e.into_inner());
    let v = g.get_or_insert_with(HashMap::new).entry(tool.to_string()).or_default();
    if v.len() >= 2000 {
        v.remove(0);
    }
    v.push(us);
}

fn timing_stats(reset: bool) -> Value {
    let mut g = TIMINGS.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = serde_json::Map::new();
    if let Some(m) = g.as_ref() {
        for (k, v) in m {
            let mut s = v.clone();
            s.sort_unstable();
            let pct = |p: f64| s[((s.len() as f64 - 1.0) * p).round() as usize] as f64 / 1000.0;
            out.insert(
                k.clone(),
                json!({"n": s.len(), "p50_ms": pct(0.5), "p95_ms": pct(0.95), "max_ms": *s.last().unwrap_or(&0) as f64 / 1000.0}),
            );
        }
    }
    if reset {
        *g = None;
    }
    Value::Object(out)
}
static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub struct Session {
    pub id: u64,
    out: Arc<dyn Outbox>,
    engine: Arc<Engine>,
    client: Mutex<ClientInfo>,
    pending: Mutex<HashMap<u64, Sender<Result<Value, RpcError>>>>,
    /// In-flight tool calls keyed by `id.to_string()`, so `notifications/cancelled` aborts them promptly.
    active_calls: Mutex<HashMap<String, Arc<AtomicBool>>>,
    next_req: AtomicU64,
    /// The client went away: calls still waiting for a slot are not run for it.
    closed: AtomicBool,
}

impl Session {
    pub fn new(engine: Arc<Engine>, out: Arc<dyn Outbox>) -> Arc<Session> {
        LIVE.fetch_add(1, Ordering::SeqCst);
        let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        engine.session_opened(id, String::new());
        Arc::new(Session {
            id,
            out,
            engine,
            client: Mutex::new(ClientInfo::default()),
            pending: Mutex::new(HashMap::new()),
            active_calls: Mutex::new(HashMap::new()),
            next_req: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        })
    }

    pub fn client(&self) -> ClientInfo {
        self.client.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Feed one incoming message (a line of JSON).
    pub fn handle_text(self: &Arc<Self>, text: &(impl AsRef<[u8]> + ?Sized)) {
        let text = text.as_ref().trim_ascii();
        if text.is_empty() {
            return;
        }
        match protocol::parse(text) {
            Ok(msg) => self.handle(msg),
            Err((id, e)) => self.out.send(protocol::err(&id, &e)),
        }
    }

    pub fn handle(self: &Arc<Self>, msg: Incoming) {
        match msg {
            Incoming::Request { id, method, params } => self.on_request(id, method, params),
            Incoming::Notification { method, params } => {
                if method == "notifications/cancelled" {
                    if let Some(req_id) = params.get("requestId") {
                        let key = req_id.to_string();
                        if let Some(flag) = self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                            flag.store(true, Ordering::Release);
                            crate::log!("session {} cancelled request {key}", self.id);
                        }
                    }
                    return;
                }
                crate::log!("session {} notification {method}", self.id);
            }
            Incoming::Response { id, result } => {
                if let Some(n) = id.as_u64()
                    && let Some(tx) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&n)
                {
                    let _ = tx.send(result);
                }
            }
        }
    }

    fn on_request(self: &Arc<Self>, id: Value, method: String, params: Value) {
        match method.as_str() {
            "initialize" => {
                let caps = params.get("capabilities").cloned().unwrap_or(Value::Null);
                let info = params.get("clientInfo").cloned().unwrap_or(Value::Null);
                let name = info.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                *self.client.lock().unwrap() = ClientInfo {
                    name: name.clone(),
                    version: info.get("version").and_then(Value::as_str).unwrap_or("").to_string(),
                    elicitation: caps.get("elicitation").is_some(),
                };
                self.engine.session_opened(self.id, name);
                let version = protocol::negotiate(params.get("protocolVersion").and_then(Value::as_str));
                crate::log!("session {} initialize from {:?} proto {version}", self.id, self.client());
                self.out.send(protocol::ok(
                    &id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "cua-mcp", "version": env!("CARGO_PKG_VERSION")},
                        "instructions": INSTRUCTIONS,
                    }),
                ));
            }
            "ping" => self.out.send(protocol::ok(&id, json!({}))),
            "tools/list" => self.out.send(protocol::ok(&id, json!({"tools": crate::tools::list()}))),
            "tools/call" => {
                let (me, reply_to) = (self.clone(), id.clone());
                let req_key = id.to_string();
                let cancel = Arc::new(AtomicBool::new(false));
                self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).insert(req_key.clone(), cancel.clone());
                if let Err(e) = crate::workers::POOL.spawn("tool-call", move || me.run_tool(id, params, req_key, cancel)) {
                    self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).remove(&reply_to.to_string());
                    self.out.send(protocol::err(&reply_to, &RpcError::new(protocol::INTERNAL_ERROR, format!("no thread for the call: {e}"))));
                }
            }
            "cua/status" => {
                let u = crate::win::process_usage(std::process::id()).unwrap_or_default();
                self.out.send(protocol::ok(
                    &id,
                    json!({
                        "pid": std::process::id(),
                        "version": env!("CARGO_PKG_VERSION"),
                        "sessions": LIVE.load(Ordering::SeqCst),
                        "session": self.id,
                        "targets": self.engine.active_targets(),
                        "uptime_s": self.engine.started.elapsed().as_secs(),
                        "workers": crate::workers::POOL.stats(),
                        "workers_game_cap": crate::workers::POOL.is_game_capped(),
                        "workers_base_limit": crate::workers::POOL.base_limit(),
                        "working_set": u.working_set,
                        "private_bytes": u.private_bytes,
                        "handles": u.handles,
                        "gdi_objects": u.gdi_objects,
                        "user_objects": u.user_objects,
                        "cpu_ms": u.cpu_ms,
                        "threads": crate::win::thread_count(),
                        "agent": crate::agent::status_agent(),
                        "agents": crate::agent::status_agents(),
                        "bridge": crate::web::bridge::status(),
                        "child_session": crate::child::session_id(),
                        "hud": crate::hud::status(),
                    }),
                ))
            }
            "cua/child_logoff" => {
                let gone = crate::child::log_off(Duration::from_secs(20));
                self.out.send(protocol::ok(&id, json!({"child_session": crate::child::session_id(), "logged_off": gone})))
            }
            "cua/stats" => {
                let reset = params.get("reset").and_then(Value::as_bool).unwrap_or(false);
                if reset {
                    crate::workers::POOL.reset_peak();
                }
                self.out.send(protocol::ok(&id, timing_stats(reset)))
            }
            "cua/captcha" => {
                let action = params.get("action").and_then(Value::as_str).unwrap_or("status");
                let target_id = params.get("session_id").and_then(Value::as_u64);
                match action {
                    "allow" => match self.engine.grant_captcha_sessions(target_id, self.id) {
                        Ok(granted) => self.out.send(protocol::ok(&id, json!({"granted": granted}))),
                        Err(e) => self.out.send(protocol::err(&id, &RpcError::new(protocol::INVALID_PARAMS, e))),
                    },
                    "revoke" => {
                        let revoked = self.engine.revoke_captcha_sessions(target_id);
                        self.out.send(protocol::ok(&id, json!({"revoked": revoked})))
                    }
                    _ => self.out.send(protocol::ok(&id, self.engine.captcha_status(self.id))),
                }
            }
            "cua/reload_extension" => match crate::web::bridge::reload_connected_extension() {
                Ok(reloaded) => self.out.send(protocol::ok(&id, json!({"reloaded": reloaded}))),
                Err(e) => self.out.send(protocol::err(&id, &RpcError::new(protocol::INTERNAL_ERROR, e))),
            },
            "cua/shutdown" => {
                crate::log!("master: graceful shutdown requested by session {}", self.id);
                self.out.send(protocol::ok(&id, json!({"shutting_down": true, "pid": std::process::id()})));
                let eng = self.engine.clone();
                let _ = std::thread::Builder::new().name("shutdown".into()).spawn(move || {
                    std::thread::sleep(Duration::from_millis(50));
                    eng.shutdown();
                    std::process::exit(0);
                });
            }
            "resources/list" => self.out.send(protocol::ok(&id, json!({"resources": []}))),
            "prompts/list" => self.out.send(protocol::ok(&id, json!({"prompts": []}))),
            _ => self.out.send(protocol::err(
                &id,
                &RpcError::new(protocol::METHOD_NOT_FOUND, format!("method not found: {method}")),
            )),
        }
    }

    fn run_tool(self: Arc<Self>, id: Value, params: Value, req_key: String, cancel: Arc<AtomicBool>) {
        struct ActiveGuard<'a> {
            sess: &'a Session,
            key: String,
        }
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.sess.active_calls.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
            }
        }
        let _active = ActiveGuard { sess: &self, key: req_key.clone() };
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if cancel.load(Ordering::Acquire) {
            self.out.send(protocol::err(&id, &RpcError::new(-32800, "request cancelled")));
            return;
        }
        let _call_ctx = crate::workers::install_call_context(cancel.clone(), req_key);
        let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let started = std::time::Instant::now();
        let wait0 = crate::engine::app_waited();
        let out = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.engine.call(&self, &name, &args))) {
            Ok(o) => o,
            Err(payload) => {
                let msg = panic_payload(&*payload);
                crate::log!("session {} PANIC in tool {name}: {msg}", self.id);
                ToolOutput::error("internal error (panic); see the cua-mcp log")
            }
        };
        let total_ms = started.elapsed().as_millis() as u64;
        let app_wait_ms = crate::engine::app_waited().saturating_sub(wait0).as_millis() as u64;
        let engine_ms = total_ms.saturating_sub(app_wait_ms);
        let action = call_action(&name, &args);
        let key = match (name.as_str(), action) {
            (n, Some(a)) => format!("{n}.{a}"),
            (n, None) => n.to_string(),
        };
        record_timing(&key, started.elapsed().as_micros().min(u32::MAX as u128) as u32);

        let mut out_chars = 0usize;
        let mut images = Vec::new();
        let mut img_bytes_total = 0usize;
        for c in &out.content {
            match c {
                Content::Text(t) => out_chars += t.chars().count(),
                Content::Image { data, mime } => {
                    let approx = (data.len() / 4) * 3;
                    img_bytes_total += approx;
                    images.push(json!({"mime": mime, "bytes": approx}));
                }
            }
        }
        let first_text = out.first_text();
        let first_line = first_text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let err_text = if out.is_error { sanitize_error(&name, action, &args, first_text) } else { String::new() };
        let summary =
            if out.is_error { crate::model::clip(&err_text, 140) } else { sanitize_summary(&name, action, &args, first_line) };
        // The output of a private call is page text, where a line may start like one of ours.
        let own_lines = if private_call(&name, action, &args) { "" } else { first_text };
        let captcha_line = own_lines
            .lines()
            .find(|l| l.starts_with("captcha:") || l.starts_with("captcha grid") || l.starts_with("captcha challenge"))
            .map(|l| crate::model::clip(l, 120));
        let os_line = own_lines
            .lines()
            .find(|l| l.starts_with("os: "))
            .map(|l| crate::model::clip(l, 220));
        let pixel_line = own_lines
            .lines()
            .find(|l| l.starts_with("pixel:") || l.starts_with("pixel changed"))
            .map(|l| crate::model::clip(l, 160));
        let target_id = args.get("target_id").and_then(Value::as_str).unwrap_or("");
        let target_part = if target_id.is_empty() { String::new() } else { format!(" target={target_id}") };
        let img_part = if images.is_empty() {
            String::new()
        } else {
            format!(" imgs={}({}KB)", images.len(), img_bytes_total.div_ceil(1024))
        };
        let steps_part = compact_steps_label(&args);
        let extra = if out.is_error {
            format!(" | err: {}", crate::model::clip(&err_text, 200))
        } else {
            let mut parts: Vec<String> = Vec::new();
            if !summary.is_empty() {
                parts.push(summary.clone());
            }
            if let Some(ref cap) = captcha_line {
                parts.push(cap.clone());
            }
            if let Some(ref os) = os_line {
                parts.push(os.clone());
            }
            if let Some(ref px) = pixel_line {
                parts.push(px.clone());
            }
            if parts.is_empty() {
                String::new()
            } else {
                format!(" | {}", parts.join(" | "))
            }
        };
        crate::log!(
            "session {} tool {key}{target_part} {total_ms}ms (wait={app_wait_ms}ms eng={engine_ms}ms) err={}{steps_part}{img_part}{extra}",
            self.id,
            out.is_error
        );
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let client_name = self.client().name;
        let mut trace = json!({
            "ts_ms": ts_ms,
            "session": self.id,
            "client": client_name,
            "tool": name,
            "key": key,
            "ms": total_ms,
            "app_wait_ms": app_wait_ms,
            "engine_ms": engine_ms,
            "ok": !out.is_error,
            "args": sanitize_args(&name, &args),
            "out_chars": out_chars,
            "summary": summary,
        });
        if !images.is_empty() {
            trace["images"] = Value::Array(images);
        }
        if let Some(cap) = captcha_line {
            trace["captcha"] = Value::from(cap);
        }
        if let Some(os) = os_line {
            trace["os"] = Value::from(os);
        }
        if let Some(px) = pixel_line {
            trace["pixel"] = Value::from(px);
        }
        if out.is_error {
            trace["error"] = Value::from(err_text);
        }
        crate::log::trace_json(&trace);
        if cancel.load(Ordering::Acquire) {
            self.out.send(protocol::err(&id, &RpcError::new(-32800, "request cancelled")));
            return;
        }
        self.out.send(protocol::ok(&id, out.to_json()));
    }

    /// Ask the client a question through MCP elicitation. Ok(true) only on an explicit accept.
    pub fn elicit_confirm(&self, message: &str, timeout: Duration) -> Result<bool, String> {
        if !self.client().elicitation {
            return Err("this MCP client does not support elicitation, so the user cannot confirm".into());
        }
        let req_key = crate::workers::current_req_key();
        if !self.out.supports_server_requests(req_key.as_deref()) {
            return Err("this HTTP request does not accept text/event-stream (SSE), so interactive confirmation cannot be sent".into());
        }
        let n = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::SeqCst) || crate::workers::is_cancelled() {
                return Err("session closed or request cancelled".into());
            }
            pending.insert(n, tx);
        }
        self.out.send_for(
            req_key.as_deref(),
            protocol::request(
                n,
                "elicitation/create",
                json!({
                    "message": message,
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"confirm": {"type": "boolean", "title": "Allow", "description": "Allow this request"}},
                        "required": ["confirm"]
                    }
                }),
            ),
        );
        // The user may take minutes: other calls use the slot meanwhile.
        let res = crate::workers::without_slot(|| {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if crate::workers::is_cancelled() {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(mpsc::RecvTimeoutError::Timeout);
                }
                match rx.recv_timeout(left.min(Duration::from_millis(100))) {
                    Ok(v) => return Ok(v),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(mpsc::RecvTimeoutError::Disconnected),
                }
            }
        });
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&n);
        match res {
            Ok(Ok(v)) => {
                let accepted = v.get("action").and_then(Value::as_str) == Some("accept");
                let confirm = v.pointer("/content/confirm").and_then(Value::as_bool).unwrap_or(false);
                Ok(accepted && confirm)
            }
            Ok(Err(e)) => Err(format!("elicitation failed: {}", e.message)),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if crate::workers::is_cancelled() {
                    Err("request cancelled".into())
                } else {
                    Err("session closed".into())
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err("no answer from the user in time".into()),
        }
    }

    /// The client went away: release what it held.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        LIVE.fetch_sub(1, Ordering::SeqCst);
        for flag in self.active_calls.lock().unwrap_or_else(|e| e.into_inner()).values() {
            flag.store(true, Ordering::Release);
        }
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.engine.session_closed(self.id);
    }
}

impl ToolOutput {
    pub fn to_json(&self) -> Value {
        let content: Vec<Value> = self
            .content
            .iter()
            .map(|c| match c {
                Content::Text(t) => json!({"type": "text", "text": t}),
                Content::Image { data, mime } => json!({"type": "image", "data": data, "mimeType": mime}),
            })
            .collect();
        if self.is_error {
            json!({"content": content, "isError": true})
        } else {
            json!({"content": content})
        }
    }
}

fn strip_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// A URL argument as logged: no userinfo, query, fragment or `data:` body.
fn clean_url(url: &str) -> String {
    // Browsers drop line breaks inside a URL.
    let url = url.trim().replace(['\r', '\n'], "");
    if url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:")) {
        return format!("{}…", &url[..url.find([',', ';']).unwrap_or(5)]);
    }
    let scheme = |at: &usize| {
        *at >= 2
            && url.as_bytes()[0].is_ascii_alphabetic()
            && url[..*at].bytes().all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    };
    if let Some(at) = url.find(':').filter(scheme)
        && !url[at..].starts_with("://")
        && !url[..at].eq_ignore_ascii_case("about")
    {
        let tag = &url[..at];
        let known_opaque = ["javascript", "vbscript", "mailto", "blob", "tel", "sms", "urn", "geo", "magnet", "view-source"]
            .iter()
            .any(|s| tag.eq_ignore_ascii_case(s));
        let after = &url[at + 1..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let host_port = !known_opaque
            && (1..=5).contains(&digits)
            && matches!(after.as_bytes().get(digits), None | Some(b'/' | b'?' | b'#'));
        let has_userinfo = !known_opaque && userinfo_len(&url, url.len()) != Some(0);
        if !has_userinfo && !host_port {
            return format!("{}…", &url[..=at]);
        }
    }
    let (head, rest) = url.split_at(url.find("://").filter(scheme).map_or(0, |at| at + 3));
    let rest = userinfo_len(rest, rest.len()).map_or("…", |n| &rest[n..]);
    redact_url_queries(strip_query(&format!("{head}{rest}")))
}

/// Length of the userinfo in the first `end` bytes of `s`, a URL past its `://`. A password with a bare `/`, `?` or `#`
/// ends the authority early, and what stands there then is no `host:port`. None: it is unclear where such a password ends.
fn userinfo_len(s: &str, end: usize) -> Option<usize> {
    // Browsers skip extra slashes before a site; in `file:///x@2` they start a path, as a drive letter does.
    let lead = s.len() - s.trim_start_matches(['/', '\\']).len();
    let authority = s[lead..]
        .find(|c: char| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '"' | '<' | '>'))
        .map_or(s.len(), |at| lead + at);
    let colon = s[lead..authority].contains(':');
    if lead > 0 && !colon || matches!(s.as_bytes()[lead..], [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic()) {
        return Some(0);
    }
    let start = s[lead..authority].rfind('@').map_or(0, |at| lead + at + 1);
    let site = &s[start.max(lead)..authority];
    let ipv6 = site.starts_with('[') && site.contains(']');
    let Some(at) = s[..end].rfind('@').filter(|&at| at >= authority && !ipv6) else { return Some(start) };
    let before = &s[..at];
    let in_path = !before.contains(['?', '#']);
    let (host, port) = site.split_once(':').map_or((site, None), |(host, port)| (host, Some(port)));
    if port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        // A real URL may hold `@` further on, as in `/@user` or `/react@18`.
        let named = host.contains('.') || host.eq_ignore_ascii_case("localhost");
        if named || !in_path || before.ends_with('/') && !host.is_empty() || !colon {
            return Some(start);
        }
    }
    (in_path && !before.contains('@')).then_some(at + 1)
}

/// Strip userinfo, `?query` and `#fragment` from the URLs in log text, and the body of a `data:` URL.
fn redact_url_queries(s: &str) -> String {
    let s = cut_data_url(s);
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(pos) = rest.find("://") {
        let (head, after) = rest.split_at(pos + 3);
        out.push_str(head);
        let end = url_end(after);
        let Some(userinfo) = userinfo_len(after, end) else {
            out.push('…');
            rest = &after[end..];
            continue;
        };
        rest = &after[userinfo..];
        let url = &rest[..url_end(rest)];
        if let Some(q) = url.find(['?', '#'])
            && !url[..q].contains("://")
        {
            let open = url.trim_end_matches([')', ']', '}', ',', ';', ':']).len().max(q);
            out.push_str(&url[..q]);
            out.push_str(&url[open..]);
            rest = &rest[url.len()..];
        }
    }
    out.push_str(rest);
    out
}

/// Where a URL at the start of `s` ends: at whitespace or the quote that closes it.
fn url_end(s: &str) -> usize {
    let after = |n: char| n.is_whitespace() || matches!(n, ')' | ']' | '}' | ',' | ';' | ':' | '.' | '>');
    s.char_indices()
        .find(|&(i, c)| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>') && s[i + 1..].chars().next().is_none_or(after)
        })
        .map_or(s.len(), |(i, _)| i)
}

/// The end of the error for a URL scheme that is not allowed: its `data:` is no URL.
const ALLOWED_SCHEMES: [&str; 2] = ["only http://, https://, ", "data:, and about:blank are allowed"];

/// Cut a `data:` URL after its type, with the rest of the line: its body may hold spaces and quotes.
fn cut_data_url(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut from = 0;
    for (pos, tag) in lower.match_indices("data:") {
        if pos < from { continue; }
        let body = &lower[pos + tag.len()..];
        let kind = body.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '+' | '.' | '-'))).unwrap_or(body.len());
        let typed = body.starts_with(|c: char| c.is_ascii_alphabetic())
            && (body[..kind].contains('/') || body[kind..].starts_with([',', ';']));
        let [before, after] = ALLOWED_SCHEMES;
        let bare = body.starts_with([',', ';']) && !(lower[..pos].ends_with(before) && lower[pos..].starts_with(after));
        if (typed || bare) && !s[..pos].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-') {
            out.push_str(&s[from..pos + tag.len() + kind]);
            out.push('…');
            from = s[pos..].find('\n').map_or(s.len(), |i| pos + i);
        }
    }
    out.push_str(&s[from..]);
    out
}

/// Cut `?key=value` and `#key=value` out of URLs written without a scheme.
fn cut_bare_queries(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(q) = rest.find(['?', '#']) {
        let after = &rest[q + 1..];
        let key = after.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']' | '%'))).unwrap_or(after.len());
        if key > 0 && after[key..].starts_with('=') {
            out.push_str(&rest[..q]);
            rest = &after[url_end(after)..];
        } else {
            out.push_str(&rest[..=q]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// The argument that tells what a call does, the way its tool reads it.
fn call_action<'a>(tool: &str, args: &'a Value) -> Option<&'a str> {
    let keys = if matches!(tool, "observe" | "vision") { ["mode", "action"] } else { ["action", "mode"] };
    keys.iter().find_map(|k| args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()))
}

/// Calls that answer with page text, response bodies or the clipboard.
fn private_call(tool: &str, action: Option<&str>, args: &Value) -> bool {
    private_action(tool, action)
        || tool == "act"
            && args.get("steps").and_then(Value::as_array).is_some_and(|steps| {
                steps.iter().any(|s| matches!(s.get("op").and_then(Value::as_str), Some("clipboard" | "read" | "eval" | "parse")))
            })
}

fn private_action(tool: &str, action: Option<&str>) -> bool {
    match tool {
        "net" => matches!(action, Some("get" | "fetch" | "cookies" | "mock")),
        "observe" => matches!(action, Some("text" | "styles" | "parse")),
        _ => false,
    }
}

/// Privacy-safe summary line for logs: redacts response bodies from `net get`/`fetch`,
/// `observe mode=text`, and `act` batches reading clipboard/page values, and strips URL query strings.
fn sanitize_summary(tool: &str, action: Option<&str>, args: &Value, first_line: &str) -> String {
    if private_call(tool, action, args) {
        return "(redacted)".into();
    }
    crate::model::clip(&redact_url_queries(&clean_argument_urls(args, first_line)), 140)
}

/// Shorten the URLs of a call where a message repeats them. As the agent wrote them they may hold quotes and
/// spaces, so only the arguments tell where they end.
fn clean_argument_urls(args: &Value, text: &str) -> String {
    let list = |k: &str| args.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let steps = list("steps");
    let urls = std::iter::once(args).chain(steps).filter_map(|v| v.get("url")?.as_str());
    let gone_to = steps.iter().filter(|s| s.get("op").and_then(Value::as_str) == Some("navigate")).filter_map(|s| s.get("text")?.as_str());
    let urls: Vec<&str> = urls.chain(gone_to).chain(list("urls").iter().filter_map(Value::as_str)).collect();
    let mut pairs: Vec<(&str, String)> = urls
        .into_iter()
        .filter(|u| !u.is_empty())
        .filter_map(|u| {
            let c = clean_url(u);
            (c != u).then_some((u, c))
        })
        .collect();
    // One may be the beginning of another.
    pairs.sort_by_key(|(u, _)| std::cmp::Reverse(u.len()));
    pairs.into_iter().fold(text.to_string(), |t, (u, c)| t.replace(u, &c))
}

/// What the literals of an error may hold, by the step or call that failed.
#[derive(Clone, Copy, PartialEq)]
enum Echo {
    /// Element names and predicates, which the logged arguments show too.
    Labels,
    /// Typed text, page text, headers or bodies.
    Private,
    /// The same, and an exception with any wording from a script.
    Script,
}

impl Echo {
    fn of_op(op: &str) -> Echo {
        match op {
            "eval" | "parse" => Echo::Script,
            "type" | "read" | "clipboard" | "navigate" => Echo::Private,
            _ => Echo::Labels,
        }
    }

    fn of_call(tool: &str, action: Option<&str>) -> Echo {
        match (tool, action) {
            ("observe", Some("parse" | "styles")) => Echo::Script,
            _ if private_action(tool, action) => Echo::Private,
            _ => Echo::Labels,
        }
    }
}

/// Privacy-safe text of a failed call: which step failed and why, without typed text, field values,
/// bodies, clipboard, upload paths or URL queries.
fn sanitize_error(tool: &str, action: Option<&str>, args: &Value, text: &str) -> String {
    let steps = args.get("steps").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let ctx = ErrorContext { steps, typed: typed_texts(steps) };
    let echo = Echo::of_call(tool, action);
    let lines: Vec<String> = error_lines(tool, args, &clean_argument_urls(args, text)).iter().map(|l| ctx.failure(echo, l)).collect();
    crate::model::clip(&lines.join(" | "), 239)
}

/// The lines of a failed call's output that say what failed; page text and snapshots are the rest.
fn error_lines(tool: &str, args: &Value, text: &str) -> Vec<String> {
    let own_target = |head: &str| {
        let steps = args.get("steps").and_then(Value::as_array).into_iter().flatten();
        let id = head.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
        id.is_some() && std::iter::once(args).chain(steps).any(|v| v.get("target_id").and_then(Value::as_str).map(str::trim) == id)
    };
    let lines: Vec<String> =
        text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|l| !l.is_empty()).collect();
    let picked: Vec<String> = match tool {
        "target" | "observe" => lines
            .iter()
            .filter(|l| ["error opening ", "error launching ", "error observing "].iter().any(|p| l.starts_with(p)))
            .cloned()
            .collect(),
        // Several targets: each part starts with its `[target]` line.
        "act" => lines
            .windows(2)
            .enumerate()
            .filter(|(i, w)| {
                (*i == 0 || lines[i - 1] == "---")
                    && own_target(&w[0])
                    && (w[1].starts_with("error: ") || step_failure(&w[1]).is_some())
            })
            .map(|(_, w)| format!("{} {}", w[0], w[1]))
            .collect(),
        // `goto` names the way first and the step that failed after it.
        "skill" => match lines.split_first() {
            Some((way, rest)) if way.starts_with("goto ") => {
                std::iter::once(way).chain(rest.iter().find(|l| step_failure(l).is_some())).cloned().collect()
            }
            _ => Vec::new(),
        },
        "net" => match lines.as_slice() {
            [request, why, ..] if request.starts_with('#') && ["JSON ", "no valid JSON"].iter().any(|p| why.starts_with(p)) => {
                let entry = request.split(' ').next().unwrap_or_default();
                vec![format!("{entry} {}", why.split(" (keys: ").next().unwrap_or_default())]
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    if picked.is_empty() { lines.into_iter().take(1).collect() } else { picked }
}

/// `step K/N <op> failed: `, `… done; ` or `… cancelled by client` at the start of `s`: the op and the length.
fn step_failure(s: &str) -> Option<(&str, usize)> {
    let mut words = s.splitn(5, ' ');
    let (step, count, op, verb) = (words.next()?, words.next()?, words.next()?, words.next()?);
    let numbered = count.split_once('/').is_some_and(|(a, b)| [a, b].iter().all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())));
    if step != "step" || !numbered || !matches!(verb, "failed:" | "done;" | "cancelled") {
        return None;
    }
    if verb == "cancelled" {
        return s.ends_with(" cancelled by client").then_some((op, s.len()));
    }
    let len = step.len() + count.len() + op.len() + verb.len() + 3;
    Some((op, (len + 1).min(s.len())))
}

/// Text the steps type, longest first so that no part of one is left behind by another.
fn typed_texts(steps: &[Value]) -> Vec<String> {
    let no_key = |k: &str| crate::steps::parse_step(&json!({"op": "key", "key": k})).is_err();
    // A key that is none may be text meant for typing.
    let odd_keys = steps.iter().filter(|s| s.get("op").and_then(Value::as_str) != Some("type"));
    let odd_keys = odd_keys.filter_map(|s| s.get("key")?.as_str()).filter(|k| no_key(k));
    let mut v: Vec<String> = steps
        .iter()
        .filter(|s| matches!(s.get("op").and_then(Value::as_str), Some("type" | "clipboard")))
        .filter_map(|s| s.get("text").and_then(Value::as_str))
        .chain(odd_keys.flat_map(|k| std::iter::once(k).chain(k.split('+').filter(|part| no_key(part)))))
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| t.chars().count() >= 3)
        .collect();
    v.sort_by_key(|t| std::cmp::Reverse(t.len()));
    v
}

/// Hide typed text that a message or a predicate repeats. A long one may be repeated cut short, so
/// its beginning hides the rest of the line; a short one counts only as a whole word.
fn hide_typed(s: &str, typed: &[String]) -> String {
    const HEAD: usize = 24;
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let mut out = s.to_string();
    if !typed.is_empty() {
        out = s.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    for t in typed {
        if let Some((cut, _)) = t.char_indices().nth(HEAD) {
            if let Some(p) = out.find(&t[..cut]) {
                out.truncate(p);
                out.push('…');
            }
            continue;
        }
        let short = t.chars().count() < 6;
        let mut from = 0;
        while let Some(p) = out[from..].find(t.as_str()) {
            let (a, b) = (from + p, from + p + t.len());
            let inside = word(out[..a].chars().next_back()) && word(t.chars().next())
                || word(out[b..].chars().next()) && word(t.chars().next_back());
            if short && inside {
                from = b;
            } else {
                out.replace_range(a..b, "…");
                from = a + '…'.len_utf8();
            }
        }
    }
    out
}

struct ErrorContext<'a> {
    steps: &'a [Value],
    typed: Vec<String>,
}

impl ErrorContext<'_> {
    /// Keep the engine's own words on where the failure is, and sanitize the reason after them.
    fn failure(&self, echo: Echo, s: &str) -> String {
        if let Some((op, len)) = step_failure(s) {
            let why = &s[len..];
            return if why.is_empty() { s.to_string() } else { format!("{}{}", &s[..len], self.failure(Echo::of_op(op), why)) };
        }
        if s.starts_with('[')
            && let Some((target, rest)) = s.split_once("] ")
            && target.len() <= 16
        {
            return format!("{target}] {}", self.failure(echo, rest));
        }
        if let Some(rest) = s.strip_prefix("error: ") {
            return format!("error: {}", self.failure(echo, rest));
        }
        // `step N: <why>`: the step was not understood, so its op is only in the arguments.
        if let Some((n, rest)) = s.strip_prefix("step ").and_then(|r| r.split_once(": "))
            && let Ok(i) = n.parse::<usize>()
        {
            let op = self.steps.get(i.wrapping_sub(1)).and_then(|s| s.get("op")).and_then(Value::as_str).unwrap_or("");
            return format!("step {i}: {}", self.reason(Echo::of_op(op), rest));
        }
        // `skill <name> stopped at step K/N (<op> <recorded text>): <why>`
        if let Some((head, rest)) = s.split_once(" stopped at step ")
            && head.starts_with("skill ")
            && let Some((count, rest)) = rest.split_once(" (")
        {
            let op = rest.split([' ', ')']).next().unwrap_or("");
            let echo = Echo::of_op(op);
            // The recorded text may span lines or hold a `): ` itself.
            let why = rest.rsplit_once("): ").map(|(_, why)| why);
            let why = why.filter(|w| echo == Echo::Labels || own_words(w) || step_failure(w).is_some() || cdp_error(w).is_some());
            return format!("{head} stopped at step {count} ({op}): {}", why.map_or("…".into(), |w| self.failure(echo, w)));
        }
        self.reason(echo, s)
    }

    fn reason(&self, echo: Echo, s: &str) -> String {
        let hide = |t: &str| cut_bare_queries(&redact_url_queries(&hide_typed(t, &self.typed)));
        let cdp = cdp_error(s);
        let foreign = echo == Echo::Script && cdp.is_none() && !own_words(s);
        if foreign || echo != Echo::Labels && is_exception(s) {
            return hide(&redact_exception(s));
        }
        if let Some((method, why)) = cdp {
            let why = hide(&why);
            return match echo {
                Echo::Labels => format!("{method}: {}", mask_long_literals(&why)),
                _ if is_exception(&why) => format!("{method}: {}", redact_exception(&why)),
                _ => format!("{method}: {}", mask_from_literal(&why)),
            };
        }
        if let Some(known) = known_echo(s) {
            return hide(&known);
        }
        let clean = hide(s);
        if echo == Echo::Labels {
            return mask_long_literals(&clean);
        }
        let kept = self.named_prefix(&clean);
        format!("{}{}", &clean[..kept], mask_from_literal(&mask_paths(&clean[kept..])))
    }

    /// The length of a beginning whose literal is safe: a target id, or a name the arguments show too.
    fn named_prefix(&self, s: &str) -> usize {
        for lead in ["target '", "unknown target '", "aborted: target '"] {
            if let Some(rest) = s.strip_prefix(lead) {
                let id = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
                return if id <= 12 && rest[id..].starts_with('\'') { lead.len() + id + 1 } else { 0 };
            }
        }
        for lead in ["no visible element named \"", "no visible UIA or OCR label named \"", "name \""] {
            if let Some(rest) = s.strip_prefix(lead) {
                let mut names = self.steps.iter().filter_map(|s| s.get("name").and_then(Value::as_str));
                let name = names.find(|n| n.chars().count() <= 48 && rest.strip_prefix(n).is_some_and(|r| r.starts_with('"')));
                return name.map_or(0, |n| lead.len() + n.len() + 1);
            }
        }
        0
    }
}

/// How the engine's own errors begin in a step that runs a script. Anything else there is taken for
/// an exception, whose wording belongs to the page.
const OWN_WORDS: &[&str] = &[
    "a page dialog is open", "target ", "unknown target ", "aborted: ", "eval ", "parse ", "request ", "expect ", "until ",
    "pixels did not ", "not met ", "no visible ", "no isolated world", "no iframe ", "name ", "element ", "covered by ", "rev ",
    "layout of ", "page ", "iframe ", "missing ", "invalid parse result", "session closed", "this tab ", "this target ",
    "the tab was closed", "the browser ", "the user declined", "browser ", "cdp ", "devtools ", "connect CDP app ", "CDP app ",
    "MV3 ", "profile ", "your Chrome ", "mode=styles ", "observe ",
];

fn own_words(s: &str) -> bool {
    OWN_WORDS.iter().any(|w| s.starts_with(w))
}

/// Errors whose private part is known by its place in the message, so no quoting inside it matters.
fn known_echo(s: &str) -> Option<String> {
    if let Some(p) = s.find("value did not equal ") {
        let within = s
            .match_indices("' within ")
            .filter_map(|(w, m)| s[w + m.len()..].split_once("ms"))
            .find(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .map(|(n, _)| format!(" within {n}ms"))
            .unwrap_or_default();
        let now = if s.ends_with("(element not visible)") { "(element not visible)" } else { "(current: '…')" };
        return Some(format!("{}value did not equal '…'{within} {now}", &s[..p]));
    }
    if let Some(p) = s.find("a page dialog is open (") {
        let kind = s[p + 23..].split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
        return Some(format!("{}a page dialog is open ({kind}: …)", &s[..p]));
    }
    if let Some(to) = s.strip_prefix("fetch redirected to ")
        && !to.starts_with("disallowed host ")
        && !to.starts_with("an invalid URL")
    {
        return Some(format!("fetch redirected to {}", clean_url(to.rsplit_once(" (redirect following").map_or(to, |(url, _)| url))));
    }
    for lead in [
        "local file path: ",
        "not a directory: ",
        "upload file not found: ",
        "cannot be uploaded: ",
        "browser-profile directory: ",
        "upload file invalid (",
        "read upload file '",
        "blocked URL scheme in '",
    ] {
        if let Some(p) = s.find(lead) {
            return Some(format!("{}…", &s[..p + lead.len()]));
        }
    }
    if let Some(p) = s.find("expect '") {
        let predicate = &s[p + 8..];
        let masked = mask_predicate(predicate);
        if masked != predicate {
            return Some(format!("{}expect '{masked}'{}", &s[..p], if s.ends_with(": bad id") { ": bad id" } else { "" }));
        }
    }
    for lead in [" script error: ", " agent failed: ", "input lookup failed: ", "file inject failed: "] {
        if let Some(p) = s.find(lead) {
            return Some(format!("{}{}", &s[..p + lead.len()], redact_exception(&s[p + lead.len()..])));
        }
    }
    None
}

/// `value:12=secret` -> `value:12=…`. Kinds that search the page keep their text.
fn mask_predicate(s: &str) -> String {
    let kind = s.split(':').next().unwrap_or(s).trim();
    let open = ["text", "notext", "url", "title"].iter().any(|k| kind.eq_ignore_ascii_case(k));
    match s.find('=') {
        Some(eq) if !open => format!("{}=…", &s[..eq]),
        _ => s.to_string(),
    }
}

/// `Domain.method: <message>`; a message that is a JSON object is read for its `message`.
fn cdp_error(s: &str) -> Option<(&str, String)> {
    let (method, why) = s.split_once(": ")?;
    let (domain, call) = method.split_once('.')?;
    let named = |s: &str, first: fn(&char) -> bool| s.chars().next().is_some_and(|c| first(&c)) && s.bytes().all(|b| b.is_ascii_alphanumeric());
    if !named(domain, char::is_ascii_uppercase) || !named(call, char::is_ascii_lowercase) {
        return None;
    }
    let message = serde_json::from_str::<Value>(why).ok().and_then(|v| v.get("message")?.as_str().map(str::to_string));
    Some((method, message.unwrap_or_else(|| why.to_string())))
}

/// The class at the start of an exception (`TypeError`, `DOMException`), empty when there is none.
fn exception_class(s: &str) -> &str {
    let class = &s[..s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$')).unwrap_or(s.len())];
    if class.len() <= 40 && class.starts_with(|c: char| c.is_ascii_uppercase()) && (class.ends_with("Error") || class.ends_with("Exception")) { class } else { "" }
}

fn is_exception(s: &str) -> bool {
    s.starts_with("Uncaught") || !exception_class(s).is_empty()
}

/// Wordings that come from the JS engine or our page agent. Only these words are logged: what
/// follows them may quote page data.
const SCRIPT_ERRORS: &[&str] = &[
    "Cannot read properties of undefined", "Cannot read properties of null", "Cannot set properties of undefined",
    "Cannot set properties of null", "Cannot convert undefined or null to object", "Cannot destructure property",
    "Assignment to constant variable", "Unexpected token", "Unexpected identifier", "Unexpected end of input",
    "Unexpected end of JSON input", "Unexpected non-whitespace character after JSON", "Unexpected string", "Unexpected number",
    "Unterminated string in JSON", "Unterminated template", "Expected property name or '}' in JSON", "Invalid or unexpected token",
    "Invalid regular expression", "Invalid left-hand side in assignment", "Invalid array length", "Invalid time value", "Invalid URL",
    "Illegal return statement", "Illegal invocation", "Illegal constructor", "Maximum call stack size exceeded",
    "Converting circular structure to JSON", "Bad control character in string literal in JSON", "Bad escaped character in JSON",
    "missing ) after argument list", "await is only valid in async functions", "Reduce of empty array with no initial value",
    "Failed to execute", "Failed to fetch", "Load failed", "The user aborted a request", "document changed",
    "Invalid CSS selector", "Invalid attribute projection", "Expected field=selector@attr", "Expected a CSS selector",
    "parse scroll container is gone",
];

/// An exception as its class and, when the wording is not the page's own, what went wrong.
fn redact_exception(s: &str) -> String {
    let s = s.strip_prefix("Uncaught ").unwrap_or(s);
    let s = s.strip_prefix("(in promise) ").unwrap_or(s);
    let class = exception_class(s);
    let message = s[class.len()..].trim_start_matches([':', ' ']);
    let class = if class.is_empty() { "exception" } else { class };
    if message.is_empty() {
        return class.to_string();
    }
    if let Some(w) = SCRIPT_ERRORS.iter().find(|w| message.starts_with(**w)) {
        let json = if message.contains(" is not valid JSON") { " … is not valid JSON" } else { "" };
        return format!("{class}: {w}{json}");
    }
    let subject = message.split(' ').next().unwrap_or("");
    if subject.len() <= 60
        && subject.starts_with(|c: char| c.is_alphabetic() || c == '_' || c == '$')
        && subject.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '(' | ')'))
        && let Some(what) = ["is not a function", "is not defined", "is not iterable", "is not a constructor"]
            .iter()
            .find(|w| message[subject.len()..].trim_start().starts_with(**w))
    {
        return format!("{class}: {subject} {what}");
    }
    format!("{class} ({} chars hidden)", message.chars().count())
}

fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '`')
}

/// The first quote that opens a literal; an apostrophe follows a letter.
fn literal_start(s: &str) -> Option<usize> {
    s.char_indices().find(|&(i, c)| is_quote(c) && !(c == '\'' && s[..i].ends_with(char::is_alphanumeric))).map(|(i, _)| i)
}

/// Hide everything from the first literal on. Private text may hold quotes itself, so no later quote
/// is trusted to close it; of what follows only fixed words come back.
fn mask_from_literal(s: &str) -> String {
    let Some(a) = literal_start(s) else { return s.to_string() };
    let q = &s[a..a + 1];
    let tail = [" not found", ": bad id"].iter().find(|t| s.ends_with(**t)).copied().unwrap_or("");
    format!("{}{q}…{q}{tail}", &s[..a])
}

/// Hide literals too long to be a label, except a URL, which has lost its query by now. One that
/// nothing closes is hidden to the end of the line.
fn mask_long_literals(s: &str) -> String {
    const LABEL: usize = 60;
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = literal_start(rest) {
        let q = rest[a..].chars().next().unwrap_or('"');
        let body = &rest[a + 1..];
        let close = body.char_indices().find(|&(i, c)| c == q && !body[i + 1..].starts_with(char::is_alphanumeric)).map(|(i, _)| i);
        out.push_str(&rest[..=a]);
        let Some(close) = close else {
            out.push('…');
            return out;
        };
        let literal = &body[..close];
        let url = literal.contains("://") && !literal.contains(char::is_whitespace);
        out.push_str(if literal.chars().count() > LABEL && !url { "…" } else { literal });
        out.push(q);
        rest = &body[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Hide a Windows or network path and what follows it: a path may hold spaces.
fn mask_paths(s: &str) -> String {
    let b = s.as_bytes();
    let drive = |i: usize| {
        b[i].is_ascii_alphabetic()
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
            && b.get(i + 1) == Some(&b':')
            && matches!(b.get(i + 2), Some(b'\\' | b'/'))
    };
    match (0..b.len()).find(|&i| drive(i) || b[i..].starts_with(br"\\")) {
        Some(i) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn panic_payload(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic".into()
    }
}

/// Privacy-safe summary of `tools/call` arguments: keeps ops, element ids/names, targets, regions
/// and URL paths while redacting typed text, passwords, query strings, headers and request bodies.
fn sanitize_args(tool: &str, args: &Value) -> Value {
    let mut m = serde_json::Map::new();
    for k in ["action", "mode", "target_id", "target_ids", "apps", "parallel", "browser", "region", "filter", "size", "name", "n", "rev", "read"] {
        if let Some(v) = args.get(k)
            && !v.is_null()
        {
            m.insert(k.into(), v.clone());
        }
    }
    if tool == "net"
        && let Some(filter) = args.get("filter").and_then(Value::as_str)
    {
        let hidden: Vec<String> = filter.split('|').map(|t| t.split_once('=').map_or(t.into(), |(k, _)| format!("{k}=…"))).collect();
        m.insert("filter".into(), Value::from(hidden.join("|")));
    }
    if let Some(url) = args.get("url").and_then(Value::as_str) {
        m.insert("url".into(), Value::from(crate::model::clip(&clean_url(url), 120)));
    }
    if let Some(urls) = args.get("urls").and_then(Value::as_array) {
        let clean: Vec<Value> = urls
            .iter()
            .filter_map(Value::as_str)
            .map(|u| Value::from(crate::model::clip(&clean_url(u), 100)))
            .collect();
        m.insert("urls".into(), Value::Array(clean));
    }
    if tool == "net"
        && let Some(method) = args.get("method").and_then(Value::as_str)
    {
        m.insert("method".into(), Value::from(method));
    }
    if let Some(body) = args.get("body").and_then(Value::as_str) {
        m.insert("body_len".into(), Value::from(body.len()));
    }
    if let Some(steps) = args.get("steps").and_then(Value::as_array) {
        let typed = typed_texts(steps);
        let shown = |s: &str| Value::from(crate::model::clip(&cut_bare_queries(&redact_url_queries(&hide_typed(s, &typed))), 48));
        let mut out_steps = Vec::with_capacity(steps.len());
        for s in steps.iter().take(20) {
            let mut sm = serde_json::Map::new();
            for sk in ["op", "target_id", "id", "to_id", "button", "count", "timeout_ms", "key"] {
                if let Some(v) = s.get(sk)
                    && !v.is_null()
                {
                    // A key that is none may be text meant for typing.
                    let odd = sk == "key" && crate::steps::parse_step(s).is_err();
                    sm.insert(sk.into(), if odd { Value::from("…") } else { v.clone() });
                }
            }
            if let Some(n) = s.get("name").and_then(Value::as_str) {
                sm.insert("name".into(), Value::from(crate::model::clip(&hide_typed(n, &typed), 48)));
            }
            if let Some(e) = s.get("expect").and_then(Value::as_str) {
                sm.insert("expect".into(), shown(&mask_predicate(e)));
            }
            if let Some(u) = s.get("url").and_then(Value::as_str) {
                sm.insert("url".into(), Value::from(crate::model::clip(&clean_url(u), 100)));
            }
            if let Some(t) = s.get("text").and_then(Value::as_str) {
                let op = s.get("op").and_then(Value::as_str).unwrap_or("");
                if matches!(op, "wait_for" | "assert" | "read" | "select") {
                    let predicate = t.trim_start().get(..6).is_some_and(|k| k.eq_ignore_ascii_case("value:"));
                    sm.insert("text".into(), if predicate { shown(&mask_predicate(t)) } else { shown(t) });
                } else {
                    sm.insert("text_len".into(), Value::from(t.chars().count()));
                }
            }
            out_steps.push(Value::Object(sm));
        }
        m.insert("steps".into(), Value::Array(out_steps));
    }
    Value::Object(m)
}

fn compact_steps_label(args: &Value) -> String {
    let Some(steps) = args.get("steps").and_then(Value::as_array) else {
        return String::new();
    };
    let typed = typed_texts(steps);
    let mut parts = Vec::with_capacity(steps.len().min(6));
    for s in steps.iter().take(6) {
        let op = s.get("op").and_then(Value::as_str).unwrap_or("?");
        if let Some(id) = s.get("id").and_then(Value::as_u64) {
            parts.push(format!("{op}#{id}"));
        } else if let Some(n) = s.get("name").and_then(Value::as_str) {
            parts.push(format!("{op}(\"{}\")", crate::model::clip(&hide_typed(n, &typed), 24)));
        } else if let Some(k) = s.get("key").and_then(Value::as_str) {
            parts.push(format!("{op}:{}", if crate::steps::parse_step(s).is_ok() { k } else { "…" }));
        } else {
            parts.push(op.to_string());
        }
    }
    if steps.len() > 6 {
        parts.push(format!("+{}", steps.len() - 6));
    }
    format!(" steps=[{}]", parts.join(","))
}

pub const INSTRUCTIONS: &str = "\
cua-mcp drives browsers and Windows apps in the background without stealing focus or the user's mouse.

Use target user filter=\"<profile>\" to select pN or a profile name. open_url accepts size and read=true includes controls. Only t* can open approved file:// paths.
For structured data on t*/u*/c*, observe mode=\"parse\" find=\"links:shop\", \"tables\", \"meta\", \"media\", \"items\" or \"article | id=@data-id,title=h2,url=a@href\". For virtual feeds use act op=\"parse\" text=<same query> repeat=5 key=\"up\" or \"down\". For captured JSON use net get filter=\"json:data.items.0\".
Use vision crop max_side=256..1920, observe mode=\"styles\" find=\"css=h1\", net get filter=\"term|term\" across captured responses (optional n), or act op=\"eval\" with JS in text (permission required on live sites). wait_for supports up to 600000 ms.

Targets (pick the right prefix and respect its limits):
- u* (user Chrome): target user / open_url browser=\"user\" (pass short group=\"task/session name\" so Chrome tab groups are clearly titled; agent tabs close when the session ends). Live cookies and tabs, stealth lazy Runtime, auto-detaches when idle. Mail/messages read-only without explicit user confirmation; never close user-owned tabs.
- t* (agent Chrome): open_url (or urls[] up to 12). Clean hidden browser; close your own t* tabs when done.
- c* (Electron/CEF CDP): target attach_cdp (auto-discovers Steam/VS Code and cua-launched Chromium/Electron apps). Full background in-renderer input without OS mouse.
- w* (open desktop windows): target list. UIA clicks, typing, menus. CANNOT send modifier hotkeys (Ctrl+...), drag, or close user-owned windows. For hotkeys/drag on launched apps use isolate=\"child\"; on already-open non-game apps use opt-in vfocus + vfocus_detach.
- s* (isolated apps): target isolate. desktop = hidden desktop (auto-isolates profiles + loopback CDP); child = isolated session with real SendInput, hotkeys, drag, clipboard, UWP, DX/GL.

Workflow:
- Do not call observe right after act: act already returns element deltas, new text, errors and downloads.
- Collapse multi-screen flows into ONE act call (5-20 steps) using if_text/if_not_text, optional:true (banners/modals), repeat+until loops (pagination/scroll-until-found), and timeout_ms:0 on static checkboxes/inputs. For multi-target work in one call, pass target_ids[] to observe, apps[] to target launch/isolate, or per-step target_id + parallel:true in act. Use name across screen transitions (waits up to 2s; auto-falls back to local OCR on pixel-only desktop/game windows and pure <canvas> tabs); use id only within the current rev.
- On pixel-only apps/games/<canvas> tabs, observe already returns cached local `pixel labels` (clickable via name=\"...\") and `pixel boxes` without screenshots — use vision mode=\"crop\" only when human visual inspection (layout bugs, photos, 3D geometry, CAPTCHAs) is genuinely required. Prefer net fetch over UI pagination and skill run/goto for repeat routes.

Recipes (act steps):
- Click / fast no-settle click: {\"op\":\"click\",\"name\":\"Remember me\",\"timeout_ms\":0}, {\"op\":\"click\",\"name\":\"Sign in\"}
- Conditional / optional banner dismiss: {\"op\":\"click\",\"name\":\"Accept all\",\"if_text\":\"cookies\",\"optional\":true,\"timeout_ms\":0}
- Scroll/paginate loop in 1 turn: {\"op\":\"scroll\",\"x\":900,\"y\":500,\"to_y\":1000,\"repeat\":10,\"until\":\"text:Order #42\"}
- Type + submit: {\"op\":\"type\",\"name\":\"Email\",\"text\":\"a@b.com\",\"key\":\"clear+Enter\"}
- Select (dropdown or radio group): {\"op\":\"select\",\"name\":\"Delivery\",\"text\":\"Courier\"}
- Navigate: {\"op\":\"navigate\",\"text\":\"https://example.com\"} (or back/forward/reload)
- File upload (headless, no OS dialog): {\"op\":\"type\",\"text\":\"C:\\\\path\\\\file.pdf\"} (intercepted chooser) or key:\"paste_file\"/\"drop_file\"
- Read + verify mid-batch: {\"op\":\"read\",\"text\":\"summary\",\"expect\":\"text:Done\"} (pass id/name/x,y or place after scroll to read only that scroll container's visible text, deduped across reads — batch [scroll,read,scroll,read,...] in ONE act instead of separate observe calls)

Auth, CAPTCHA & recovery:
- Passwords (key:\"gen_password\" / \"saved_password\") work on localhost, auth_allowlist, or via elicitation.
- CAPTCHA requires allow_captcha strictly after explicit user approval in chat; clicking/observing a CAPTCHA auto-attaches a Set-of-Mark tile crop or an outer target-px ruler crop (+ advisory dx hint on 2D jigsaw sliders), and CAPTCHA drags automatically use human-like overshoot/pullback motion.
- Never repeat a failing step 3 times: if w* refuses a hotkey, switch to attach_cdp, isolate=\"child\", or vfocus; if act reports \"done; expect not met (not retried)\", the action already ran — do not re-click submit/pay.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::engine::Drivers;
    use crate::workers::{LIMIT, POOL};

    #[derive(Default)]
    struct Recorder(Mutex<Vec<Value>>);

    impl Outbox for Recorder {
        fn send(&self, msg: Value) {
            self.0.lock().unwrap().push(msg);
        }
    }

    impl Recorder {
        fn wait_for(&self, what: &str, ok: impl Fn(&[Value]) -> bool) {
            for _ in 0..500 {
                if ok(&self.0.lock().unwrap()) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("{what} never came: {:?}", self.0.lock().unwrap());
        }
    }

    #[test]
    fn a_call_still_queued_when_its_client_leaves_is_dropped() {
        let engine = Engine::new(Config::default(), Drivers { web: None, desktop: None, isolate: None, user: None });
        let out = Arc::new(Recorder::default());
        let s = Session::new(engine, out.clone());
        s.close();
        s.clone().run_tool(json!(7), json!({"name": "target", "arguments": {"action": "list"}}), "7".into(), Arc::new(AtomicBool::new(false)));
        assert!(out.0.lock().unwrap().is_empty(), "nothing ran for a client that is gone: {:?}", out.0.lock().unwrap());
    }

    #[test]
    fn calls_waiting_for_the_user_leave_the_slots_to_other_calls() {
        let engine = Engine::new(Config::default(), Drivers { web: None, desktop: None, isolate: None, user: None });
        let out = Arc::new(Recorder::default());
        let s = Session::new(engine, out.clone());
        s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);
        let (tx, answers) = mpsc::channel();
        for _ in 0..LIMIT {
            let (s, tx) = (s.clone(), tx.clone());
            POOL.spawn("asks-the-user", move || tx.send(s.elicit_confirm("Allow?", Duration::from_secs(20))).unwrap()).unwrap();
        }
        let asks = |m: &[Value]| m.iter().filter(|v| v["method"] == "elicitation/create").count();
        out.wait_for("both questions", |m| asks(m) == LIMIT);
        s.handle_text(r#"{"jsonrpc":"2.0","id":"t","method":"tools/call","params":{"name":"no_such_tool"}}"#);
        out.wait_for("the reply to a call made while every slot's call waits for the user", |m| m.iter().any(|v| v["id"] == "t"));
        let ids: Vec<Value> = out.0.lock().unwrap().iter().filter(|v| v["method"] == "elicitation/create").map(|v| v["id"].clone()).collect();
        for id in ids {
            s.handle(Incoming::Response { id, result: Ok(json!({"action": "accept", "content": {"confirm": true}})) });
        }
        for _ in 0..LIMIT {
            assert_eq!(answers.recv_timeout(Duration::from_secs(5)), Ok(Ok(true)));
        }
        s.close();
    }

    #[test]
    fn sanitize_args_redacts_typed_text_headers_body_and_query_strings() {
        let act_args = json!({
            "target_id": "u3",
            "steps": [
                {"op": "type", "id": 12, "text": "SuperSecretPass!99"},
                {"op": "wait_for", "text": "Dashboard"},
                {"op": "navigate", "url": "https://example.com/auth?token=abc123#frag"}
            ]
        });
        let clean_act = sanitize_args("act", &act_args);
        let dumped = clean_act.to_string();
        assert!(!dumped.contains("SuperSecretPass"), "typed text leaked: {dumped}");
        assert!(!dumped.contains("token=abc123"), "query string leaked: {dumped}");
        assert!(!dumped.contains("#frag"), "fragment leaked: {dumped}");
        assert_eq!(clean_act["steps"][0]["text_len"], json!(18));
        assert_eq!(clean_act["steps"][1]["text"], json!("Dashboard"));
        assert_eq!(clean_act["steps"][2]["url"], json!("https://example.com/auth"));

        let net_args = json!({
            "action": "fetch",
            "target_id": "u3",
            "url": "https://api.example.com/v1/me?api_key=xyz",
            "method": "POST",
            "headers": "{\"Authorization\": \"Bearer secret-jwt\"}",
            "body": "{\"password\":\"hunter2\"}"
        });
        let clean_net = sanitize_args("net", &net_args);
        let dumped_net = clean_net.to_string();
        assert!(!dumped_net.contains("secret-jwt"), "headers leaked: {dumped_net}");
        assert!(!dumped_net.contains("hunter2"), "body leaked: {dumped_net}");
        assert!(!dumped_net.contains("api_key"), "query leaked: {dumped_net}");
        assert_eq!(clean_net["url"], json!("https://api.example.com/v1/me"));
        assert_eq!(clean_net["body_len"], json!(22));

        // Output summary / error URL query and sensitive-tool redaction.
        assert_eq!(
            redact_url_queries("u3 rev 2 \"Auth\" https://app.example/cb?code=SECRET#hash ok"),
            "u3 rev 2 \"Auth\" https://app.example/cb ok"
        );
        assert_eq!(sanitize_summary("net", Some("fetch"), &net_args, "POST -> 200 {\"token\":\"abc\"}"), "(redacted)");
        assert_eq!(sanitize_summary("net", Some("cookies"), &json!({"action": "cookies"}), "sid=SECRET_COOKIE"), "(redacted)");
        assert_eq!(sanitize_summary("net", Some("mock"), &json!({"action": "mock"}), "mock registered"), "(redacted)");
        assert_eq!(sanitize_summary("observe", Some("parse"), &json!({"mode":"parse"}), "private page data"), "(redacted)");
        assert_eq!(sanitize_summary("act", None, &json!({"steps":[{"op":"parse"}]}), "private rows"), "(redacted)");
        assert_eq!(sanitize_summary("observe", Some("text"), &json!({"mode": "text"}), "private page text"), "(redacted)");
        assert_eq!(
            sanitize_summary("act", None, &json!({"steps": [{"op": "clipboard"}]}), "secret-clip"),
            "(redacted)"
        );
        assert_eq!(
            sanitize_summary("observe", None, &json!({}), "u1 rev 1 \"Home\" https://site.test/x?k=9"),
            "u1 rev 1 \"Home\" https://site.test/x"
        );
        let args = json!({"action": "open_url", "urls": ["https://a.test/?q=it's", "https://a.test/?q=it's a SECRET", "https://bob:p w'd@b.test/x"]});
        for (line, want) in [
            ("t1 https://a.test/?q=it's a SECRET ok", "t1 https://a.test/ ok"),
            ("t2 https://bob:p w'd@b.test/x ok", "t2 https://b.test/x ok"),
        ] {
            assert_eq!(sanitize_summary("target", Some("open_url"), &args, line), want);
        }
        let steps = json!({"steps": [{"op": "navigate", "text": "https://a.test/?q=it's a SECRET"}]});
        assert_eq!(sanitize_summary("act", None, &steps, "ok https://a.test/?q=it's a SECRET"), "ok https://a.test/");
        let slashless = json!({"action": "open_url", "url": "data:text,SUPERSECRET_DATA_1"});
        assert_eq!(
            sanitize_summary("target", Some("open_url"), &slashless, "t1 rev 1 \"\" data:text,SUPERSECRET_DATA_1"),
            "t1 rev 1 \"\" data:text…"
        );
        assert_eq!(redact_url_queries("t1 data:text;base64,U0VDUkVU"), "t1 data:text…");
        assert_eq!(clean_url("javascript:SUPERSECRET_JS"), "javascript:…");
        assert_eq!(clean_url("javascript:1/alert('SUPERSECRET')"), "javascript:…");
        assert_eq!(clean_url("mailto:alice@secret.org?subject=hi"), "mailto:…");
        assert_eq!(clean_url("about:blank"), "about:blank");
        assert_eq!(clean_url("localhost:8080/api?key=SECRET"), "localhost:8080/api");
        assert_eq!(clean_url("arena.ai:443/login?tok=SECRET"), "arena.ai:443/login");
        assert_eq!(clean_url(r"C:\Users\test\page.html"), r"C:\Users\test\page.html");
    }

    fn act_error(steps: Value, text: &str) -> String {
        sanitize_error("act", None, &json!({"target_id": "t1", "steps": steps}), text)
    }

    #[test]
    fn a_failed_step_keeps_its_reason_when_a_later_step_is_private() {
        let steps = json!([{"op": "click", "name": "Sign in"}, {"op": "eval", "text": "document.cookie"}]);
        assert_eq!(
            act_error(steps.clone(), "step 1/2 click failed: no visible element named \"Sign in\" (closest: [4] btn \"Log in\")\nt1 rev 4 (since 3: +1)\n+[9] input \"Token\" =\"hunter2\""),
            "step 1/2 click failed: no visible element named \"Sign in\" (closest: [4] btn \"Log in\")"
        );
        assert_eq!(
            act_error(steps.clone(), "step 1/2 click failed: covered by [7] dialog; close or act on that first"),
            "step 1/2 click failed: covered by [7] dialog; close or act on that first"
        );
        assert_eq!(act_error(steps.clone(), "step 2/2 eval cancelled by client"), "step 2/2 eval cancelled by client");
        assert_eq!(
            act_error(steps, "step 2/2 eval done; expect not met within 500ms (not retried)"),
            "step 2/2 eval done; expect not met within 500ms (not retried)"
        );
    }

    #[test]
    fn wait_errors_keep_the_condition_but_not_field_values() {
        let wait = json!([{"op": "wait_for", "text": "Dashboard"}, {"op": "read"}]);
        let timeout = "step 1/2 wait_for failed: text \"Dashboard\" did not appear within 5000ms (page: \"Login\")".replace('"', "'");
        assert_eq!(act_error(wait, &format!("{timeout}\nt1 rev 2 https://a.test/?s=1")), timeout);
        let url = act_error(json!([]), "step 1/1 wait_for failed: url did not match '/cb?code=SECRET' within 9ms (current: 'https://a.test/login?next=%2Fpay&sid=SECRET#x')");
        assert_eq!(url, "step 1/1 wait_for failed: url did not match '/cb' within 9ms (current: 'https://a.test/login')");
        for (want, now) in [("hunter2", "old secret"), ("it's \"hunter2\" ok", "a' within b"), ("x (current: 'hunter2", "secret' tail")] {
            let e = act_error(json!([]), &format!("step 1/1 wait_for failed: element [5] value did not equal '{want}' within 500ms (current: '{now}')"));
            assert_eq!(e, "step 1/1 wait_for failed: element [5] value did not equal '…' within 500ms (current: '…')");
        }
    }

    #[test]
    fn typed_text_is_hidden_wherever_an_error_repeats_it() {
        let login = json!([{"op": "type", "name": "Email", "text": "hunter2"}, {"op": "wait_for", "text": "hunter2"}]);
        assert_eq!(
            act_error(login.clone(), "step 2/2 wait_for failed: text 'hunter2' did not appear within 5ms (page: 'hunter2 - Search')"),
            "step 2/2 wait_for failed: text '…' did not appear within 5ms (page: '… - Search')"
        );
        assert_eq!(sanitize_args("act", &json!({"steps": login}))["steps"][1]["text"], "…");
        assert_eq!(
            act_error(login, "step 1/2 type failed: no visible element named \"Email\" (closest: [3] input \"bob's \"mail\" box\")"),
            "step 1/2 type failed: no visible element named \"Email\" (closest: [3] input \"…\""
        );
        let long = "correct horse battery staple and thirty more secret words after it";
        let e = act_error(json!([{"op": "type", "text": long}]), &format!("step 2/2 wait_for failed: text '{}' did not appear", crate::model::clip(long, 40)));
        assert_eq!(e, "step 2/2 wait_for failed: text '…");
        let e = act_error(json!([{"op": "type", "text": "x"}]), "step 1/1 type failed: the field did not take \"it's `secret");
        assert_eq!(e, "step 1/1 type failed: the field did not take \"…\"");
    }

    #[test]
    fn upload_paths_are_not_logged() {
        for (msg, want) in [
            ("upload path must be an absolute local file path: my secret.pdf", "upload path must be an absolute local file path: …"),
            (r"upload file not found: C:\Users\Ада\my secret.pdf", "upload file not found: …"),
            (r"upload file invalid (C:\a b\secret.pdf): Access is denied. (os error 5)", "upload file invalid (…"),
            (r#"the user declined uploading to a.test (or allow this directory via: cua-mcp upload allow "C:\secret dir")"#, "\"…\""),
            (r"cannot use C:\secret dir\x.pdf here", "cannot use …"),
            (r"cannot use \\nas\secret\x.pdf here", "cannot use …"),
        ] {
            let e = act_error(json!([{"op": "type", "id": 3, "text": "f"}]), &format!("step 1/1 type failed: {msg}"));
            assert!(!e.contains("secret") && e.starts_with("step 1/1 type failed: "), "{e}");
            assert!(e.ends_with(want), "{e}");
        }
    }

    #[test]
    fn text_given_as_a_key_is_hidden_and_real_keys_are_not() {
        for op in ["key", "key_down"] {
            for key in ["Hunter2pass", "Ctrl+Hunter2pass"] {
                let e = act_error(json!([{"op": op, "key": key}]), &format!("step 1: key '{key}': unknown key 'Hunter2pass'"));
                assert!(!e.contains("Hunter2") && e.contains("unknown key"), "{e}");
            }
        }
        let e = act_error(json!([{"op": "key", "key": "Ctrl+Enter"}]), "step 1/1 key failed: Ctrl+Enter did nothing");
        assert!(e.contains("Ctrl+Enter"), "{e}");
    }

    #[test]
    fn script_errors_keep_their_class_and_no_page_data() {
        let eval = |e: &str| act_error(json!([{"op": "eval", "text": "f()"}]), &format!("step 1/1 eval failed: {e}"))["step 1/1 eval failed: ".len()..].to_string();
        assert_eq!(eval("Error: token hunter2 at f (https://a.test/?k=1:1:2)"), "Error (44 chars hidden)");
        assert_eq!(eval("TypeError: password is hunter2 at f"), "TypeError (24 chars hidden)");
        assert_eq!(eval("hunter2"), "exception (7 chars hidden)");
        assert_eq!(eval("Uncaught"), "exception (8 chars hidden)");
        assert_eq!(eval("Uncaught (in promise) MyError: hunter2"), "MyError (7 chars hidden)");
        assert_eq!(eval("Error: my script error: hunter2"), "Error (24 chars hidden)");
        assert_eq!(
            eval("SyntaxError: Unexpected token 'h', \"hunter2 at \"x\" is not valid JSON at JSON.parse (<anonymous>)"),
            "SyntaxError: Unexpected token … is not valid JSON"
        );
        assert_eq!(eval("TypeError: Cannot read properties of null (reading 'hunter2') at f"), "TypeError: Cannot read properties of null");
        assert_eq!(eval("ReferenceError: jQuery is not defined at <anonymous>:1:1"), "ReferenceError: jQuery is not defined");
        assert_eq!(eval("eval timed out"), "eval timed out");
        assert_eq!(eval("eval blocked: user declined (or allow JS eval on this domain via: cua-mcp eval allow a.test)"), "eval blocked: user declined (or allow JS eval on this domain via: cua-mcp eval allow a.test)");
        assert_eq!(eval("Runtime.callFunctionOn: no answer in 5000ms"), "Runtime.callFunctionOn: no answer in 5000ms");
        assert_eq!(eval("target 'u38' was closed; call target list for what is open"), "target 'u38' was closed; call target list for what is open");
        assert_eq!(
            sanitize_error("observe", Some("parse"), &json!({"mode": "parse"}), "page script error: Error: Invalid CSS selector: .hunter2 at q"),
            "page script error: Error: Invalid CSS selector"
        );
    }

    #[test]
    fn failed_calls_without_steps_keep_the_cause() {
        let closed = "target 'u38' was closed; call target list for what is open";
        assert_eq!(act_error(json!([{"op": "read"}]), closed), closed);
        for (tool, action) in [("net", "get"), ("net", "fetch"), ("observe", "text"), ("observe", "parse"), ("target", "close")] {
            assert_eq!(sanitize_error(tool, Some(action), &json!({}), closed), closed, "{tool} {action}");
        }
        let net = |action: &str, e: &str| sanitize_error("net", Some(action), &json!({"action": action}), e);
        assert_eq!(
            net("get", r#"Network.getResponseBody: {"code":-32000,"message":"No resource with given identifier found"}"#),
            "Network.getResponseBody: No resource with given identifier found"
        );
        assert_eq!(net("get", r#"Network.getResponseBody: {"token":"hunter2"}"#), "Network.getResponseBody: {\"…\"");
        assert_eq!(net("get", "#7 https://a.test/v1?key=hunter2\nJSON path 'items.0' not found"), "#7 JSON path '…' not found");
        assert_eq!(net("get", "#7 https://a.test/v1\nJSON exceeds 20000 characters (keys: [hunter2]), narrow json:<path>"), "#7 JSON exceeds 20000 characters");
        for to in ["https://bob:hunter2@a.test/cb?code=1,2&t=hunter2", "/cb?hunter2", "/cb#t=hunter2", "//bob:hunter2@a.test/cb?x"] {
            let e = net("fetch", &format!("fetch redirected to {to} (redirect following is disabled to enforce net_allowlist)"));
            assert!(e.starts_with("fetch redirected to ") && e.ends_with("/cb") && !e.contains("hunter2"), "{e}");
        }
        let url = "https://a.test/v1?q='a'): hunter2";
        let declined = sanitize_error("net", Some("fetch"), &json!({"url": url}), &format!("the user declined POST {url} (or allow non-GET)"));
        assert_eq!(declined, "the user declined POST https://a.test/v1 (or allow non-GET)");
        assert_eq!(net("fetch", "fetch redirected with HTTP 302 (redirect following is disabled to enforce net_allowlist)"), "fetch redirected with HTTP 302 (redirect following is disabled to enforce net_allowlist)");
        assert_eq!(net("fetch", "page script error: TypeError: Failed to fetch at <anonymous>:1:30"), "page script error: TypeError: Failed to fetch");
        assert_eq!(net("cookies", "cookies set body must be JSON: invalid type: string \"hunter2\", expected a map"), "cookies set body must be JSON: invalid type: string \"…\"");
        assert_eq!(sanitize_error("target", Some("open_url"), &json!({}), "navigation failed: net::ERR_CONNECTION_REFUSED"), "navigation failed: net::ERR_CONNECTION_REFUSED");
    }

    #[test]
    fn batches_log_each_failure_and_nothing_else() {
        let args = json!({"steps": [{"op": "read", "target_id": "t1"}, {"op": "click", "target_id": "t2"}]});
        assert_eq!(
            sanitize_error("act", None, &args, "[t1]\ndone 1/1\nstep 1: private page text\n---\n[x]\nerror: private too\n---\n[t2]\nstep 1/1 click failed: element is gone\n+[3] input \"PIN\" =\"1234\""),
            "[t2] step 1/1 click failed: element is gone"
        );
        assert_eq!(
            sanitize_error("target", Some("open_url"), &json!({}), "error opening https://a.test/?k=1: Page.navigate: no answer in 9ms\n---\nerror opening b.test: net::ERR_FAILED"),
            "error opening https://a.test/: Page.navigate: no answer in 9ms | error opening b.test: net::ERR_FAILED"
        );
        assert_eq!(
            sanitize_error("skill", Some("run"), &json!({}), "skill login stopped at step 2/3 (type hunter2): element is gone\nContinue by hand from here."),
            "skill login stopped at step 2/3 (type): element is gone"
        );
        assert_eq!(
            sanitize_error("skill", Some("run"), &json!({}), "skill login stopped at step 2/3 (type a): hunter2\nhunter3): element is gone\nContinue by hand from here."),
            "skill login stopped at step 2/3 (type): …"
        );
        assert_eq!(
            sanitize_error("skill", Some("goto"), &json!({}), "goto 'Settings' (2 hops)\nstep 1/2 click failed: element is gone\n[3] input \"PIN\" =\"1234\""),
            "goto 'Settings' (2 hops) | step 1/2 click failed: element is gone"
        );
    }

    #[test]
    fn long_errors_are_clipped_between_characters() {
        let e = act_error(json!([]), &format!("step 1/1 click failed: {}", "Щ".repeat(400)));
        assert_eq!(e.chars().count(), 240);
        assert!(e.ends_with("Щ…"));
        let e = act_error(json!([]), &format!("step 1/1 click failed: no visible element named \"{}\"; observe", "Щ ю".repeat(30)));
        assert_eq!(e, "step 1/1 click failed: no visible element named \"…\"; observe");
        assert_eq!(act_error(json!([]), "step 1/1 click failed: name \"Ёж без конца"), "step 1/1 click failed: name \"…");
        assert_eq!(sanitize_error("act", None, &json!({}), ""), "");
    }

    #[test]
    fn predicates_and_urls_in_arguments_hide_values() {
        let steps = json!([
            {"op": "click", "expect": "value:12=hunter2"},
            {"op": "click", "expect": "url:https://bob:hunter2@a.test/cb?code=hunter2"},
            {"op": "wait_for", "text": "value:3=hunter2"},
            {"op": "click", "expect": "text:Total = 5"},
        ]);
        let clean = sanitize_args("act", &json!({"steps": steps}));
        assert_eq!(clean["steps"][0]["expect"], "value:12=…");
        assert_eq!(clean["steps"][1]["expect"], "url:https://a.test/cb");
        assert_eq!(clean["steps"][2]["text"], "value:3=…");
        assert_eq!(clean["steps"][3]["expect"], "text:Total = 5");
        let args = json!({"steps": [
            {"op": "type", "id": 1, "text": "hunter2"}, {"op": "click", "name": "hunter2"}, {"op": "type", "id": 1, "text": "x", "key": "swordfish"},
            {"op": "key", "key": "Ctrl+A"},
        ]});
        let logged = format!("{} {}", sanitize_args("act", &args), compact_steps_label(&args));
        assert!(!logged.contains("hunter2") && !logged.contains("swordfish") && logged.contains("key:Ctrl+A"), "{logged}");
        assert_eq!(sanitize_args("net", &json!({"filter": "token=S|users|json:data.0"}))["filter"], "token=…|users|json:data.0");
        assert_eq!(act_error(steps, "step 1: expect 'value:1x=it's hunter2': bad id"), "step 1: expect 'value:1x=…': bad id");
        for (url, want) in [
            ("https://bob:hunter2@a.test/x?y", "https://a.test/x"),
            ("bob:hunter2@a.test/x?y", "a.test/x"),
            ("data:text/html,<b>hunter2 'x'</b>", "data:text/html…"),
            ("https://a.test/x?q='a'):hunter2", "https://a.test/x"),
            ("a.test/@user", "a.test/@user"),
            ("https://user:pa/ss@a.test/x?tok=1", "https://a.test/x"),
            ("user:pa/ss@a.test/x?tok=1", "a.test/x"),
            ("https://user:12/ss@a.test/x", "https://a.test/x"),
            ("https://user:pa/@a.test/x", "https://a.test/x"),
            ("https://user:pa?ss@a.test/x", "https://…"),
            ("https://user:p@/ss@a.test/x", "https://…"),
            ("https://user:p@x/ss@a.test/x", "https://…"),
            ("https://bob:hunter2@a.test/react@18", "https://a.test/react@18"),
            ("data:text/html,<p>\n<a href='mailto:hunter2@a.test'>\nhunter2</a>", "data:text/html…"),
            ("https://user:pa/s@s@a.test/x", "https://…"),
            ("https://user:pa/ss@a.test/x?m=q@hunter2", "https://…"),
            ("https://a.test:8080/react@18/x", "https://a.test:8080/react@18/x"),
            ("http://localhost:5173/react@18/@fs/x?t=1", "http://localhost:5173/react@18/@fs/x"),
            ("http://nas:5173/@vite/client", "http://nas:5173/@vite/client"),
            ("http://nas/react@18", "http://nas/react@18"),
            ("https://a.test/x?m=q@hunter2", "https://a.test/x"),
            ("http://[::1]:80/a@b", "http://[::1]:80/a@b"),
            ("file:///C:/pics/a@2x.png", "file:///C:/pics/a@2x.png"),
            ("file://C:/pics/a@2x.png", "file://C:/pics/a@2x.png"),
            ("file:///a@2x.png", "file:///a@2x.png"),
            ("vscode-file://vscode-app/c:/apps/react@18/index.html", "vscode-file://vscode-app/c:/apps/react@18/index.html"),
            ("http://nas/a:b@18/x", "http://nas/a:b@18/x"),
            ("bob:hunter2@a.test/cb?next=https://b.test/", "a.test/cb"),
            ("https://user:/hunter2?x@a.test/", "https://…"),
            ("https://user.name:/hunter2@a.test/x", "https://a.test/x"),
            ("https://user:p@[hunter2/x@a.test/", "https://…"),
            ("https:///user:hunter2@a.test/x", "https://a.test/x"),
            ("data:text,hunter2", "data:text…"),
            ("DATA:hunter2", "DATA:…"),
            (r"C:\pics\a@2x.png", r"C:\pics\a@2x.png"),
        ] {
            assert_eq!(sanitize_args("target", &json!({"url": url}))["url"], want);
        }
        assert_eq!(redact_url_queries("t1 \"A\" data:text/html;base64,SGk= x"), "t1 \"A\" data:text/html…");
        assert_eq!(redact_url_queries("[\"https://a.test/?q=1,2&t=S\",\"wss://u:p@b.test/s?t=S\"] (https://c.test/#S)"), "[\"https://a.test/\",\"wss://b.test/s\"] (https://c.test/)");
        let many = redact_url_queries(&"data:a/b,x\n".repeat(50_000));
        assert!(many.starts_with("data:a/b…\ndata:a/b…\n") && !many.contains(",x"));
        let allowed = "only http://, https://, data:, and about:blank are allowed";
        assert_eq!(redact_url_queries(allowed), allowed);
        for leak in ["data:, and about:blank hunter2", "data:, and about:blank are allowed hunter2", "only http://, https://, data:, and about:blank hunter2"] {
            assert!(redact_url_queries(leak).ends_with("data:…"), "{}", redact_url_queries(leak));
        }
        assert_eq!(redact_url_queries("open (https://user:pa/ss@a.test/x?tok=1), then https://b.test/@me"), "open (https://a.test/x), then https://b.test/@me");
        assert_eq!(redact_url_queries("open https://user:p/a?s@s@a.test/x failed"), "open https://… failed");
    }

    #[test]
    fn the_action_of_a_call_is_the_argument_its_tool_reads() {
        for (tool, args, want) in [
            ("observe", json!({"action": "x", "mode": "text"}), Some("text")),
            ("vision", json!({"action": "x", "mode": "crop"}), Some("crop")),
            ("observe", json!({"action": "text"}), Some("text")),
            ("observe", json!({"action": "text", "mode": ""}), Some("text")),
            ("net", json!({"action": "get", "mode": "x"}), Some("get")),
            ("act", json!({"steps": []}), None),
        ] {
            assert_eq!(call_action(tool, &args), want, "{tool} {args}");
        }
        let args = json!({"action": "x", "mode": "text"});
        let action = call_action("observe", &args);
        assert_eq!(sanitize_summary("observe", action, &args, "private page text"), "(redacted)");
        assert!(private_call("observe", action, &args));
    }

    #[test]
    fn double_close_is_idempotent_and_elicit_after_close_fails_immediately() {
        let engine = Engine::new(Config::default(), Drivers { web: None, desktop: None, isolate: None, user: None });
        let out = Arc::new(Recorder::default());
        let s = Session::new(engine, out.clone());
        s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);
        for _ in 0..1000 {
            s.close();
        }
        assert!(LIVE.load(Ordering::SeqCst) < 1_000_000, "repeated close must not underflow LIVE");
        let err = s.elicit_confirm("Allow?", Duration::from_secs(10)).unwrap_err();
        assert!(err.contains("session closed"), "{err}");
        assert!(s.pending.lock().unwrap().is_empty(), "closed session must not leak pending elicitation");
    }

    #[test]
    fn notifications_cancelled_marks_in_flight_call_and_aborts_elicitation() {
        use std::sync::mpsc;
        let engine = Engine::new(Config::default(), Drivers { web: None, desktop: None, isolate: None, user: None });
        let out = Arc::new(Recorder::default());
        let s = Session::new(engine, out.clone());
        s.handle_text(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":{}}}}"#);
        let flag = Arc::new(AtomicBool::new(false));
        s.active_calls.lock().unwrap().insert("42".into(), flag.clone());
        let (tx, rx) = mpsc::channel();
        let s2 = s.clone();
        let f2 = flag.clone();
        std::thread::spawn(move || {
            let _ctx = crate::workers::install_call_context(f2, "42".into());
            tx.send(s2.elicit_confirm("Allow?", Duration::from_secs(30))).unwrap();
        });
        out.wait_for("elicitation sent", |m| m.iter().any(|v| v["method"] == "elicitation/create"));
        s.handle_text(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":42}}"#);
        assert!(flag.load(Ordering::Acquire));
        let res = rx.recv_timeout(Duration::from_secs(2)).expect("elicit must abort promptly on cancel");
        assert!(res.unwrap_err().contains("cancelled"));
        s.close();
    }
}
