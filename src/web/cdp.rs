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
    /// Captured SSE (`Network.eventSourceMessageReceived`) chunks, capped at 64 KiB.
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
    pub initialized: bool,
    /// True for same-site cross-origin iframes sharing the parent page's CDP session (no OOPIF target).
    pub in_process: bool,
}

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
    /// Whether `Runtime.enable` has been sent on this session (lazy in stealth/user mode).
    pub runtime_enabled: bool,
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
}

pub struct PageState {
    pub data: Mutex<PageData>,
    pub cv: Condvar,
}

impl PageState {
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
            g = self.cv.wait_timeout(g, deadline - now).unwrap().0;
        }
    }
}

/// What a call on a page gets when the tab goes away under it.
pub const TAB_CLOSED: &str = "the tab was closed";

type Reply = Sender<Result<Value, String>>;

/// Calls waiting for their answer, with the page session each one went to.
#[derive(Default)]
struct Calls {
    waiting: HashMap<u64, (Option<String>, Reply)>,
}

impl Calls {
    fn add(&mut self, id: u64, session: Option<&str>, tx: Reply) {
        self.waiting.insert(id, (session.map(str::to_string), tx));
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
        for (_, (_, tx)) in self.waiting.drain() {
            let _ = tx.send(Err(why.to_string()));
        }
    }
}

enum Transport {
    Ws(Box<Mutex<WebSocket<TcpStream>>>),
    Bridge(Arc<crate::web::bridge::BridgeLink>),
}

