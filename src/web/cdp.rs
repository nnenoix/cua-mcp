//! Chrome DevTools Protocol over one browser WebSocket, with flattened page sessions.
//!
//! A reader thread routes responses to waiting callers and events to per-page state, which callers
//! wait on through a condition variable (no fixed sleeps).

use std::collections::{HashMap, VecDeque};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::http::StatusCode;
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

#[derive(Clone, Debug, Default)]
pub struct NetEntry {
    pub n: u64,
    pub request_id: String,
    pub method: String,
    pub url: String,
    pub kind: String,
    pub status: u16,
    pub mime: String,
    pub size: u64,
    pub done: bool,
    pub failed: Option<String>,
    /// Captured SSE or incoming WebSocket text, capped at 64 KiB.
    pub body_chunks: String,
}

#[derive(Clone, Debug)]
pub struct Dialog {
    pub kind: String,
    pub message: String,
    pub default_prompt: String,
}

#[derive(Clone, Debug)]
pub struct PageError {
    pub seq: u64,
    pub kind: String,
    pub text: String,
    pub is_error: bool,
}

#[derive(Clone, Debug)]
pub struct SubFrame {
    pub session_id: String,
    pub target_id: String,
    pub url: String,
    pub context: Option<i64>,
    pub context_epoch: u64,
    pub initialized: bool,
    /// True for same-site cross-origin iframes sharing the parent page's CDP session (no OOPIF target).
    pub in_process: bool,
    /// Temporarily skip hidden/0x0/unresponsive non-captcha iframes so snapshots stay fast.
    pub skip_until: Option<Instant>,
}

impl SubFrame {
    // A replacement may reuse the frame ID and the parent session, even on a same-URL reload.
    pub(super) fn next_context_epoch() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn invalidate_context(&mut self) {
        self.context = None;
        self.context_epoch = Self::next_context_epoch();
    }
}

/// What a tab keeps when its debugger session ends before the tab does: history, `net` rules and size.
#[derive(Clone, Debug, Default)]
pub struct ArchivedPage {
    pub net: VecDeque<NetEntry>,
    pub net_seq: u64,
    pub errors: VecDeque<PageError>,
    pub err_seq: u64,
    pub rules: FetchRules,
    pub metrics: Option<Value>,
}

/// Blocks, mocks, and how many requests each kind has answered.
type FetchRules = (Vec<BlockRule>, Vec<MockRule>, u64, u64);

#[derive(Clone, Debug)]
pub struct FileChooser {
    pub backend_node_id: i64,
    pub frame_id: String,
    pub mode: String,
    /// Child OOPIF CDP session id if the chooser opened inside a cross-origin iframe.
    pub session_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DownloadEntry {
    pub seq: u64,
    pub guid: String,
    pub url: String,
    pub filename: String,
    pub path: Option<String>,
    pub state: String,
    pub received: u64,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockRule {
    pub url_pattern: Option<String>,
    pub resource_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockRule {
    pub url_pattern: String,
    pub method: Option<String>,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body_b64: String,
    pub body_len: usize,
}

/// The resource types `Fetch.enable` filters by. Requests of the others are only told apart once paused.
pub const FETCH_FILTERS: [&str; 12] = [
    "Document", "Stylesheet", "Image", "Media", "Font", "Script", "XHR", "Fetch", "EventSource", "Ping", "CSPViolationReport", "Other",
];
const UNFILTERED_TYPES: [&str; 3] = ["Manifest", "Prefetch", "TextTrack"];

/// The DevTools name of a resource type, from that name in any case or from a common alias.
pub fn resource_type(raw: &str) -> Result<&'static str, String> {
    let raw = raw.trim().to_ascii_lowercase();
    let name = match raw.as_str() {
        "img" | "images" => "image",
        "fonts" => "font",
        "video" | "audio" => "media",
        "css" | "style" | "stylesheets" => "stylesheet",
        "js" | "scripts" => "script",
        "doc" => "document",
        "beacon" => "ping",
        "ws" | "websocket" => return Err("Chrome does not let WebSocket connections be blocked".into()),
        other => other,
    };
    let known = || FETCH_FILTERS.iter().chain(&UNFILTERED_TYPES);
    known().find(|t| t.eq_ignore_ascii_case(name)).copied().ok_or_else(|| {
        let names: Vec<String> = known().map(|t| t.to_ascii_lowercase()).collect();
        format!("unknown resource type '{raw}'; use a URL pattern or one of: {}", names.join(", "))
    })
}

/// Wildcard match (`*` matches 0+ chars) when `pattern` contains `*`, else case-insensitive substring match.
pub fn url_matches(pattern: &str, url: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() || p == "*" {
        return true;
    }
    let pl = p.to_ascii_lowercase();
    let ul = url.to_ascii_lowercase();
    if !pl.contains('*') {
        return ul.contains(&pl);
    }
    let parts: Vec<&str> = pl.split('*').collect();
    let mut pos = 0usize;
    let first = parts[0];
    if !first.is_empty() {
        if !ul.starts_with(first) {
            return false;
        }
        pos = first.len();
    }
    for part in &parts[1..parts.len().saturating_sub(1)] {
        if part.is_empty() {
            continue;
        }
        match ul[pos..].find(part) {
            Some(i) => pos += i + part.len(),
            None => return false,
        }
    }
    let last = parts[parts.len() - 1];
    if !last.is_empty() {
        return ul[pos..].ends_with(last);
    }
    true
}

#[derive(Clone, Debug)]
enum FetchAction {
    Fulfill(MockRule),
    Fail,
    Continue,
}

fn decide_fetch_action(d: &mut PageData, url: &str, method: &str, resource_type: &str) -> FetchAction {
    for m in d.fetch_mocks.iter().rev() {
        let method_ok = m.method.as_deref().is_none_or(|want| want.eq_ignore_ascii_case(method));
        if method_ok && url_matches(&m.url_pattern, url) {
            d.fetch_mocked_count += 1;
            return FetchAction::Fulfill(m.clone());
        }
    }
    for b in &d.fetch_blocks {
        let rt_ok = b.resource_type.as_deref().is_none_or(|want| want.eq_ignore_ascii_case(resource_type));
        let url_ok = b.url_pattern.as_deref().is_none_or(|pat| url_matches(pat, url));
        if rt_ok && url_ok {
            d.fetch_blocked_count += 1;
            return FetchAction::Fail;
        }
    }
    FetchAction::Continue
}

pub const ERR_KEEP: usize = 60;
pub const DL_KEEP: usize = 40;

#[derive(Debug, Default)]
pub struct PageData {
    pub target_id: String,
    pub main_frame: String,
    pub url: String,
    pub title: String,
    /// Bumps on every main-frame load event.
    pub loads: u64,
    /// Bumps on every `Page.domContentEventFired`.
    pub dom_loads: u64,
    pub loading: bool,
    /// Isolated-world execution context with the agent, if alive.
    pub context: Option<i64>,
    pub contexts_epoch: u64,
    /// Last `(loads, dom_loads, contexts_epoch)` at which closed Shadow DOM roots were synced.
    pub shadow_synced: Option<(u64, u64, u64)>,
    /// Timestamp of the last closed Shadow DOM sync (debounces repeated `mode=all` walks).
    pub shadow_synced_at: Option<Instant>,
    /// True when the child frame tree may have changed and `sync_inproc_subframes` should refresh it.
    pub frames_dirty: bool,
    /// Distinguish invalidations received while a frame tree request is in flight.
    pub frames_epoch: u64,
    pub inflight: HashMap<String, Instant>,
    pub last_net_activity: Option<Instant>,
    pub net: VecDeque<NetEntry>,
    pub net_seq: u64,
    pub errors: VecDeque<PageError>,
    pub err_seq: u64,
    /// Out-of-process cross-origin iframes (OOPIFs) attached to this page, keyed by frame/target id.
    pub subframes: HashMap<String, SubFrame>,
    pub dialog: Option<Dialog>,
    pub prompt_text: Option<String>,
    /// Pending intercepted native file chooser (from `Page.fileChooserOpened`).
    pub file_chooser: Option<FileChooser>,
    /// Whether `Runtime.enable` has been sent on this session (lazy by default for stealth).
    pub runtime_enabled: bool,
    /// Active CDP `Fetch.enable` interception rules (`net block` / `net mock`).
    pub fetch_blocks: Vec<BlockRule>,
    pub fetch_mocks: Vec<MockRule>,
    pub fetch_enabled: bool,
    pub fetch_blocked_count: u64,
    pub fetch_mocked_count: u64,
    /// Parameters of the `Emulation.setDeviceMetricsOverride` in force.
    pub metrics: Option<Value>,
    /// Last dispatched CSS mouse position on this tab (used for smooth pointer movement on live tabs).
    pub last_mouse: Option<(f64, f64)>,
    /// Mouse buttons bitmask currently held via `mouse_down` so `hover` drags smoothly.
    pub held_buttons: i64,
    /// Modifier keys bitmask currently held via `key_down` (Alt=1, Ctrl=2, Meta=4, Shift=8).
    pub held_mods: i64,
    pub closed: bool,
    pub crashed: bool,
}

impl PageData {
    fn invalidate_frames(&mut self) {
        self.frames_dirty = true;
        self.frames_epoch = self.frames_epoch.wrapping_add(1);
    }

    pub fn push_error(&mut self, kind: impl Into<String>, text: String, is_error: bool) {
        let text = crate::model::clip(&text, 200);
        if text.is_empty() {
            return;
        }
        self.err_seq += 1;
        self.errors.push_back(PageError { seq: self.err_seq, kind: kind.into(), text, is_error });
        while self.errors.len() > ERR_KEEP {
            self.errors.pop_front();
        }
    }

    /// Return `(new_cursor, lines)` with up to 5 error lines (JS exceptions, console.error,
    /// HTTP 4xx/5xx, network failures) recorded after `since`.
    pub fn errors_since(&self, since: u64) -> (u64, Vec<String>) {
        let matching: Vec<String> = self
            .errors
            .iter()
            .filter(|e| e.seq > since && e.is_error)
            .map(|e| format!("[{}] {}", e.kind, e.text))
            .collect();
        let total = matching.len();
        let lines = if total <= 5 {
            matching
        } else {
            let mut out: Vec<String> = matching.into_iter().rev().take(5).collect();
            out.reverse();
            out.push(format!("(+{} earlier errors; observe mode=console for full log)", total - 5));
            out
        };
        (self.err_seq, lines)
    }

    pub fn format_console(&self) -> String {
        if self.errors.is_empty() {
            return "(no console errors, warnings, or failed requests)".into();
        }
        let mut out = format!("{} entries:\n", self.errors.len());
        for e in &self.errors {
            out.push_str(&format!("#{} [{}] {}\n", e.seq, e.kind, e.text));
        }
        out
    }

    pub fn archive(&self) -> ArchivedPage {
        ArchivedPage {
            net: self.net.clone(),
            net_seq: self.net_seq,
            errors: self.errors.clone(),
            err_seq: self.err_seq,
            rules: (self.fetch_blocks.clone(), self.fetch_mocks.clone(), self.fetch_blocked_count, self.fetch_mocked_count),
            metrics: self.metrics.clone(),
        }
    }

    pub fn restore(&mut self, a: ArchivedPage) {
        if self.net.is_empty() && self.net_seq == 0 {
            self.net = a.net;
            self.net_seq = a.net_seq;
        }
        if self.errors.is_empty() && self.err_seq == 0 {
            self.errors = a.errors;
            self.err_seq = a.err_seq;
        }
        (self.fetch_blocks, self.fetch_mocks, self.fetch_blocked_count, self.fetch_mocked_count) = a.rules;
        self.metrics = a.metrics;
    }
}

/// Remember `page` for `target`, among a bounded number of tabs.
pub fn keep_page(kept: &mut HashMap<String, ArchivedPage>, target: &str, page: ArchivedPage) {
    if kept.len() >= 64
        && !kept.contains_key(target)
        && let Some(old) = kept.keys().next().cloned()
    {
        kept.remove(&old);
    }
    kept.insert(target.to_string(), page);
}

impl ArchivedPage {
    pub fn errors_since(&self, since: u64) -> (u64, Vec<String>) {
        let matching: Vec<String> = self
            .errors
            .iter()
            .filter(|e| e.seq > since && e.is_error)
            .map(|e| format!("[{}] {}", e.kind, e.text))
            .collect();
        let total = matching.len();
        let lines = if total <= 5 {
            matching
        } else {
            let mut out: Vec<String> = matching.into_iter().rev().take(5).collect();
            out.reverse();
            out.push(format!("(+{} earlier errors; observe mode=console for full log)", total - 5));
            out
        };
        (self.err_seq, lines)
    }

    pub fn format_console(&self) -> String {
        if self.errors.is_empty() {
            return "(no console errors, warnings, or failed requests)".into();
        }
        let mut out = format!("{} entries:\n", self.errors.len());
        for e in &self.errors {
            out.push_str(&format!("#{} [{}] {}\n", e.seq, e.kind, e.text));
        }
        out
    }
}

pub struct PageState {
    pub data: Mutex<PageData>,
    pub cv: Condvar,
}

impl PageState {
    pub(super) fn defer_subframe(&self, frame_id: &str, epoch: u64, until: Instant) {
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sf) = d.subframes.get_mut(frame_id)
            && sf.context_epoch == epoch
        {
            sf.skip_until = Some(until);
        }
    }

    /// Wait until `pred` holds or the deadline passes; returns whether it holds.
    pub fn wait_until(&self, deadline: Instant, mut pred: impl FnMut(&PageData) -> bool) -> bool {
        let mut g = self.data.lock().unwrap();
        loop {
            if pred(&g) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline || g.closed {
                return pred(&g);
            }
            if crate::workers::is_cancelled() { return false; }
            g = self.cv.wait_timeout(g, (deadline - now).min(Duration::from_millis(100))).unwrap().0;
        }
    }
}

/// What a call on a page gets when the tab goes away under it.
pub const TAB_CLOSED: &str = "the tab was closed";

type Reply = Sender<Result<Value, String>>;

/// Calls waiting for their answer, with the page session each one went to.
struct Calls {
    alive: bool,
    waiting: HashMap<u64, (Option<String>, Reply)>,
}

impl Default for Calls {
    fn default() -> Self {
        Self { alive: true, waiting: HashMap::new() }
    }
}

impl Calls {
    fn try_add(&mut self, id: u64, session: Option<&str>, tx: Reply) -> bool {
        if !self.alive {
            return false;
        }
        self.waiting.insert(id, (session.map(str::to_string), tx));
        true
    }

