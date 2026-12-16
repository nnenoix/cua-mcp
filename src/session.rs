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
    pub fn handle_text(self: &Arc<Self>, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        match protocol::parse(text) {
            Ok(msg) => self.handle(msg),
            Err(e) => self.out.send(protocol::err(&Value::Null, &e)),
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
        let action = args.get("action").or(args.get("mode")).and_then(Value::as_str);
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
        let summary = sanitize_summary(&name, action, &args, first_line);
        let err_text = if out.is_error && summary == "(redacted)" {
            summary.clone()
        } else if out.is_error {
            crate::model::clip(&redact_url_queries(first_text), 240)
        } else {
            String::new()
        };
        let captcha_line = first_text
            .lines()
            .find(|l| l.starts_with("captcha:") || l.starts_with("captcha grid") || l.starts_with("captcha challenge"))
            .map(|l| crate::model::clip(l, 120));
        let os_line = first_text
            .lines()
            .find(|l| l.starts_with("os: "))
            .map(|l| crate::model::clip(l, 220));
        let pixel_line = first_text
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

/// Strip `?query` and `#fragment` from any `http://`/`https://` URLs embedded in log text.
fn redact_url_queries(s: &str) -> String {
    if !s.contains("http://") && !s.contains("https://") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("http://").into_iter().chain(rest.find("https://")).min() {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(after.len());
        out.push_str(strip_query(&after[..end]));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Privacy-safe summary line for logs: redacts response bodies from `net get`/`fetch`,
/// `observe mode=text`, and `act` batches reading clipboard/page values, and strips URL query strings.
fn sanitize_summary(tool: &str, action: Option<&str>, args: &Value, first_line: &str) -> String {
    let sensitive_net = tool == "net" && matches!(action, Some("get" | "fetch" | "cookies" | "mock"));
    let sensitive_obs = tool == "observe" && matches!(action, Some("text" | "styles" | "parse"));
    let sensitive_act = tool == "act"
        && args.get("steps").and_then(Value::as_array).is_some_and(|steps| {
            steps.iter().any(|s| matches!(s.get("op").and_then(Value::as_str), Some("clipboard" | "read" | "eval" | "parse")))
        });
    if sensitive_net || sensitive_obs || sensitive_act {
        return "(redacted)".into();
    }
    crate::model::clip(&redact_url_queries(first_line), 140)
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
    if let Some(url) = args.get("url").and_then(Value::as_str) {
        m.insert("url".into(), Value::from(crate::model::clip(strip_query(url), 120)));
    }
    if let Some(urls) = args.get("urls").and_then(Value::as_array) {
        let clean: Vec<Value> = urls
            .iter()
            .filter_map(Value::as_str)
            .map(|u| Value::from(crate::model::clip(strip_query(u), 100)))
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
        let mut out_steps = Vec::with_capacity(steps.len());
        for s in steps.iter().take(20) {
            let mut sm = serde_json::Map::new();
            for sk in ["op", "target_id", "id", "to_id", "button", "count", "timeout_ms", "key"] {
                if let Some(v) = s.get(sk)
                    && !v.is_null()
                {
                    sm.insert(sk.into(), v.clone());
                }
            }
            if let Some(n) = s.get("name").and_then(Value::as_str) {
                sm.insert("name".into(), Value::from(crate::model::clip(n, 48)));
            }
            if let Some(e) = s.get("expect").and_then(Value::as_str) {
                sm.insert("expect".into(), Value::from(crate::model::clip(e, 48)));
            }
            if let Some(u) = s.get("url").and_then(Value::as_str) {
                sm.insert("url".into(), Value::from(crate::model::clip(strip_query(u), 100)));
            }
            if let Some(t) = s.get("text").and_then(Value::as_str) {
                let op = s.get("op").and_then(Value::as_str).unwrap_or("");
                if matches!(op, "wait_for" | "assert" | "read" | "select") {
                    sm.insert("text".into(), Value::from(crate::model::clip(t, 48)));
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
    let mut parts = Vec::with_capacity(steps.len().min(6));
    for s in steps.iter().take(6) {
        let op = s.get("op").and_then(Value::as_str).unwrap_or("?");
        if let Some(id) = s.get("id").and_then(Value::as_u64) {
            parts.push(format!("{op}#{id}"));
        } else if let Some(n) = s.get("name").and_then(Value::as_str) {
            parts.push(format!("{op}(\"{}\")", crate::model::clip(n, 24)));
        } else if let Some(k) = s.get("key").and_then(Value::as_str) {
            parts.push(format!("{op}:{k}"));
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