impl Transport {
    fn send(&self, msg: &Value) -> Result<(), String> {
        match self {
            Transport::Ws(w) => w
                .lock()
                .unwrap()
                .send(Message::text(msg.to_string()))
                .map_err(|e| format!("cdp send: {e}")),
            Transport::Bridge(link) => link.send_cdp_raw(msg),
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
    downloads: Mutex<VecDeque<DownloadEntry>>,
    download_seq: AtomicU64,
    download_dir: Mutex<Option<String>>,
    alive: Mutex<bool>,
}

pub const NET_KEEP: usize = 300;

impl Cdp {
    /// Connect to a DevTools browser endpoint; the handshake may take up to `handshake` (a user's
    /// Chrome holds it until they allow the connection).
    pub fn connect(port: u16, path: &str, handshake: Duration) -> Result<Arc<Cdp>, String> {
        let stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("devtools connect: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(handshake));
        let url = format!("ws://127.0.0.1:{port}{path}");
        let cfg = WebSocketConfig::default().max_message_size(Some(256 << 20)).max_frame_size(Some(256 << 20));
        let (reader, _) = tungstenite::client::client_with_config(url.as_str(), stream, Some(cfg))
            .map_err(|e| format!("devtools handshake: {e}"))?;
        let _ = reader.get_ref().set_read_timeout(None);
        let wstream = reader.get_ref().try_clone().map_err(|e| e.to_string())?;
        let writer = WebSocket::from_raw_socket(wstream, Role::Client, Some(cfg));
        let cdp = Arc::new(Cdp {
            transport: Transport::Ws(Box::new(Mutex::new(writer))),
            next: AtomicU64::new(1),
            pending: Mutex::new(Calls::default()),
            pages: Mutex::new(HashMap::new()),
            child_to_parent: Mutex::new(HashMap::new()),
            downloads: Mutex::new(VecDeque::new()),
            download_seq: AtomicU64::new(0),
            download_dir: Mutex::new(None),
            alive: Mutex::new(true),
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
            downloads: Mutex::new(VecDeque::new()),
            download_seq: AtomicU64::new(0),
            download_dir: Mutex::new(None),
            alive: Mutex::new(true),
        });
        let c = cdp.clone();
        std::thread::Builder::new()
            .name("cdp-bridge-reader".into())
            .spawn(move || c.read_bridge_loop(rx))
            .map_err(|e| e.to_string())?;
        Ok(cdp)
    }

    pub fn alive(&self) -> bool {
        *self.alive.lock().unwrap()
    }

    fn handle_message(&self, v: &Value) {
        if let Some(id) = v.get("id").and_then(Value::as_u64) {
            if let Some(tx) = self.pending.lock().unwrap().take(id) {
                let r = match v.get("error") {
                    Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("cdp error").to_string()),
                    None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = tx.send(r);
            }
            return;
        }
        self.on_event(v);
    }

    fn on_disconnect(&self) {
        *self.alive.lock().unwrap() = false;
        self.pending.lock().unwrap().fail_all("browser connection closed");
        for p in self.pages.lock().unwrap().values() {
            p.data.lock().unwrap().closed = true;
            p.cv.notify_all();
        }
        crate::log!("cdp: connection closed");
    }

    fn read_loop(self: Arc<Self>, mut ws: WebSocket<TcpStream>) {
        loop {
            let msg = match ws.read() {
                Ok(Message::Text(t)) => t,
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(msg.as_str()) else { continue };
            self.handle_message(&v);
        }
        self.on_disconnect();
    }

    fn read_bridge_loop(self: Arc<Self>, rx: mpsc::Receiver<Value>) {
        while let Ok(v) = rx.recv() {
            self.handle_message(&v);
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
                self.pending.lock().unwrap().fail_session(s, TAB_CLOSED);
                if let Some((parent_sid, frame_id)) = self.child_to_parent.lock().unwrap().remove(s) {
                    if let Some(ps) = self.pages.lock().unwrap().get(&parent_sid).cloned() {
                        let mut d = ps.data.lock().unwrap();
                        if d.subframes.get(&frame_id).is_some_and(|sf| sf.session_id == s) {
                            d.subframes.remove(&frame_id);
                        }
                        drop(d);
                        ps.cv.notify_all();
                    }
                    return;
                }
                self.child_to_parent.lock().unwrap().retain(|_, (parent, _)| parent != s);
                if let Some(ps) = self.pages.lock().unwrap().remove(s) {
                    ps.data.lock().unwrap().closed = true;
                    ps.cv.notify_all();
                }
            }
            return;
        }
        let Some(sid) = v.get("sessionId").and_then(Value::as_str) else { return };
        if let Some((parent_sid, frame_id)) = self.child_to_parent.lock().unwrap().get(sid).cloned() {
            let Some(ps) = self.pages.lock().unwrap().get(&parent_sid).cloned() else { return };
            let mut d = ps.data.lock().unwrap();
            match method {
                "Runtime.executionContextDestroyed" => {
                    if let Some(sf) = d.subframes.get_mut(&frame_id)
                        && sf.session_id == sid
                        && sf.context == p["executionContextId"].as_i64()
                    {
                        sf.context = None;
                    }
                }
                "Runtime.executionContextsCleared" => {
                    if let Some(sf) = d.subframes.get_mut(&frame_id)
                        && sf.session_id == sid
                    {
                        sf.context = None;
                    }
                }
                "Page.frameNavigated" => {
                    let f = &p["frame"];
                    if f["id"].as_str() == Some(frame_id.as_str())
                        && let Some(sf) = d.subframes.get_mut(&frame_id)
                        && sf.session_id == sid
                    {
                        sf.url = f["url"].as_str().unwrap_or("").to_string();
                        sf.context = None;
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
                            initialized: false,
                            in_process: false,
                        },
                    );
                    let mut c2p = self.child_to_parent.lock().unwrap();
                    if let Some(old) = replaced
                        && old.session_id != child_sid
                    {
                        c2p.remove(&old.session_id);
                    }
                    c2p.insert(child_sid.to_string(), (sid.to_string(), frame_id.to_string()));
                }
            }
            "Page.frameNavigated" => {
                let f = &p["frame"];
                if f.get("parentId").is_none() {
                    d.main_frame = f["id"].as_str().unwrap_or("").to_string();
                    d.url = f["url"].as_str().unwrap_or("").to_string();
                    // Invalidate isolated-world context even when Runtime.enable is omitted (stealth mode).
                    d.context = None;
                    d.contexts_epoch += 1;
                    d.file_chooser = None;
                    d.subframes.retain(|_, sf| !sf.in_process);
                } else if let Some(fid) = f["id"].as_str()
                    && let Some(sf) = d.subframes.get_mut(fid)
                    && sf.in_process
                {
                    sf.url = f["url"].as_str().unwrap_or("").to_string();
                    sf.context = None;
                }
            }
            "Page.frameDetached" => {
                if let Some(fid) = p["frameId"].as_str()
                    && d.subframes.get(fid).is_some_and(|sf| sf.in_process)
                {
                    d.subframes.remove(fid);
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
            }
            "Page.loadEventFired" => {
                d.loads += 1;
                d.loading = false;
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
                        sf.context = None;
                    }
                }
            }
            "Runtime.executionContextsCleared" => {
                d.context = None;
                d.contexts_epoch += 1;
                for sf in d.subframes.values_mut() {
                    if sf.in_process {
                        sf.context = None;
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
                let mut err_info: Option<(String, String)> = None;
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.status = status;
                    e.mime = mime;
                    if status >= 400 && !is_noisy_favicon(&e.url) {
                        err_info = Some((e.method.clone(), e.url.clone()));
                    }
                }
                if let Some((method, url)) = err_info {
                    d.push_error(format!("http {status}"), format!("{method} {}", crate::model::clip(strip_query(&url), 120)), true);
                }
            }
            "Network.dataReceived" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("");
                let len = p["dataLength"].as_u64().or_else(|| p["encodedDataLength"].as_u64()).unwrap_or(0);
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.size = e.size.saturating_add(len);
                }
            }
            "Network.eventSourceMessageReceived" => {
                d.last_net_activity = Some(Instant::now());
                let rid = p["requestId"].as_str().unwrap_or("");
                let ev_name = p["eventName"].as_str().unwrap_or("");
                let data = p["data"].as_str().unwrap_or("");
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid)
                    && e.body_chunks.len() < 65_536
                {
                    if !ev_name.is_empty() && ev_name != "message" {
                        e.body_chunks.push_str("event: ");
                        e.body_chunks.push_str(ev_name);
                        e.body_chunks.push('\n');
                    }
                    e.body_chunks.push_str("data: ");
                    e.body_chunks.push_str(data);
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
                let mut failed_url = None;
                if let Some(e) = d.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.done = true;
                    e.failed = Some(err_text.clone());
                    if !canceled && !is_noisy_favicon(&e.url) {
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
        self.transport.send(&msg)
    }

    pub fn call(&self, session: Option<&str>, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        if !self.alive() {
            return Err("browser connection closed".into());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().add(id, session, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        if let Err(e) = self.transport.send(&msg) {
            self.pending.lock().unwrap().take(id);
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok(r) => r.map_err(|e| format!("{method}: {e}")),
            Err(_) => {
                self.pending.lock().unwrap().take(id);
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
        if !self.alive() {
            return Err("browser connection closed".into());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().add(id, session, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = Value::from(s);
        }
        if let Err(e) = self.transport.send(&msg) {
            self.pending.lock().unwrap().take(id);
            return Err(e);
        }
        let deadline = Instant::now() + timeout;
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(r) => return r.map(Some).map_err(|e| format!("{method}: {e}")),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("browser connection closed".into()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if abort() {
                        self.pending.lock().unwrap().take(id);
                        return Ok(None);
                    }
                    if Instant::now() >= deadline {
                        self.pending.lock().unwrap().take(id);
                        return Err(format!("{method}: no answer in {}ms", timeout.as_millis()));
                    }
                }
            }
        }
    }

    pub fn page(&self, session: &str) -> Option<Arc<PageState>> {
        self.pages.lock().unwrap().get(session).cloned()
    }

    pub fn add_page(&self, session: &str, target_id: &str) -> Arc<PageState> {
        let ps = Arc::new(PageState {
            data: Mutex::new(PageData { target_id: target_id.to_string(), ..PageData::default() }),
            cv: Condvar::new(),
        });
        self.pages.lock().unwrap().insert(session.to_string(), ps.clone());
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
                    path: fp.clone(),
                    state: state.clone(),
                    received,
                    total,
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
        let line = ed["lineNumber"].as_u64().map(|l| l + 1).unwrap_or(0);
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
        calls.add(1, Some("A"), a1);
        calls.add(2, Some("A"), a2);
        calls.add(3, Some("B"), b);
        calls.fail_session("A", TAB_CLOSED);
        assert_eq!(r1.try_recv().unwrap(), Err(TAB_CLOSED.to_string()));
        assert_eq!(r2.try_recv().unwrap(), Err(TAB_CLOSED.to_string()));
        assert!(rb.try_recv().is_err(), "the other tab's call still waits");
        assert!(calls.take(3).is_some());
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
}