    fn take(&mut self, id: u64) -> Option<Reply> {
        self.waiting.remove(&id).map(|(_, tx)| tx)
    }

    /// The session's page went away: its calls will get no answer, so end them now.
    fn fail_session(&mut self, session: &str, why: &str) {
        let ids: Vec<u64> = self.waiting.iter().filter(|(_, (s, _))| s.as_deref() == Some(session)).map(|(id, _)| *id).collect();
        for id in ids {
            if let Some(tx) = self.take(id) {
                let _ = tx.send(Err(why.to_string()));
            }
        }
    }

    fn fail_all(&mut self, why: &str) {
        self.alive = false;
        for (_, (_, tx)) in self.waiting.drain() {
            let _ = tx.send(Err(why.to_string()));
        }
    }
}

/// Wraps the reader's `TcpStream`: allows writes during the WebSocket handshake, then suppresses
/// tungstenite's implicit Pong/Close writes during `read()` so every outbound frame is serialized
/// through the single `Transport::Ws` writer mutex.
#[derive(Debug)]
struct ReaderStream {
    stream: TcpStream,
    suppress_writes: bool,
}

impl std::io::Read for ReaderStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl std::io::Write for ReaderStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.suppress_writes {
            return Ok(buf.len());
        }
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.suppress_writes {
            return Ok(());
        }
        self.stream.flush()
    }
}

enum Transport {
    Ws(Box<Mutex<WebSocket<TcpStream>>>),
    Bridge(Arc<crate::web::bridge::BridgeLink>),
}

impl Transport {
    fn send(&self, msg: &Value, timeout: Option<Duration>) -> Result<(), String> {
        match self {
            Transport::Ws(w) => w
                .lock()
                .unwrap()
                .send(Message::text(msg.to_string()))
                .map_err(|e| format!("cdp send: {e}")),
            Transport::Bridge(link) => link.send_cdp_raw(msg, timeout),
        }
    }

    fn send_control(&self, msg: Message) {
        if let Transport::Ws(w) = self {
            let _ = w.lock().unwrap().send(msg);
        }
    }
}

pub struct Cdp {
    transport: Transport,
    next: AtomicU64,
    pending: Mutex<Calls>,
    pub pages: Mutex<HashMap<String, Arc<PageState>>>,
    /// Maps child OOPIF `sessionId` -> `(parent_page_sessionId, child_frame_id)`.
    child_to_parent: Mutex<HashMap<String, (String, String)>>,
    /// What pages held whose session the browser ended by itself, by target id, until the next attach takes it.
    detached: Mutex<HashMap<String, ArchivedPage>>,
    downloads: Mutex<VecDeque<DownloadEntry>>,
    download_seq: AtomicU64,
    download_dir: Mutex<Option<String>>,
}

pub const NET_KEEP: usize = 300;

impl Cdp {
    /// Connect to a DevTools browser endpoint; the handshake may take up to `handshake` (a user's
    /// Chrome holds it until they allow the connection).
    pub fn connect(port: u16, path: &str, handshake: Duration) -> Result<Arc<Cdp>, String> {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(450))
            .map_err(|e| format!("devtools connect: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(handshake));
        let url = format!("ws://127.0.0.1:{port}{path}");
        let cfg = WebSocketConfig::default().max_message_size(Some(256 << 20)).max_frame_size(Some(256 << 20));
        let rs = ReaderStream { stream, suppress_writes: false };
        let (mut reader, _) = tungstenite::client::client_with_config(url.as_str(), rs, Some(cfg))
            .map_err(|e| format!("devtools handshake: {e}"))?;
        let _ = reader.get_ref().stream.set_read_timeout(None);
        reader.get_mut().suppress_writes = true;
        let wstream = reader.get_ref().stream.try_clone().map_err(|e| e.to_string())?;
        let writer = WebSocket::from_raw_socket(wstream, Role::Client, Some(cfg));
        let cdp = Arc::new(Cdp {
            transport: Transport::Ws(Box::new(Mutex::new(writer))),
            next: AtomicU64::new(1),
            pending: Mutex::new(Calls::default()),
            pages: Mutex::new(HashMap::new()),
            child_to_parent: Mutex::new(HashMap::new()),
            detached: Mutex::new(HashMap::new()),
            downloads: Mutex::new(VecDeque::new()),
            download_seq: AtomicU64::new(0),
            download_dir: Mutex::new(None),
        });
        let c = cdp.clone();
        std::thread::Builder::new()
            .name("cdp-reader".into())
            .spawn(move || c.read_loop(reader))
            .map_err(|e| e.to_string())?;
        Ok(cdp)
    }

    /// Tunnel full CDP through the connected MV3 extension (`chrome.debugger` over Native Messaging),
    /// eliminating Chrome's per-connection Allow dialog and avoiding any listening TCP port.
    pub fn from_bridge(link: Arc<crate::web::bridge::BridgeLink>) -> Result<Arc<Cdp>, String> {
        let rx = link.attach_cdp()?;
        let cdp = Arc::new(Cdp {
            transport: Transport::Bridge(link),
            next: AtomicU64::new(1),
            pending: Mutex::new(Calls::default()),
            pages: Mutex::new(HashMap::new()),
            child_to_parent: Mutex::new(HashMap::new()),
            detached: Mutex::new(HashMap::new()),
            downloads: Mutex::new(VecDeque::new()),
            download_seq: AtomicU64::new(0),
            download_dir: Mutex::new(None),
        });
        let c = cdp.clone();
        std::thread::Builder::new()
            .name("cdp-bridge-reader".into())
            .spawn(move || c.read_bridge_loop(rx))
            .map_err(|e| e.to_string())?;
        Ok(cdp)
    }

    pub fn alive(&self) -> bool {
        // A replaced bridge link is dead before its reader thread has noticed.
        let linked = match &self.transport {
            Transport::Bridge(link) => link.alive(),
            Transport::Ws(_) => true,
        };
        linked && self.pending.lock().unwrap().alive
    }

    fn handle_message(&self, mut v: Value) {
        if let Some(id) = v.get("id").and_then(Value::as_u64) {
            let waiter = self.pending.lock().unwrap().take(id);
            if let Some(tx) = waiter {
                let r = match v.get("error") {
                    Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("cdp error").to_string()),
                    None => Ok(v.get_mut("result").map(Value::take).unwrap_or(Value::Null)),
                };
                let _ = tx.send(r);
            }
            return;
        }
        self.on_event(&v);
    }

    fn on_disconnect(&self) {
        self.pending.lock().unwrap().fail_all("browser connection closed");
        for p in self.pages.lock().unwrap().values() {
            p.data.lock().unwrap().closed = true;
            p.cv.notify_all();
        }
        crate::log!("cdp: connection closed");
    }

    fn read_loop(self: Arc<Self>, mut ws: WebSocket<ReaderStream>) {
        loop {
            let msg = match ws.read() {
                Ok(Message::Text(t)) => t,
                Ok(Message::Ping(payload)) => {
                    self.transport.send_control(Message::Pong(payload));
                    continue;
                }
                Ok(Message::Close(frame)) => {
                    self.transport.send_control(Message::Close(frame));
                    break;
                }
                Err(_) => break,
                Ok(_) => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(msg.as_str()) else { continue };
            self.handle_message(v);
        }
        self.on_disconnect();
    }

    fn read_bridge_loop(self: Arc<Self>, rx: mpsc::Receiver<Value>) {
        while let Ok(v) = rx.recv() {
            self.handle_message(v);
        }
        self.on_disconnect();
    }

    fn on_event(&self, v: &Value) {
        let method = v.get("method").and_then(Value::as_str).unwrap_or("");
        let p = &v["params"];
        if matches!(method, "Browser.downloadWillBegin" | "Page.downloadWillBegin") {
            self.record_download_begin(p);
            return;
        }
        if matches!(method, "Browser.downloadProgress" | "Page.downloadProgress") {
            self.record_download_progress(p);
            return;
        }
        if method == "Target.detachedFromTarget" {
            if let Some(s) = p.get("sessionId").and_then(Value::as_str) {
                let parent = self.child_to_parent.lock().unwrap().remove(s);
                if let Some((parent_sid, frame_id)) = parent {
                    self.pending.lock().unwrap().fail_session(s, TAB_CLOSED);
                    if let Some(ps) = self.pages.lock().unwrap().get(&parent_sid).cloned() {
                        let mut d = ps.data.lock().unwrap();
                        if d.subframes.get(&frame_id).is_some_and(|sf| sf.session_id == s) {
                            d.subframes.remove(&frame_id);
                            d.invalidate_frames();
                        }
                        if d.file_chooser.as_ref().is_some_and(|fc| fc.session_id.as_deref() == Some(s)) {
                            d.file_chooser = None;
                        }
                        drop(d);
                        ps.cv.notify_all();
                    }
                    return;
                }
                if let Some(ps) = self.page(s) {
                    let (target, page) = {
                        let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
                        (d.target_id.clone(), d.archive())
                    };
                    keep_page(&mut self.detached.lock().unwrap_or_else(|e| e.into_inner()), &target, page);
                }
                self.forget_session(s);
            }
            return;
        }
        let Some(sid) = v.get("sessionId").and_then(Value::as_str) else { return };
        if method == "Fetch.requestPaused" {
            self.handle_fetch_paused(sid, p);
            return;
        }
        let parent = self.child_to_parent.lock().unwrap().get(sid).cloned();
        if let Some((parent_sid, frame_id)) = parent {
            let Some(ps) = self.pages.lock().unwrap().get(&parent_sid).cloned() else { return };
            let mut d = ps.data.lock().unwrap();
            match method {
                "Runtime.executionContextDestroyed" => {
                    if let Some(sf) = d.subframes.get_mut(&frame_id)
                        && sf.session_id == sid
                        && sf.context == p["executionContextId"].as_i64()
                    {
                        sf.invalidate_context();
                    }
                }
                "Runtime.executionContextsCleared" => {
                    if let Some(sf) = d.subframes.get_mut(&frame_id)
                        && sf.session_id == sid
                    {
                        sf.invalidate_context();
                    }
                }
                "Page.frameNavigated" => {
                    let f = &p["frame"];
                    if f["id"].as_str() == Some(frame_id.as_str())
                        && let Some(sf) = d.subframes.get_mut(&frame_id)
                        && sf.session_id == sid
                    {
                        sf.url = f["url"].as_str().unwrap_or("").to_string();
                        sf.invalidate_context();
                        sf.skip_until = None;
                        if d.file_chooser.as_ref().is_some_and(|fc| fc.session_id.as_deref() == Some(sid)) {
                            d.file_chooser = None;
                        }
                    }
                }
                "Page.fileChooserOpened" => {
                    if let Some(bid) = p["backendNodeId"].as_i64() {
                        d.file_chooser = Some(FileChooser {
                            backend_node_id: bid,
                            frame_id: p["frameId"].as_str().unwrap_or(&frame_id).to_string(),
                            mode: p["mode"].as_str().unwrap_or("selectSingle").to_string(),
                            session_id: Some(sid.to_string()),
                        });
                    }
                }
                "Runtime.consoleAPICalled" => record_console(&mut d, p, "[iframe] "),
                "Runtime.exceptionThrown" => record_exception(&mut d, p, "[iframe] "),
                _ => return,
            }
            drop(d);
            ps.cv.notify_all();
            return;
        }
        let Some(ps) = self.pages.lock().unwrap().get(sid).cloned() else { return };
        let mut d = ps.data.lock().unwrap();
        if d.closed { return; }
        match method {
            "Target.attachedToTarget" => {
                if p["targetInfo"]["type"].as_str() == Some("iframe")
                    && let (Some(child_sid), Some(frame_id)) =
                        (p["sessionId"].as_str(), p["targetInfo"]["targetId"].as_str())
                {
                    let url = p["targetInfo"]["url"].as_str().unwrap_or("").to_string();
                    let replaced = d.subframes.insert(
                        frame_id.to_string(),
                        SubFrame {
                            session_id: child_sid.to_string(),
                            target_id: frame_id.to_string(),
                            url,
                            context: None,
                            context_epoch: SubFrame::next_context_epoch(),
                            initialized: false,
                            in_process: false,
                            skip_until: None,
                        },
                    );
                    d.invalidate_frames();
                    // A process swap can attach the replacement before detaching the old frame.
                    // In-process frames share the page session, whose calls must stay alive.
                    let old_child = replaced.filter(|sf| !sf.in_process && sf.session_id != child_sid);
                    if d.file_chooser.as_ref().is_some_and(|fc| match &fc.session_id {
                        Some(s) => old_child.as_ref().is_some_and(|old| old.session_id == *s),
                        None => fc.frame_id == frame_id,
                    }) {
                        d.file_chooser = None;
                    }
                    if let Some(old) = &old_child {
                        self.pending.lock().unwrap().fail_session(&old.session_id, TAB_CLOSED);
                    }
                    let mut c2p = self.child_to_parent.lock().unwrap();
                    if let Some(old) = old_child {
                        c2p.remove(&old.session_id);
                    }
                    c2p.insert(child_sid.to_string(), (sid.to_string(), frame_id.to_string()));
                }
            }
            "Page.frameAttached" => {
                d.invalidate_frames();
            }
            "Page.frameNavigated" => {
                d.invalidate_frames();
                let f = &p["frame"];
                if f.get("parentId").is_none() {
                    d.main_frame = f["id"].as_str().unwrap_or("").to_string();
                    d.url = f["url"].as_str().unwrap_or("").to_string();
                    // Invalidate isolated-world context even when Runtime.enable is omitted (stealth mode).
                    d.context = None;
                    d.contexts_epoch += 1;
                    d.file_chooser = None;
                    d.inflight.clear();
                    d.subframes.retain(|_, sf| !sf.in_process);
                    for sf in d.subframes.values_mut() {
                        sf.skip_until = None;
                    }
                } else if let Some(fid) = f["id"].as_str() {
                    if let Some(sf) = d.subframes.get_mut(fid)
                        && sf.in_process
                    {
                        sf.url = f["url"].as_str().unwrap_or("").to_string();
                        sf.invalidate_context();
                        sf.skip_until = None;
                    }
                    if d.file_chooser.as_ref().is_some_and(|fc| fc.session_id.is_none() && fc.frame_id == fid) {
                        d.file_chooser = None;
                    }
                }
            }
            "Page.frameDetached" => {
                d.invalidate_frames();
                if let Some(fid) = p["frameId"].as_str() {
                    if d.subframes.get(fid).is_some_and(|sf| sf.in_process) {
                        d.subframes.remove(fid);
                    }
                    if d.file_chooser.as_ref().is_some_and(|fc| fc.session_id.is_none() && fc.frame_id == fid) {
                        d.file_chooser = None;
                    }
                }
            }
            "Page.fileChooserOpened" => {
                if let Some(bid) = p["backendNodeId"].as_i64() {
                    d.file_chooser = Some(FileChooser {
                        backend_node_id: bid,
                        frame_id: p["frameId"].as_str().unwrap_or("").to_string(),
                        mode: p["mode"].as_str().unwrap_or("selectSingle").to_string(),
                        session_id: None,
                    });
                }
            }
            "Page.frameStartedLoading" => {
                if p["frameId"].as_str() == Some(d.main_frame.as_str()) {
                    d.loading = true;
                }
            }
            "Page.frameStoppedLoading" => {
                if p["frameId"].as_str() == Some(d.main_frame.as_str()) {
                    d.loading = false;
                }
            }
            "Page.domContentEventFired" => {
                d.dom_loads += 1;
                d.invalidate_frames();
            }
            "Page.loadEventFired" => {
                d.loads += 1;
                d.loading = false;
                d.invalidate_frames();
            }
            "Page.navigatedWithinDocument" => {
                if p["frameId"].as_str() == Some(d.main_frame.as_str()) {
                    d.url = p["url"].as_str().unwrap_or("").to_string();
                }
            }
            "Runtime.executionContextDestroyed" => {
                let gone_id = p["executionContextId"].as_i64();
                if d.context == gone_id {
                    d.context = None;
                    d.contexts_epoch += 1;
                }
                for sf in d.subframes.values_mut() {
                    if sf.in_process && sf.context == gone_id {
                        sf.invalidate_context();
                    }
                }
            }
            "Runtime.executionContextsCleared" => {
                d.context = None;
                d.contexts_epoch += 1;
                for sf in d.subframes.values_mut() {
                    if sf.in_process {
                        sf.invalidate_context();
                    }
                }
            }
            "Runtime.consoleAPICalled" => record_console(&mut d, p, ""),
            "Runtime.exceptionThrown" => record_exception(&mut d, p, ""),
            "Page.javascriptDialogOpening" => {
                d.dialog = Some(Dialog {
                    kind: p["type"].as_str().unwrap_or("alert").to_string(),
                    message: p["message"].as_str().unwrap_or("").to_string(),
                    default_prompt: p["defaultPrompt"].as_str().unwrap_or("").to_string(),
                });
                d.prompt_text = None;
            }
            "Page.javascriptDialogClosed" => d.dialog = None,
            "Inspector.targetCrashed" => d.crashed = true,
            "Network.requestWillBeSent" => {
                let now = Instant::now();
                d.last_net_activity = Some(now);
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                let kind = p["type"].as_str().unwrap_or("").to_string();
                if matches!(kind.as_str(), "XHR" | "Fetch" | "EventSource") {
                    d.inflight.retain(|_, t| now.saturating_duration_since(*t) <= Duration::from_secs(180));
                    d.inflight.insert(rid.clone(), now);
                }
                d.net_seq += 1;
                let n = d.net_seq;
                d.net.push_back(NetEntry {
                    n,
                    request_id: rid,
                    method: p["request"]["method"].as_str().unwrap_or("").to_string(),
                    url: p["request"]["url"].as_str().unwrap_or("").to_string(),
                    kind,
                    ..NetEntry::default()
                });
                while d.net.len() > NET_KEEP {
                    d.net.pop_front();
                }
            }
            "Network.responseReceived" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("");
                let status = p["response"]["status"].as_u64().unwrap_or(0) as u16;
                let mime = p["response"]["mimeType"].as_str().unwrap_or("").to_string();
                let retry_after = (status == 429)
                    .then(|| {
                        p["response"]["headers"].as_object().and_then(|hdrs| {
                            hdrs.iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                                .and_then(|(_, v)| v.as_str())
                                .and_then(crate::net::parse_retry_after_secs)
                        })
                    })
                    .flatten();
                let mut err_info: Option<(String, String)> = None;
                let mut rate_feedback: Option<String> = None;
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.status = status;
                    e.mime = mime;
                    if status >= 400 && !is_noisy_favicon(&e.url) {
                        err_info = Some((e.method.clone(), e.url.clone()));
                    }
                    if status == 429
                        || ((200..400).contains(&status)
                            && matches!(e.kind.as_str(), "Document" | "XHR" | "Fetch"))
                    {
                        rate_feedback = Some(e.url.clone());
                    }
                }
                if let Some(url) = rate_feedback {
                    crate::net::record_global_http_status(&url, status, retry_after);
                }
                if let Some((method, url)) = err_info {
                    d.push_error(format!("http {status}"), format!("{method} {}", crate::model::clip(strip_query(&url), 120)), true);
                }
            }
            "Network.dataReceived" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("");
                let data_len = p["dataLength"].as_u64();
                let enc_len = p["encodedDataLength"].as_u64();
                let len = data_len.or(enc_len).unwrap_or(0);
                let wire_len = enc_len.filter(|&n| n > 0).or(data_len).unwrap_or(0);
                let mut wire_url: Option<String> = None;
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.size = e.size.saturating_add(len);
                    if wire_len > 0 {
                        wire_url = Some(e.url.clone());
                    }
                }
                if let Some(url) = wire_url {
                    crate::net::record_global_wire_bytes(&url, wire_len);
                }
            }
            "Network.webSocketCreated" => {
                d.net_seq += 1;
                let n = d.net_seq;
                d.net.push_back(NetEntry {
                    n,
                    request_id: p["requestId"].as_str().unwrap_or("").into(),
                    url: p["url"].as_str().unwrap_or("").into(),
                    method: "WS".into(),
                    kind: "WebSocket".into(),
                    ..Default::default()
                });
                while d.net.len() > NET_KEEP { d.net.pop_front(); }
            }
            "Network.webSocketFrameReceived" => {
                let rid = p["requestId"].as_str().unwrap_or("");
                if p["response"]["opcode"].as_f64() == Some(1.0)
                    && let Some(data) = p["response"]["payloadData"].as_str()
                    && let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid && e.kind == "WebSocket")
                    && e.body_chunks.len() + data.len() < 64 * 1024
                {
                    e.body_chunks.push_str(data);
                    e.body_chunks.push('\n');
                    e.size = e.body_chunks.len() as u64;
                }
            }
            "Network.webSocketClosed" => {
                let rid = p["requestId"].as_str().unwrap_or("");
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid && e.kind == "WebSocket") {
                    e.done = true;
                }
            }
            "Network.eventSourceMessageReceived" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("");
                let ev_name = p["eventName"].as_str().unwrap_or("");
                let data = p["data"].as_str().unwrap_or("");
                let named = !ev_name.is_empty() && ev_name != "message";
                let overhead = "data: \n\n".len() + if named { "event: \n".len() } else { 0 };
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid)
                    && let Some(mut left) = (64 * 1024usize).checked_sub(e.body_chunks.len() + overhead)
                {
                    if named {
                        let name = &ev_name[..ev_name.floor_char_boundary(left)];
                        left -= name.len();
                        e.body_chunks.push_str("event: ");
                        e.body_chunks.push_str(name);
                        e.body_chunks.push('\n');
                    }
                    e.body_chunks.push_str("data: ");
                    e.body_chunks.push_str(&data[..data.floor_char_boundary(left)]);
                    e.body_chunks.push_str("\n\n");
                    e.size = e.body_chunks.len() as u64;
                }
            }
            "Network.loadingFinished" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                d.inflight.remove(&rid);
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.done = true;
                    let enc = p["encodedDataLength"].as_f64().unwrap_or(0.0) as u64;
                    if enc > 0 {
                        e.size = enc;
                    }
                }
            }
            "Network.loadingFailed" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                d.inflight.remove(&rid);
                let err_text = p["errorText"].as_str().unwrap_or("failed").to_string();
                let canceled = p["canceled"].as_bool() == Some(true);
                let has_blocks = !d.fetch_blocks.is_empty();
                let mut failed_url = None;
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.done = true;
                    e.failed = Some(err_text.clone());
                    let blocked_by_us = err_text.starts_with("net::ERR_BLOCKED_BY_CLIENT") && has_blocks;
                    if !(canceled || is_noisy_favicon(&e.url) || blocked_by_us) {
                        failed_url = Some(e.url.clone());
                    }
                }
                if let Some(url) = failed_url {
                    d.push_error("net fail", format!("{err_text} {}", crate::model::clip(strip_query(&url), 120)), true);
                }
            }
            _ => return,
        }
        drop(d);
        ps.cv.notify_all();
    }

    fn handle_fetch_paused(&self, sid: &str, p: &Value) {
        let Some(rid) = p["requestId"].as_str() else { return };
        let url = p["request"]["url"].as_str().unwrap_or("");
        let req_method = p["request"]["method"].as_str().unwrap_or("GET");
        let rtype = p["resourceType"].as_str().unwrap_or("");
        let ps = self.pages.lock().unwrap().get(sid).cloned().or_else(|| {
            let parent = self.child_to_parent.lock().unwrap().get(sid).map(|(p, _)| p.clone())?;
            self.pages.lock().unwrap().get(&parent).cloned()
        });
        let action = match ps {
            Some(ps) => {
                let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
                decide_fetch_action(&mut d, url, req_method, rtype)
            }
            None => FetchAction::Continue,
        };
        match action {
            FetchAction::Fulfill(m) => {
                let headers: Vec<Value> = m
                    .headers
                    .into_iter()
                    .map(|(name, value)| json!({"name": name, "value": value}))
                    .collect();
                let sent = self.send_pipelined(
                    Some(sid),
                    "Fetch.fulfillRequest",
                    json!({
                        "requestId": rid,
                        "responseCode": m.status,
                        // Without a phrase Chrome refuses the codes it has none for, and the page waits forever.
                        "responsePhrase": StatusCode::from_u16(m.status).ok().and_then(|s| s.canonical_reason()).unwrap_or("Unknown"),
                        "responseHeaders": headers,
                        "body": m.body_b64,
                    }),
                );
                if let Err(e) = sent {
                    // Too large for the extension's port, say. A request left paused would hang the page.
                    crate::log!("net mock not delivered: {e}");
                    let _ = self.send_pipelined(Some(sid), "Fetch.failRequest", json!({"requestId": rid, "errorReason": "Failed"}));
                }
            }
            FetchAction::Fail => {
                let _ = self.send_pipelined(
                    Some(sid),
                    "Fetch.failRequest",
                    json!({"requestId": rid, "errorReason": "BlockedByClient"}),
                );
            }
            FetchAction::Continue => {
                let _ = self.send_pipelined(Some(sid), "Fetch.continueRequest", json!({"requestId": rid}));
            }
        }
    }

    /// Send a CDP command without waiting for its reply (used to pipeline independent setup calls
    /// before a final awaited call on the same session, which flushes FIFO ordering).
    pub fn send_pipelined(&self, session: Option<&str>, method: &str, params: Value) -> Result<(), String> {
        if !self.alive() {
            return Err("browser connection closed".into());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        self.transport.send(&msg, None)
    }

    pub fn call(&self, session: Option<&str>, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        if !self.pending.lock().unwrap().try_add(id, session, tx) {
            return Err("browser connection closed".into());
        }
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        if let Err(e) = self.transport.send(&msg, Some(timeout)) {
            self.pending.lock().unwrap().take(id);
            return Err(e);
        }
        match crate::workers::wait_reply(&rx, timeout, method == "Runtime.evaluate" || method == "Network.getResponseBody") {
            Ok(r) => r.map_err(|e| format!("{method}: {e}")),
            Err(_) => {
                self.pending.lock().unwrap().take(id);
                if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
                Err(format!("{method}: no answer in {}ms", timeout.as_millis()))
            }
        }
    }

    /// Like `call`, but gives up waiting (Ok(None)) as soon as `abort` holds, e.g. when the
    /// input opened a page dialog that blocks the renderer until it is answered.
    pub fn call_unless(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
        abort: impl Fn() -> bool,
    ) -> Result<Option<Value>, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        if !self.pending.lock().unwrap().try_add(id, session, tx) {
            return Err("browser connection closed".into());
        }
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        if let Err(e) = self.transport.send(&msg, Some(timeout)) {
            self.pending.lock().unwrap().take(id);
            return Err(e);
        }
        let start = Instant::now();
        loop {
            let left = timeout.saturating_sub(start.elapsed());
            match rx.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok(r) => return r.map(Some).map_err(|e| format!("{method}: {e}")),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("browser connection closed".into()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if abort() {
                        self.pending.lock().unwrap().take(id);
                        return Ok(None);
                    }
                    if start.elapsed() >= timeout {
                        self.pending.lock().unwrap().take(id);
                        return Err(format!("{method}: no answer in {}ms", timeout.as_millis()));
                    }
                }
            }
        }
    }

    pub fn forget_session(&self, session: &str) {
        let page = self.pages.lock().unwrap().remove(session);
        if let Some(ps) = page {
            ps.data.lock().unwrap().closed = true;
            ps.cv.notify_all();
        }
        // A parent detach need not be followed by individual iframe detach events.
        let children: Vec<_> = self.child_to_parent.lock().unwrap()
            .extract_if(|_, (parent, _)| parent == session)
            .map(|(child, _)| child)
            .collect();
        let mut pending = self.pending.lock().unwrap();
        pending.fail_session(session, TAB_CLOSED);
        for child in children {
            pending.fail_session(&child, TAB_CLOSED);
        }
    }

    pub fn take_detached(&self, target: &str) -> Option<ArchivedPage> {
        self.detached.lock().unwrap_or_else(|e| e.into_inner()).remove(target)
    }

    pub fn take_all_detached(&self) -> HashMap<String, ArchivedPage> {
        std::mem::take(&mut *self.detached.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn page(&self, session: &str) -> Option<Arc<PageState>> {
        self.pages.lock().unwrap().get(session).cloned()
    }

    pub fn add_page(&self, session: &str, target_id: &str) -> Arc<PageState> {
        let ps = Arc::new(PageState {
            data: Mutex::new(PageData { target_id: target_id.to_string(), frames_dirty: true, ..PageData::default() }),
            cv: Condvar::new(),
        });
        self.pages.lock().unwrap_or_else(|e| e.into_inner()).insert(session.to_string(), ps.clone());
        ps
    }

    pub fn set_download_dir(&self, dir: String) {
        *self.download_dir.lock().unwrap() = Some(dir);
    }

    fn record_download_begin(&self, p: &Value) {
        let guid = p["guid"].as_str().unwrap_or("").to_string();
        if guid.is_empty() {
            return;
        }
        let url = p["url"].as_str().unwrap_or("").to_string();
        let filename = p["suggestedFilename"].as_str().unwrap_or("").to_string();
        let path = self.download_dir.lock().unwrap().as_ref().and_then(|dir| {
            (!filename.is_empty()).then(|| std::path::Path::new(dir).join(&filename).to_string_lossy().into_owned())
        });
        let mut dls = self.downloads.lock().unwrap();
        if let Some(e) = dls.iter_mut().find(|d| d.guid == guid) {
            if !filename.is_empty() {
                e.filename = filename;
            }
            if !url.is_empty() {
                e.url = url;
            }
            if e.path.is_none() {
                e.path = path;
            }
            return;
        }
        dls.push_back(DownloadEntry { seq: 0, guid, url, filename, path, state: "inProgress".into(), received: 0, total: 0 });
        while dls.len() > DL_KEEP {
            dls.pop_front();
        }
    }

    fn record_download_progress(&self, p: &Value) {
        let guid = p["guid"].as_str().unwrap_or("");
        if guid.is_empty() {
            return;
        }
        let state = p["state"].as_str().unwrap_or("inProgress").to_string();
        let received = p["receivedBytes"].as_f64().unwrap_or(0.0) as u64;
        let total = p["totalBytes"].as_f64().unwrap_or(0.0) as u64;
        let fp = p["filePath"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let mut dls = self.downloads.lock().unwrap();
        let entry = match dls.iter_mut().find(|d| d.guid == guid) {
            Some(e) => e,
            None => {
                dls.push_back(DownloadEntry {
                    seq: 0,
                    guid: guid.to_string(),
                    url: String::new(),
                    filename: fp
                        .as_deref()
                        .and_then(|s| std::path::Path::new(s).file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: None,
                    // The first event after connecting may already be terminal.
                    state: String::new(),
                    received: 0,
                    total: 0,
                });
                while dls.len() > DL_KEEP {
                    dls.pop_front();
                }
                dls.back_mut().unwrap()
            }
        };
        if let Some(fp) = fp {
            entry.path = Some(fp);
        }
        entry.received = received;
        if total > 0 {
            entry.total = total;
        }
        let finished_now = entry.state != state && matches!(state.as_str(), "completed" | "canceled");
        entry.state = state;
        if finished_now {
            entry.seq = self.download_seq.fetch_add(1, Ordering::SeqCst) + 1;
        }
    }

    pub fn downloads_since(&self, since: u64) -> (u64, Vec<String>) {
        let dls = self.downloads.lock().unwrap();
        let cur = self.download_seq.load(Ordering::SeqCst);
        let lines = dls
            .iter()
            .filter(|d| d.seq > since)
            .map(|d| {
                let name = if !d.filename.is_empty() { d.filename.as_str() } else { d.guid.as_str() };
                match (&d.path, d.state.as_str()) {
                    (Some(p), "completed") => format!("{name} -> {p} ({}B)", d.received),
                    (None, "completed") => format!("{name} (completed, {}B)", d.received),
                    (_, st) => format!("{name} ({st})"),
                }
            })
            .collect();
        (cur, lines)
    }

    pub fn format_downloads(&self) -> String {
        let dls = self.downloads.lock().unwrap();
        if dls.is_empty() {
            let dir = self.download_dir.lock().unwrap().clone();
            return match dir {
                Some(d) => format!("(no downloads yet; agent download folder: {d})"),
                None => "(no downloads recorded yet)".into(),
            };
        }
        let mut out = format!("{} downloads:\n", dls.len());
        for d in dls.iter() {
            let name = if !d.filename.is_empty() { d.filename.as_str() } else { d.guid.as_str() };
            let path = d.path.as_deref().unwrap_or("(browser default folder)");
            out.push_str(&format!("- {name} [{}] {}B -> {path}\n", d.state, d.received));
        }
        out
    }
}

fn strip_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

fn is_noisy_favicon(url: &str) -> bool {
    strip_query(url).to_ascii_lowercase().ends_with("/favicon.ico")
}

fn format_console_args(args: &[Value]) -> String {
    let parts: Vec<String> = args
        .iter()
        .filter_map(|a| {
            if let Some(s) = a.get("value").and_then(Value::as_str) {
                Some(s.to_string())
            } else if let Some(v) = a.get("value") {
                Some(if v.is_null() { "null".to_string() } else { v.to_string() })
            } else if let Some(d) = a.get("description").and_then(Value::as_str) {
                Some(d.to_string())
            } else if a["type"].as_str() == Some("undefined") {
                Some("undefined".to_string())
            } else if a["subtype"].as_str() == Some("null") {
                Some("null".to_string())
            } else {
                None
            }
        })
        .collect();
    parts.join(" ")
}

fn record_console(d: &mut PageData, p: &Value, prefix: &str) {
    let kind = p["type"].as_str().unwrap_or("");
    let (label, is_err) = match kind {
        "error" | "assert" => ("console.error", true),
        "warning" => ("console.warn", false),
        _ => return,
    };
    let mut text = format_console_args(p["args"].as_array().map(Vec::as_slice).unwrap_or(&[]));
    if text.is_empty() && kind == "assert" {
        text = "assertion failed".into();
    }
    if text.is_empty() {
        return;
    }
    d.push_error(label, format!("{prefix}{text}"), is_err);
}

fn record_exception(d: &mut PageData, p: &Value, prefix: &str) {
    let ed = &p["exceptionDetails"];
    let msg = ed["exception"]["description"]
        .as_str()
        .or_else(|| ed["text"].as_str())
        .unwrap_or("uncaught exception")
        .lines()
        .next()
        .unwrap_or("uncaught exception")
        .to_string();
    let loc = ed["url"].as_str().filter(|u| !u.is_empty()).map(|u| {
        let line = ed["lineNumber"].as_u64().and_then(|l| l.checked_add(1)).unwrap_or(0);
        format!(" ({}:{line})", crate::model::clip(strip_query(u), 60))
    });
    d.push_error("exception", format!("{prefix}{msg}{}", loc.unwrap_or_default()), true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_tab_ends_only_its_own_calls() {
        let mut calls = Calls::default();
        let (a1, r1) = mpsc::channel();
        let (a2, r2) = mpsc::channel();
        let (b, rb) = mpsc::channel();
        assert!(calls.try_add(1, Some("A"), a1));
        assert!(calls.try_add(2, Some("A"), a2));
        assert!(calls.try_add(3, Some("B"), b));
        calls.fail_session("A", TAB_CLOSED);
        assert_eq!(r1.try_recv().unwrap(), Err(TAB_CLOSED.to_string()));
        assert_eq!(r2.try_recv().unwrap(), Err(TAB_CLOSED.to_string()));
        assert!(rb.try_recv().is_err(), "the other tab's call still waits");
        assert!(calls.take(3).is_some());

        calls.fail_all("closed");
        let (late, _) = mpsc::channel();
        assert!(!calls.try_add(4, None, late), "dead Calls must reject new waiters atomically");
    }

    fn test_cdp() -> (Cdp, TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let peer = l.accept().unwrap().0;
        let ws = WebSocket::from_raw_socket(s, Role::Client, None);
        let cdp = Cdp {
            transport: Transport::Ws(Box::new(Mutex::new(ws))),
            next: AtomicU64::new(1),
            pending: Mutex::new(Calls::default()),
            pages: Mutex::new(HashMap::new()),
            child_to_parent: Mutex::new(HashMap::new()),
            detached: Mutex::new(HashMap::new()),
            downloads: Mutex::new(VecDeque::new()),
            download_seq: AtomicU64::new(0),
            download_dir: Mutex::new(None),
        };
        (cdp, peer)
    }

    #[test]
    fn terminal_download_progress_without_a_begin_event_is_reported_once() {
        let (cdp, _peer) = test_cdp();
        let done = json!({"guid": "a", "state": "completed", "filePath": "файл.txt", "receivedBytes": 12});
        cdp.record_download_progress(&done);
        let (cursor, lines) = cdp.downloads_since(0);
        assert_eq!(lines, ["файл.txt -> файл.txt (12B)"]);
        cdp.record_download_begin(&json!({"guid": "a", "suggestedFilename": "файл.txt"}));
        cdp.record_download_progress(&done);
        assert_eq!(cdp.downloads_since(cursor), (cursor, vec![]));

        let canceled = json!({"guid": "b", "state": "canceled"});
        cdp.record_download_progress(&canceled);
        cdp.record_download_progress(&canceled);
        let (next, lines) = cdp.downloads_since(cursor);
        assert_eq!(next, cursor + 1);
        assert_eq!(lines, ["b (canceled)"]);
    }

    #[test]
    fn expired_and_aborted_cdp_calls_remove_their_waiters() {
        let (cdp, _peer) = test_cdp();
        let call = |timeout, abort| cdp.call_unless(None, "Test.wait", json!({}), timeout, || abort);
        assert_eq!(call(Duration::ZERO, false).unwrap_err(), "Test.wait: no answer in 0ms");
        assert_eq!(call(Duration::MAX, true).unwrap(), None);
        assert!(cdp.pending.lock().unwrap().waiting.is_empty());
    }

    #[test]
    fn replies_move_body_storage_and_preserve_missing_results_and_errors() {
        let (cdp, _peer) = test_cdp();
        let reply = |msg: Value| {
            let (tx, rx) = mpsc::channel();
            assert!(cdp.pending.lock().unwrap().try_add(1, None, tx));
            cdp.handle_message(msg);
            rx.try_recv().unwrap()
        };
        let msg = json!({"id": 1, "result": {"body": "я".repeat(65536)}});
        let ptr = msg["result"]["body"].as_str().unwrap().as_ptr();
        let result = reply(msg).unwrap();
        assert_eq!(result["body"].as_str().unwrap().as_ptr(), ptr);
        assert_eq!(reply(json!({"id": 1})), Ok(Value::Null));
        assert_eq!(reply(json!({"id": 1, "error": {"message": "closed"}})), Err("closed".into()));
    }

    #[test]
    fn closing_a_page_ends_its_iframe_calls_without_waiting_for_child_detach() {
        let (cdp, _peer) = test_cdp();
        let wait = |id, parent: &str, child: &str| {
            cdp.add_page(parent, parent);
            cdp.on_event(&json!({
                "sessionId": parent, "method": "Target.attachedToTarget",
                "params": {"sessionId": child, "targetInfo": {"type": "iframe", "targetId": child}}
            }));
            let (tx, rx) = mpsc::channel();
            assert!(cdp.pending.lock().unwrap().try_add(id, Some(child), tx));
            rx
        };
        let a = wait(1, "A", "frame-a");
        let b = wait(2, "B", "frame-b");
        cdp.forget_session("A");
        assert_eq!(a.try_recv().unwrap(), Err(TAB_CLOSED.into()));
        assert!(cdp.child_to_parent.lock().unwrap().contains_key("frame-b"));
        cdp.handle_message(json!({"id": 2, "result": true}));
        assert_eq!(b.try_recv().unwrap(), Ok(json!(true)));
    }

    #[test]
    fn swapping_iframe_sessions_retires_only_the_old_frame() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("page", "1");
        let attach = |child: &str| cdp.on_event(&json!({
            "sessionId": "page", "method": "Target.attachedToTarget",
            "params": {"sessionId": child, "targetInfo": {"type": "iframe", "targetId": "frame"}}
        }));
        let chooser = |sid: &str| cdp.on_event(&json!({
            "sessionId": sid, "method": "Page.fileChooserOpened",
            "params": {"backendNodeId": 20, "frameId": "frame"}
        }));
        let (page_tx, page_rx) = mpsc::channel();
        assert!(cdp.pending.lock().unwrap().try_add(1, Some("page"), page_tx));
        chooser("page");
        attach("old");
        assert!(ps.data.lock().unwrap().file_chooser.is_none());
        let (tx, rx) = mpsc::channel();
        assert!(cdp.pending.lock().unwrap().try_add(2, Some("old"), tx));
        chooser("old");
        attach("new");
        assert_eq!(rx.try_recv().unwrap(), Err(TAB_CLOSED.into()));
        assert!(ps.data.lock().unwrap().file_chooser.is_none());
        chooser("new");
        cdp.on_event(&json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "old"}}));
        cdp.handle_message(json!({"id": 1, "result": true}));
        assert_eq!(page_rx.try_recv().unwrap(), Ok(json!(true)));
        let d = ps.data.lock().unwrap();
        assert_eq!(d.subframes["frame"].session_id, "new");
        assert_eq!(d.file_chooser.as_ref().unwrap().session_id.as_deref(), Some("new"));
    }

    #[test]
    fn stale_frame_failures_do_not_defer_a_new_document() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("page", "7");
        let attach = |sid: &str| cdp.on_event(&json!({
            "sessionId": "page", "method": "Target.attachedToTarget",
            "params": {"sessionId": sid, "targetInfo": {"type": "iframe", "targetId": "frame"}}
        }));
        let epoch = || ps.data.lock().unwrap().subframes["frame"].context_epoch;
        let skip = || ps.data.lock().unwrap().subframes["frame"].skip_until;
        let until = Instant::now() + Duration::from_secs(3);
        attach("a");
        let first = epoch();
        cdp.on_event(&json!({
            "sessionId": "a", "method": "Page.frameNavigated", "params": {"frame": {"id": "frame"}}
        }));
        ps.defer_subframe("frame", first, until);
        assert_eq!(skip(), None);
        let second = epoch();
        attach("b");
        ps.defer_subframe("frame", second, until);
        assert_eq!(skip(), None);
        ps.defer_subframe("frame", epoch(), until);
        assert_eq!(skip(), Some(until));
    }

    #[test]
    fn oopif_navigation_ends_only_that_frames_observation_backoff() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("page", "7");
        let later = Instant::now() + Duration::from_secs(3);
        for id in ["a", "b"] {
            cdp.on_event(&json!({
                "sessionId": "page", "method": "Target.attachedToTarget",
                "params": {"sessionId": id, "targetInfo": {"type": "iframe", "targetId": id}}
            }));
            ps.data.lock().unwrap().subframes.get_mut(id).unwrap().skip_until = Some(later);
        }
        cdp.on_event(&json!({
            "sessionId": "a", "method": "Page.frameNavigated",
            "params": {"frame": {"id": "a", "url": "https://frame.test/ready"}}
        }));
        let d = ps.data.lock().unwrap();
        assert_eq!(d.subframes["a"].skip_until, None);
        assert_eq!(d.subframes["b"].skip_until, Some(later));
    }

    #[test]
    fn oopif_detach_navigate_and_main_navigate_clear_stale_state() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("tab:1:1", "1");
        cdp.on_event(&json!({
            "sessionId": "tab:1:1",
            "method": "Target.attachedToTarget",
            "params": {"sessionId": "child-1", "targetInfo": {"type": "iframe", "targetId": "frame-1", "url": "https://frame.test"}}
        }));
        cdp.on_event(&json!({
            "sessionId": "child-1",
            "method": "Page.fileChooserOpened",
            "params": {"backendNodeId": 77, "frameId": "frame-1", "mode": "selectSingle"}
        }));
        assert!(ps.data.lock().unwrap().file_chooser.is_some());
        // Navigating the OOPIF clears its pending file chooser.
        cdp.on_event(&json!({
            "sessionId": "child-1",
            "method": "Page.frameNavigated",
            "params": {"frame": {"id": "frame-1", "url": "https://frame.test/next"}}
        }));
        assert!(ps.data.lock().unwrap().file_chooser.is_none());

        // Re-open chooser and detach OOPIF -> chooser and subframe are cleared.
        cdp.on_event(&json!({
            "sessionId": "child-1",
            "method": "Page.fileChooserOpened",
            "params": {"backendNodeId": 78, "frameId": "frame-1", "mode": "selectSingle"}
        }));
        cdp.on_event(&json!({
            "method": "Target.detachedFromTarget",
            "params": {"sessionId": "child-1"}
        }));
        assert!(ps.data.lock().unwrap().file_chooser.is_none());
        assert!(ps.data.lock().unwrap().subframes.is_empty());

        // Stale inflight entry (>180s) is pruned on new XHR; main-frame navigation clears all inflight.
        if let Some(old_ts) = Instant::now().checked_sub(Duration::from_secs(200)) {
            ps.data.lock().unwrap().inflight.insert("old".into(), old_ts);
        }
        cdp.on_event(&json!({
            "sessionId": "tab:1:1",
            "method": "Network.requestWillBeSent",
            "params": {"requestId": "fresh", "type": "Fetch", "request": {"method": "GET", "url": "https://a.test/api"}}
        }));
        {
            let d = ps.data.lock().unwrap();
            assert!(!d.inflight.contains_key("old"));
            assert!(d.inflight.contains_key("fresh"));
        }
        cdp.on_event(&json!({
            "sessionId": "tab:1:1",
            "method": "Page.frameNavigated",
            "params": {"frame": {"id": "main-1", "url": "https://a.test/new"}}
        }));
        assert!(ps.data.lock().unwrap().inflight.is_empty());

        // forget_session removes page and child mappings immediately.
        cdp.on_event(&json!({
            "sessionId": "tab:1:1",
            "method": "Target.attachedToTarget",
            "params": {"sessionId": "child-2", "targetInfo": {"type": "iframe", "targetId": "frame-2", "url": "https://b.test"}}
        }));
        cdp.forget_session("tab:1:1");
        assert!(cdp.page("tab:1:1").is_none());
        assert!(cdp.child_to_parent.lock().unwrap().is_empty());
        assert!(ps.data.lock().unwrap().closed);
    }

    #[test]
    fn overflowing_exception_line_uses_unknown_location_and_keeps_processing_events() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("page", "1");
        for line in [u64::MAX, 0] {
            cdp.handle_message(json!({
                "sessionId": "page", "method": "Runtime.exceptionThrown",
                "params": {"exceptionDetails": {"url": "https://a.test/app.js", "lineNumber": line}}
            }));
        }
        let (_, errors) = ps.data.lock().unwrap().errors_since(0);
        assert!(errors[0].contains("app.js:0)"));
        assert!(errors[1].contains("app.js:1)"));
    }

    #[test]
    fn websocket_capture_only_retains_incoming_text_frames() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("page", "1");
        let event = |name, params| cdp.on_event(&json!({"sessionId":"page","method":name,"params":params}));
        event("Network.webSocketCreated", json!({"requestId":"r","url":"wss://chat.test/ws"}));
        for (opcode, text) in [(1, r#"{"id":"🚀"}"#), (2, "binary"), (1, r#"{"id":"2"}"#)] {
            event("Network.webSocketFrameReceived", json!({"requestId":"r","response":{"opcode":opcode,"payloadData":text}}));
        }
        let d = ps.data.lock().unwrap();
        let e = &d.net[0];
        let show = |tab| super::super::bodies::display(e, &e.body_chunks, "json:id", Some(tab), &crate::config::Config::default());
        assert_eq!(show("chat.test").unwrap(), "#1 wss://chat.test/ws\n[\"🚀\",\"2\"]");
        assert!(show("other.test").is_err());
    }

    #[test]
    fn oversized_sse_fields_stay_within_the_capture_budget_on_utf8_boundaries() {
        let (cdp, _peer) = test_cdp();
        let ps = cdp.add_page("page", "1");
        let long = "я🚀".repeat(20_000);
        for (name, data) in [("message", long.as_str()), (long.as_str(), "ok")] {
            let mut d = ps.data.lock().unwrap();
            d.net.clear();
            d.net.push_back(NetEntry { request_id: "r".into(), ..Default::default() });
            drop(d);
            for (event, text) in [("update", "привет"), (name, data), ("message", "ignored")] {
                cdp.on_event(&json!({"sessionId": "page", "method": "Network.eventSourceMessageReceived",
                    "params": {"requestId": "r", "eventName": event, "data": text}}));
            }
            let d = ps.data.lock().unwrap();
            let body = &d.net[0].body_chunks;
            assert!(body.starts_with("event: update\ndata: привет\n\n"));
            assert!((65_533..=65_536).contains(&body.len()), "captured {} bytes", body.len());
            assert!(body.ends_with("\n\n"));
        }
    }

    #[test]
    fn page_errors_advance_cursor_and_separate_warnings_from_errors() {
        let mut d = PageData::default();
        record_console(&mut d, &json!({"type": "warning", "args": [{"value": "deprecated api"}]}), "");
        record_console(&mut d, &json!({"type": "error", "args": [{"value": "boom"}, {"value": 42}, {"type": "undefined"}, {"value": null}]}), "");
        record_console(&mut d, &json!({"type": "assert", "args": []}), "[iframe] ");
        record_exception(&mut d, &json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is null\n at app.js:1"}, "url": "http://localhost/app.js?token=secret", "lineNumber": 9}}), "");
        let (c1, errs) = d.errors_since(0);
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs[0].contains("[console.error] boom 42 undefined null"), "{errs:?}");
        assert!(errs[1].contains("[console.error] [iframe] assertion failed"), "{errs:?}");
        assert!(errs[2].contains("[exception] TypeError: x is null") && errs[2].contains(":10)") && !errs[2].contains("token=secret"), "{errs:?}");
        let (c2, errs2) = d.errors_since(c1);
        assert_eq!(c1, c2);
        assert!(errs2.is_empty(), "cursor moved past reported errors");
        // Another session with cursor 0 still sees the same errors independently.
        assert_eq!(d.errors_since(0).1.len(), 3);
        let full = d.format_console();
        assert!(full.contains("[console.warn] deprecated api") && full.contains("[console.error] boom 42"));
        assert!(is_noisy_favicon("http://127.0.0.1:8080/favicon.ico?v=2"));
        assert!(!is_noisy_favicon("http://127.0.0.1:8080/api/orders"));
        assert_eq!(strip_query("https://a.test/api?key=secret#frag"), "https://a.test/api");
    }

    #[test]
    fn archived_page_preserves_net_and_console_across_detach() {
        let mut d = PageData { net_seq: 2, ..PageData::default() };
        d.net.push_back(NetEntry { n: 1, method: "GET".into(), url: "https://a.test/api".into(), status: 200, ..NetEntry::default() });
        d.push_error("console.error", "boom".into(), true);
        d.fetch_blocks.push(BlockRule { url_pattern: Some("*ads*".into()), resource_type: None });
        d.metrics = Some(json!({"width": 500}));
        let arch = d.archive();
        assert_eq!(arch.errors_since(0).1.len(), 1);
        assert!(arch.format_console().contains("boom"));
        let mut fresh = PageData::default();
        fresh.restore(arch);
        assert_eq!(fresh.net.len(), 1);
        assert_eq!(fresh.net_seq, 2);
        assert_eq!(fresh.errors.len(), 1);
        assert_eq!(fresh.err_seq, 1);
        assert_eq!((fresh.fetch_blocks, fresh.metrics), (d.fetch_blocks, d.metrics));
    }

    #[test]
    fn fetch_interception_rules_match_globs_resource_types_and_mock_priority() {
        assert!(url_matches("*/api/users*", "https://app.test/v1/api/users?page=2"));
        assert!(url_matches("/api/mockable", "http://127.0.0.1:9999/api/mockable"));
        assert!(!url_matches("*.png", "https://app.test/app.js"));
        for (raw, want) in [("img", "Image"), ("fonts", "Font"), (" XHR ", "XHR"), ("cspviolationreport", "CSPViolationReport"), ("manifest", "Manifest")] {
            assert_eq!(resource_type(raw), Ok(want));
        }
        assert!(resource_type("ws").unwrap_err().contains("WebSocket"));
        assert!(resource_type("pictures").unwrap_err().contains("'pictures'; use a URL pattern or one of: document, stylesheet, image"));

        let mut d = PageData::default();
        d.fetch_blocks.push(BlockRule { url_pattern: None, resource_type: Some("Image".into()) });
        d.fetch_blocks.push(BlockRule { url_pattern: Some("*analytics*".into()), resource_type: None });
        d.fetch_mocks.push(MockRule {
            url_pattern: "*/api/mockable*".into(),
            method: Some("GET".into()),
            status: 201,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body_b64: "e30=".into(),
            body_len: 2,
        });
        assert!(matches!(decide_fetch_action(&mut d, "http://127.0.0.1/a.png", "GET", "Image"), FetchAction::Fail));
        assert!(matches!(decide_fetch_action(&mut d, "https://cdn.test/analytics.js", "GET", "Script"), FetchAction::Fail));
        assert!(matches!(decide_fetch_action(&mut d, "http://127.0.0.1/api/mockable", "GET", "Fetch"), FetchAction::Fulfill(m) if m.status == 201));
        assert!(matches!(decide_fetch_action(&mut d, "http://127.0.0.1/api/mockable", "POST", "Fetch"), FetchAction::Continue));
        assert!(matches!(decide_fetch_action(&mut d, "http://127.0.0.1/app.js", "GET", "Script"), FetchAction::Continue));
        assert_eq!(d.fetch_blocked_count, 2);
        assert_eq!(d.fetch_mocked_count, 1);
    }
}
