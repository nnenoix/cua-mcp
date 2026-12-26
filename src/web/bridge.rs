//! Silent MV3 Chrome/Edge bridge over Chrome Native Messaging (no `chrome.debugger`, no yellow
//! debugging infobar, no Allow prompt).
//!
//! Architecture:
//!   Chrome MV3 extension (`extension/`)
//!     <-- 4-byte LE length-prefixed JSON on stdin/stdout -->
//!   `cua-mcp.exe` in native-host mode (launched by Chrome when it passes `chrome-extension://...`)
//!     <-- newline-delimited JSON on `\\.\pipe\<instance>-bridge` (UserOnly DACL, same exe) -->
//!   `cua-mcp` master (`BridgeDriver` serving `Kind::User` targets `uN`)

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, SessionCookie, SessionSnapshot, TargetInfo};
use crate::master::Instance;
use crate::model::RawSnapshot;
use crate::security::UserOnly;
use crate::steps::{Button, Mods};
use crate::transport::pipe::{self, Pipe};

pub const NATIVE_HOST_NAME: &str = "com.cua_mcp.bridge";
/// Deterministic Chrome extension ID derived from the RSA public key embedded in `extension/manifest.json`.
pub const EXTENSION_ID: &str = "ekoeaagpafmimjjofkiolidmomcekiaj";
/// Version shipped in `extension/manifest.json` and `extension/background.js`.
pub const EXTENSION_VERSION: &str = "0.4.1";

fn master_id() -> &'static str {
    static MASTER_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MASTER_ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("{}-{nanos}", std::process::id())
    })
}

const EXT_MANIFEST: &str = include_str!("../../extension/manifest.json");
const EXT_BACKGROUND: &str = include_str!("../../extension/background.js");
const EXT_AGENT: &str = include_str!("agent.js");

const MAX_NATIVE_FRAME: usize = 32 << 20;
/// Chrome closes the native port, losing every tab session, on a larger message to the extension.
const MAX_TO_EXTENSION: usize = 1 << 20;
const T_CALL: Duration = Duration::from_secs(20);
/// How long a call waits for a profile that has just dropped its link.
const RECONNECT_GRACE: Duration = Duration::from_secs(3);
/// How long tabs of a dropped profile stay registered: a dead worker comes back on its 30 s alarm.
const PROFILE_LINGER: Duration = Duration::from_secs(60);

// ---------------- Native Messaging framing ----------------

pub fn read_native_frame(r: &mut impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    // Only EOF between frames is clean. A partially read length must not look like shutdown.
    loop {
        match r.read(&mut len_buf) {
            Ok(0) => return Ok(None),
            Ok(n) => {
                r.read_exact(&mut len_buf[n..])?;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_NATIVE_FRAME {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("native message length {len} out of range")));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

pub fn write_native_frame(w: &mut impl Write, payload: &[u8]) -> std::io::Result<()> {
    if payload.len() > MAX_NATIVE_FRAME {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "native message too large"));
    }
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

// ---------------- master side ----------------

struct PendingState {
    hello_seen: bool,
    calls: HashMap<u64, Sender<Result<Value, String>>>,
}

pub struct BridgeLink {
    pipe: Arc<Pipe>,
    write: Mutex<()>,
    // Registry reads must never take a link's pending-call lock.
    alive: AtomicBool,
    pending: Mutex<PendingState>,
    hello_cv: Condvar,
    cdp_sink: Mutex<Option<Sender<Value>>>,
    cdp_capable: AtomicBool,
    next: AtomicU64,
    /// Stable id of the browser profile (`pN`, `bN:tab`), set by the registry; 0 before that.
    link_id: AtomicU32,
    /// Identifies this very connection.
    conn_seq: u64,
    pub browser_pid: u32,
    profile_dir: String,
    profile_name: String,
    ambiguous_profile: AtomicBool,
    profile_key: std::sync::OnceLock<String>,
    pub pid: u32,
    pub browser: Mutex<String>,
    pub extension_version: Mutex<String>,
}

impl BridgeLink {
    fn new(pipe: Arc<Pipe>, pid: u32, browser: String) -> BridgeLink {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        BridgeLink {
            link_id: AtomicU32::new(0),
            conn_seq: NEXT.fetch_add(1, Ordering::Relaxed),
            browser_pid: 0,
            profile_dir: "Default".into(),
            profile_name: "Default".into(),
            ambiguous_profile: AtomicBool::new(false),
            profile_key: std::sync::OnceLock::new(),
            pipe,
            write: Mutex::new(()),
            alive: AtomicBool::new(true),
            pending: Mutex::new(PendingState { hello_seen: false, calls: HashMap::new() }),
            hello_cv: Condvar::new(),
            cdp_sink: Mutex::new(None),
            cdp_capable: AtomicBool::new(false),
            next: AtomicU64::new(1),
            pid,
            browser: Mutex::new(browser),
            extension_version: Mutex::new(String::new()),
        }
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn link_id(&self) -> u32 {
        self.link_id.load(Ordering::Acquire)
    }

    pub fn profile(&self) -> Option<(&str, &str)> {
        (!self.ambiguous_profile.load(Ordering::Acquire)).then_some((&self.profile_dir, &self.profile_name))
    }

    pub fn supports_cdp(&self) -> bool {
        self.cdp_capable.load(Ordering::SeqCst)
    }

    fn mark_disconnected(&self) {
        let calls = {
            let mut p = self.pending.lock().unwrap();
            // Serialize the transition with call registration so no waiter can be missed.
            self.alive.store(false, Ordering::Release);
            std::mem::take(&mut p.calls)
        };
        self.cdp_sink.lock().unwrap().take();
        self.hello_cv.notify_all();
        for (_, tx) in calls {
            let _ = tx.send(Err("the browser bridge disconnected".into()));
        }
    }

    fn wait_hello(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut p = self.pending.lock().unwrap();
        while self.alive() && !p.hello_seen {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            p = self.hello_cv.wait_timeout(p, left).unwrap().0;
        }
        p.hello_seen && self.alive()
    }

    pub fn close(&self) {
        self.mark_disconnected();
        self.pipe.close_now();
    }

    fn send_line(&self, msg: &Value) -> Result<(), String> {
        let line = format!("{msg}\n");
        if line.len() > MAX_TO_EXTENSION {
            return Err(format!("message of {} KB is over Chrome's 1 MB limit for extensions", line.len() / 1024));
        }
        let sent = {
            let _g = self.write.lock().unwrap();
            self.pipe.write_all(line.as_bytes())
        };
        sent.map_err(|e| {
            self.close();
            format!("browser bridge write: {e}")
        })
    }

    /// Notify the extension which master process owns this link so a master restart can clean up
    /// orphaned agent tabs left by a previous master.
    fn send_master_hello(&self) {
        if self.alive() {
            let _ = self.send_line(&json!({"m": "master_hello", "masterId": master_id()}));
        }
    }

    /// Subscribe to CDP replies (`cdp_reply`) and pushed events (`cdp_event`) over this bridge link.
    pub fn attach_cdp(&self) -> Result<mpsc::Receiver<Value>, String> {
        let mut sink = self.cdp_sink.lock().unwrap();
        if !self.alive() {
            return Err("the browser bridge disconnected".into());
        }
        let (tx, rx) = mpsc::channel();
        *sink = Some(tx);
        Ok(rx)
    }

    /// Send one raw CDP request `{ id, method, params, sessionId? }` wrapped as `{"cdp": ...}`,
    /// with the time the caller is going to wait for the reply.
    pub fn send_cdp_raw(&self, msg: &Value, timeout: Option<Duration>) -> Result<(), String> {
        if !self.alive() {
            return Err("the browser bridge disconnected".into());
        }
        let mut wire = json!({"cdp": msg});
        if let Some(t) = timeout {
            wire["timeoutMs"] = Value::from(t.as_millis() as u64);
        }
        self.send_line(&wire)
    }

    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            let mut p = self.pending.lock().unwrap();
            if !self.alive() {
                return Err("the browser bridge disconnected".into());
            }
            p.calls.insert(id, tx);
        }
        if let Err(e) = self.send_line(&json!({"id": id, "m": method, "p": params})) {
            self.pending.lock().unwrap().calls.remove(&id);
            return Err(e);
        }
        match crate::workers::wait_reply(&rx, timeout, method == "call") {
            Ok(r) => r,
            Err(_) => {
                self.pending.lock().unwrap().calls.remove(&id);
                if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
                Err(format!("browser bridge timed out on {method}"))
            }
        }
    }

    fn read_replies(self: Arc<Self>) {
        let mut r = BufReader::with_capacity(1 << 16, &*self.pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    // A replaced link is only drained: an answer would keep its worker alive for nothing.
                    if !self.alive() { continue; }
                    let Ok(mut v) = serde_json::from_str::<Value>(&line) else { continue };
                    if v.get("hello").is_some() {
                        if let Some(b) = v["hello"]["browser"].as_str() {
                            *self.browser.lock().unwrap() = b.to_string();
                        }
                        if let Some(ver) = v["hello"]["version"].as_str() {
                            *self.extension_version.lock().unwrap() = ver.to_string();
                            if !ver.is_empty() && ver != EXTENSION_VERSION {
                                crate::log!(
                                    "bridge pid {} runs outdated extension v{ver} (expected v{EXTENSION_VERSION}); reload in chrome://extensions",
                                    self.pid
                                );
                            }
                        }
                        if v["hello"]["cdp"].as_bool() == Some(true) {
                            self.cdp_capable.store(true, Ordering::SeqCst);
                        }
                        if let Some(key) = v["hello"]["profileKey"].as_str().filter(|s| !s.is_empty()) {
                            let _ = self.profile_key.set(key.to_owned());
                        }
                        self.pending.lock().unwrap().hello_seen = true;
                        self.hello_cv.notify_all();
                        continue;
                    }
                    if let Some(ev) = v.get_mut("cdp_event") {
                        if let Some(tx) = self.cdp_sink.lock().unwrap().as_ref() {
                            let _ = tx.send(ev.take());
                        }
                        continue;
                    }
                    if let Some(rep) = v.get_mut("cdp_reply") {
                        if let Some(tx) = self.cdp_sink.lock().unwrap().as_ref() {
                            let _ = tx.send(rep.take());
                        }
                        continue;
                    }
                    if v["type"] == "ping" {
                        // A busy writer is traffic enough; the reader must not queue behind it.
                        if let Ok(_g) = self.write.try_lock() {
                            let _ = self.pipe.write_all(b"{\"type\":\"pong\"}\n");
                        }
                        continue;
                    }
                    let Some(id) = v["id"].as_u64() else { continue };
                    if let Some(tx) = self.pending.lock().unwrap().calls.remove(&id) {
                        let res = match v.get("err").and_then(Value::as_str) {
                            Some(e) => Err(e.to_string()),
                            None => Ok(v.get_mut("ok").map(Value::take).unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(res);
                    }
                }
            }
        }
        self.mark_disconnected();
        BRIDGE.on_disconnect(self.conn_seq);
        crate::log!("bridge pid {} disconnected", self.pid);
    }
}

/// A browser profile seen during this master's life. Its id outlives single connections.
struct Profile {
    id: u32,
    /// `hello.profileKey`; empty when the extension could not read its storage.
    key: String,
    browser_pid: u32,
    dir: String,
    ambiguous: bool,
    lost: Option<Instant>,
}

/// A browser whose worker is only restarting still owns its profile id.
fn running(pid: u32) -> bool {
    pid != 0 && pipe::process_path(pid).is_ok()
}

struct RegistryState {
    links: Vec<Arc<BridgeLink>>,
    profiles: Vec<Profile>,
    next_id: u32,
}

impl RegistryState {
    fn live(&self, id: u32) -> Option<&Arc<BridgeLink>> {
        self.links.iter().find(|l| l.link_id() == id && l.alive())
    }

    /// Drop dead links and note when their profiles went away.
    fn sweep(&mut self) {
        self.links.retain(|l| l.alive());
        for p in &mut self.profiles {
            if p.lost.is_none() && !self.links.iter().any(|l| l.link_id() == p.id) {
                p.lost = Some(Instant::now());
            }
        }
    }

    /// Index of the profile this link speaks for. A browser that shares its key with another live
    /// browser (a copied profile folder) is a profile of its own.
    fn profile_of(&mut self, link: &BridgeLink) -> usize {
        let key = link.profile_key.get().map_or("", String::as_str);
        let same = |p: &Profile| p.key == key && p.browser_pid == link.browser_pid;
        let found = if key.is_empty() {
            // The launch folder is shared by all profiles of a browser, so it never replaces a live link.
            self.profiles.iter().position(|p| {
                link.browser_pid != 0 && same(p) && p.dir.eq_ignore_ascii_case(&link.profile_dir) && self.live(p.id).is_none()
            })
        } else {
            self.profiles.iter().position(same)
                .or_else(|| self.profiles.iter().rposition(|p| p.key == key && self.live(p.id).is_none() && !running(p.browser_pid)))
        };
        found.unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            self.profiles.push(Profile {
                id, key: key.into(), browser_pid: link.browser_pid, dir: link.profile_dir.clone(), ambiguous: false, lost: None,
            });
            self.profiles.len() - 1
        })
    }
}

struct BridgeRegistry {
    state: Mutex<RegistryState>,
    arrived: Condvar,
}

impl BridgeRegistry {
    const fn new() -> Self {
        Self { state: Mutex::new(RegistryState { links: Vec::new(), profiles: Vec::new(), next_id: 1 }), arrived: Condvar::new() }
    }

    fn finish_greeting(&self, link: Arc<BridgeLink>, reader: std::io::Result<std::thread::JoinHandle<()>>) {
        if let Err(e) = reader {
            crate::log!("bridge pid {}: cannot start reply reader: {e}", link.pid);
            link.close();
            return;
        }
        if !link.wait_hello(Duration::from_secs(5)) {
            // The host reconnects and replays the hello, which carries the profile's identity.
            crate::log!("bridge pid {}: no hello; closing", link.pid);
            link.close();
            return;
        }
        link.send_master_hello();
        self.admit(link);
    }

    fn admit(&self, link: Arc<BridgeLink>) {
        let mut state = self.state.lock().unwrap();
        state.sweep();
        if !link.alive() { return; }
        state.profiles.retain(|p| !p.key.is_empty() || p.lost.is_none_or(|t| t.elapsed() < PROFILE_LINGER));
        let i = state.profile_of(&link);
        // The parent command line describes the browser launch, not each extension instance.
        // Once two keys collide, a disconnect cannot tell us which one owned that directory.
        let key = link.profile_key.get().filter(|_| link.browser_pid != 0);
        let twins: Vec<u32> = state.links.iter()
            .filter(|l| {
                l.browser_pid == link.browser_pid && l.profile_dir.eq_ignore_ascii_case(&link.profile_dir)
                    && key.zip(l.profile_key.get()).is_some_and(|(a, b)| a != b)
            })
            .map(|l| l.link_id())
            .collect();
        if state.profiles[i].browser_pid != link.browser_pid { state.profiles[i].ambiguous = false; }
        let id = state.profiles[i].id;
        for p in &mut state.profiles {
            if !twins.is_empty() && (p.id == id || twins.contains(&p.id)) { p.ambiguous = true; }
        }
        let p = &mut state.profiles[i];
        p.browser_pid = link.browser_pid;
        p.dir.clone_from(&link.profile_dir);
        p.lost = None;
        link.link_id.store(id, Ordering::Release);
        let old = state.links.iter().position(|l| l.link_id() == id).map(|at| state.links.remove(at));
        state.links.push(link);
        for l in &state.links {
            let ambiguous = state.profiles.iter().any(|p| p.id == l.link_id() && p.ambiguous);
            l.ambiguous_profile.store(ambiguous, Ordering::Release);
        }
        drop(state);
        // Fail its callers now. Its pipe stays open: a host that is still running would only
        // reconnect and take the profile back.
        if let Some(old) = old { old.mark_disconnected(); }
        self.arrived.notify_all();
    }

    fn on_disconnect(&self, conn_seq: u64) {
        let mut state = self.state.lock().unwrap();
        state.links.retain(|l| l.conn_seq != conn_seq);
        state.sweep();
    }

    fn links(&self) -> Vec<Arc<BridgeLink>> {
        self.state.lock().unwrap().links.iter().filter(|l| l.alive()).cloned().collect()
    }

    /// The profile to use when none is chosen: the first one, also while its worker restarts, so that a
    /// call in between does not land in another profile's accounts.
    fn default_id(&self) -> Option<u32> {
        let mut state = self.state.lock().unwrap();
        state.sweep();
        let restarting = state.profiles.iter().filter(|p| p.lost.is_some_and(|t| t.elapsed() < RECONNECT_GRACE)).map(|p| p.id);
        restarting.chain(state.links.iter().map(|l| l.link_id())).min()
    }

    fn by_id(&self, id: u32) -> Option<Arc<BridgeLink>> {
        self.state.lock().unwrap().live(id).cloned()
    }

    /// The link of a known profile, waiting out a short reconnect; `None` at once for an unknown id.
    fn await_link(&self, id: u32) -> Option<Arc<BridgeLink>> {
        let mut state = self.state.lock().unwrap();
        loop {
            state.sweep();
            if let Some(l) = state.live(id) { return Some(l.clone()); }
            let lost = state.profiles.iter().find(|p| p.id == id)?.lost?;
            let left = RECONNECT_GRACE.checked_sub(lost.elapsed()).filter(|d| !d.is_zero())?;
            state = self.arrived.wait_timeout(state, left).unwrap().0;
        }
    }

    /// The profile dropped its link so recently that its tabs are presumed open.
    fn reconnecting(&self, id: u32) -> bool {
        let mut state = self.state.lock().unwrap();
        state.sweep();
        state.profiles.iter().any(|p| p.id == id && p.lost.is_some_and(|t| t.elapsed() < PROFILE_LINGER))
    }

    fn select(&self, query: &str) -> Option<Arc<BridgeLink>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() { return None; }
        if let Some(id) = q.strip_prefix('p').and_then(|n| n.parse::<u32>().ok()) {
            return self.by_id(id);
        }
        let mut matches = self.links().into_iter().filter(|l| {
            l.profile().is_some_and(|(dir, name)| dir.to_lowercase().contains(&q) || name.to_lowercase().contains(&q))
                || l.browser.lock().unwrap().to_lowercase().contains(&q)
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    fn wait_connected(&self, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap();
        let (state, _) = self.arrived.wait_timeout_while(state, timeout, |s| !s.links.iter().any(|l| l.alive())).unwrap();
        state.links.iter().any(|l| l.alive())
    }
}

static BRIDGE: BridgeRegistry = BridgeRegistry::new();

pub fn links() -> Vec<Arc<BridgeLink>> {
    BRIDGE.links()
}

pub fn current() -> Option<Arc<BridgeLink>> {
    links().into_iter().min_by_key(|l| l.link_id())
}

pub fn default_id() -> Option<u32> {
    BRIDGE.default_id()
}

pub fn link_by_id(id: u32) -> Option<Arc<BridgeLink>> {
    BRIDGE.by_id(id)
}

pub fn await_link(id: u32) -> Option<Arc<BridgeLink>> {
    BRIDGE.await_link(id)
}

pub fn reconnecting(id: u32) -> bool {
    BRIDGE.reconnecting(id)
}

/// Time left to wait for the profile that dropped its link last, if that was just now.
pub(super) fn reconnect_grace() -> Option<Duration> {
    let state = BRIDGE.state.lock().unwrap();
    let lost = state.profiles.iter().filter_map(|p| p.lost).max()?;
    RECONNECT_GRACE.checked_sub(lost.elapsed())
}

pub(super) fn is_known(id: u32) -> bool {
    BRIDGE.state.lock().unwrap().profiles.iter().any(|p| p.id == id)
}

pub fn select_link(query: &str) -> Option<Arc<BridgeLink>> {
    BRIDGE.select(query)
}

pub fn connected() -> bool {
    current().is_some()
}

pub fn wait_connected(timeout: Duration) -> bool {
    BRIDGE.wait_connected(timeout)
}

pub fn supports_cdp() -> bool {
    current().is_some_and(|l| l.supports_cdp())
}

pub fn status() -> Value {
    let links = links();
    let profiles = links.iter().map(|l| {
        let (dir, name) = l.profile().unwrap_or_default();
        json!({
            "id": format!("p{}", l.link_id()), "pid": l.pid, "browser_pid": l.browser_pid,
            "profile_dir": dir, "profile_name": name, "cdp": l.supports_cdp(),
        })
    }).collect::<Vec<_>>();
    match links.first() {
        Some(l) => {
            let ver = l.extension_version.lock().unwrap().clone();
            let outdated = !ver.is_empty() && ver != EXTENSION_VERSION;
            json!({
                "connected": true, "profiles": profiles,
                "cdp": l.supports_cdp(),
                "pid": l.pid,
                "browser": l.browser.lock().unwrap().clone(),
                "extension_version": ver,
                "expected_extension_version": EXTENSION_VERSION,
                "extension_outdated": outdated,
            })
        }
        None => json!({"connected": false, "profiles": [], "expected_extension_version": EXTENSION_VERSION}),
    }
}

/// Ask the currently connected MV3 extension to reload itself from disk (`chrome.runtime.reload()`).
pub fn reload_connected_extension() -> Result<bool, String> {
    let Some(link) = current() else {
        return Ok(false);
    };
    let _ = link.call("reload_extension", json!({}), Duration::from_secs(3))?;
    Ok(true)
}

/// Listen on `\\.\pipe\<instance>-bridge` for our native messaging host process.
pub fn start_listener(inst: Instance) {
    let _ = std::thread::Builder::new().name("bridge-pipe".into()).spawn(move || listen(&inst));
}

fn listen(inst: &Instance) {
    let Ok(sec) = UserOnly::new() else { return };
    let name = inst.bridge_pipe();
    let mut cur = match Pipe::server(&name, &sec, true) {
        Ok(p) => p,
        Err(e) => {
            crate::log!("bridge pipe {name}: {e}");
            return;
        }
    };
    loop {
        if let Err(e) = cur.accept() {
            crate::log!("bridge accept: {e}");
            cur.close_now();
            cur = loop {
                match Pipe::server(&name, &sec, false) {
                    Ok(p) => break p,
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            };
            continue;
        }
        let next = loop {
            match Pipe::server(&name, &sec, false) {
                Ok(p) => break p,
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let p = Arc::new(std::mem::replace(&mut cur, next));
        let _ = std::thread::Builder::new().name("bridge-greet".into()).spawn(move || greet(p));
    }
}

#[cfg(any(windows, test))]
fn profile_label(state: &Value, dir: &str) -> String {
    let entry = &state["profile"]["info_cache"][dir];
    let field = |key: &str| entry[key].as_str().filter(|s| !s.trim().is_empty());
    let name = field("name").or_else(|| field("gaia_name")).unwrap_or(dir);
    match field("user_name") {
        Some(mail) if mail != name => format!("{name} ({mail})"),
        _ => name.into(),
    }
}

fn greet(p: Arc<Pipe>) {
    let pid = p.client_pid().unwrap_or(0);
    let me = std::env::current_exe().map(|m| m.to_string_lossy().into_owned()).unwrap_or_default();
    match pipe::process_path(pid) {
        Ok(path) if crate::master::same_install_binary(&path, &me) => {}
        other => {
            crate::log!("bridge client pid {pid} refused ({other:?}): not this executable");
            return;
        }
    }
    let link = BridgeLink::new(p, pid, String::new());
    #[cfg(windows)]
    let mut link = link;
    #[cfg(windows)]
    if let Some((_, parent)) = crate::win::processes_with_parents().into_iter().find(|(child, _)| *child == pid) {
        link.browser_pid = parent;
        let exe = crate::win::process_path(parent);
        let name = Path::new(&exe).file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        let cmd = crate::win::command_line(parent).unwrap_or_default();
        link.profile_dir = super::chrome::switch(&cmd, "profile-directory").unwrap_or_else(|| "Default".into());
        let root = super::chrome::switch(&cmd, "user-data-dir").map(PathBuf::from)
            .or_else(|| super::chrome::default_dir(&name));
        link.profile_name = root.filter(|p| p.is_absolute() && !p.to_string_lossy().starts_with(['\\', '/']))
            .and_then(|p| std::fs::read(p.join("Local State")).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|state| profile_label(&state, &link.profile_dir))
            .unwrap_or_else(|| link.profile_dir.clone());
    }
    let link = Arc::new(link);
    crate::log!("browser bridge pid {pid} connected");
    let reader = link.clone();
    let started = std::thread::Builder::new().name("bridge-replies".into()).spawn(move || reader.read_replies());
    BRIDGE.finish_greeting(link, started);
}

// ---------------- Native Messaging host process ----------------

/// Run as Chrome's Native Messaging host: relay length-prefixed JSON on stdin/stdout to the
/// master's bridge pipe. Exits cleanly when Chrome closes stdin; reconnects quietly when the
/// master starts or restarts without forcing a master launch when Chrome opens alone.
pub fn run_native_host(inst: &Instance) -> i32 {
    crate::log::init("native-host");
    let (to_pipe_tx, to_pipe_rx) = mpsc::channel::<Vec<u8>>();
    let stdin_closed = Arc::new(AtomicBool::new(false));
    let stdin_done = stdin_closed.clone();

    std::thread::Builder::new()
        .name("nm-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            while let Ok(Some(frame)) = read_native_frame(&mut stdin) {
                if to_pipe_tx.send(frame).is_err() {
                    break;
                }
            }
            stdin_done.store(true, Ordering::SeqCst);
        })
        .expect("spawn nm-stdin");

    let pipe_name = inst.bridge_pipe();
    let mut last_hello: Option<Vec<u8>> = None;
    let mut backoff_ms: u64 = 500;

    while !stdin_closed.load(Ordering::SeqCst) {
        // Drain messages arriving while no master is up; keep the latest hello for reconnect.
        while let Ok(msg) = to_pipe_rx.try_recv() {
            if serde_json::from_slice::<Value>(&msg).ok().is_some_and(|v| v.get("hello").is_some()) {
                last_hello = Some(msg);
            }
        }
        let connected_at = Instant::now();
        let pipe = match Pipe::connect(&pipe_name, Duration::from_millis(500)) {
            Ok(p) => {
                if let Err(e) = crate::master::verify_server(&p) {
                    crate::log!("native-host: server verification failed: {e}");
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                Arc::new(p)
            }
            Err(_) => {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        crate::log!("native-host: attached to {pipe_name}");
        if let Some(hello) = &last_hello {
            let mut line = hello.clone();
            line.push(b'\n');
            let _ = pipe.write_all(&line);
        }
        let pipe_dead = Arc::new(AtomicBool::new(false));
        let p_read = pipe.clone();
        let dead_flag = pipe_dead.clone();
        let reader = std::thread::Builder::new()
            .name("nm-pipe-read".into())
            .spawn(move || {
                let mut r = BufReader::with_capacity(1 << 16, &*p_read);
                let mut line = String::new();
                let mut stdout = std::io::stdout().lock();
                loop {
                    line.clear();
                    match r.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() && write_native_frame(&mut stdout, trimmed.as_bytes()).is_err() {
                                break;
                            }
                        }
                    }
                }
                dead_flag.store(true, Ordering::SeqCst);
            })
            .expect("spawn nm-pipe-read");

        while !stdin_closed.load(Ordering::SeqCst) && !pipe_dead.load(Ordering::SeqCst) {
            match to_pipe_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(mut msg) => {
                    if serde_json::from_slice::<Value>(&msg).ok().is_some_and(|v| v.get("hello").is_some()) {
                        last_hello = Some(msg.clone());
                    }
                    msg.push(b'\n');
                    if pipe.write_all(&msg).is_err() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        pipe.close_now();
        drop(pipe);
        let _ = reader.join();
        if !stdin_closed.load(Ordering::SeqCst) {
            {
                let mut stdout = std::io::stdout().lock();
                let _ = write_native_frame(&mut stdout, br#"{"m":"master_disconnected"}"#);
            }
            // If our binary was hot-swapped on disk (Windows `current_exe()` reads the cached PEB
            // path, while `pipe::process_path` queries the live NTFS path via QueryFullProcessImageNameW),
            // exit cleanly so Chrome's MV3 extension immediately respawns the new binary.
            let live_path = pipe::process_path(std::process::id())
                .ok()
                .or_else(|| std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()));
            if let Some(n) = live_path
                .and_then(|p| Path::new(&p).file_name().map(|f| f.to_string_lossy().to_ascii_lowercase()))
                && n != "cua-mcp.exe"
                && n != "cua-mcp"
            {
                crate::log!("native-host: binary was hot-swapped ({n}); exiting so Chrome spawns the new build");
                break;
            }
            if connected_at.elapsed() > Duration::from_secs(10) {
                backoff_ms = 500;
            } else {
                backoff_ms = (backoff_ms * 2).min(5_000);
            }
            std::thread::sleep(Duration::from_millis(backoff_ms));
        }
    }
    0
}

// ---------------- Driver implementation ----------------

pub struct BridgeDriver {
    link: Option<Arc<BridgeLink>>,
}

impl BridgeDriver {
    pub fn global() -> BridgeDriver {
        BridgeDriver { link: None }
    }

    pub fn with_link(link: Arc<BridgeLink>) -> BridgeDriver {
        BridgeDriver { link: Some(link) }
    }

    fn link(&self) -> Result<Arc<BridgeLink>, String> {
        self.link
            .as_ref()
            .filter(|l| l.alive())
            .cloned()
            .or_else(|| if self.link.is_none() { current() } else { None })
            .ok_or_else(|| "the Chrome MV3 bridge is not connected; run `cua-mcp extension install` and load the extension in Chrome".into())
    }

    fn call_agent(&self, handle: &str, func: &str, args: Value, timeout: Duration) -> Result<Value, String> {
        self.link()?.call("call", json!({"h": handle, "fn": func, "args": args}), timeout)
    }

    fn cond_json(cond: &DCond) -> Value {
        match cond {
            DCond::Text(t) => json!({"k": "text", "v": t}),
            DCond::NoText(t) => json!({"k": "notext", "v": t}),
            DCond::Url(t) => json!({"k": "url", "v": t}),
            DCond::Title(t) => json!({"k": "title", "v": t}),
            DCond::Exists(k) => json!({"k": "exists", "key": k}),
            DCond::Gone(k) => json!({"k": "gone", "key": k}),
            DCond::Value(k, v) => json!({"k": "value", "key": k, "v": v}),
            DCond::Changed(fp) => json!({"k": "changed", "v": fp}),
        }
    }
}

fn check_agent_ok(v: &Value) -> Result<(), String> {
    if v.is_null() {
        return Err("page action script failed without a result".into());
    }
    if let Some(err) = v.get("err").and_then(Value::as_str) {
        if err == "covered" {
            let by = v["by"].as_str().map(super::key_ref).unwrap_or_else(|| v["byText"].as_str().unwrap_or("something").into());
            return Err(format!("element is covered by {by}; close or scroll past it first"));
        }
        return Err(err.to_string());
    }
    Ok(())
}

impl Driver for BridgeDriver {
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let v = self.link()?.call("list", json!({"filter": filter}), T_CALL)?;
        let arr = v.as_array().ok_or("bridge list returned non-array")?;
        Ok(arr
            .iter()
            .filter_map(|t| {
                Some(TargetInfo {
                    kind: Kind::User,
                    handle: t["handle"].as_str()?.to_string(),
                    title: t["title"].as_str().unwrap_or("").to_string(),
                    app: t["app"].as_str().unwrap_or("").to_string(),
                })
            })
            .collect())
    }

    fn alive(&self, handle: &str) -> bool {
        self.link().ok().and_then(|l| l.call("alive", json!({"h": handle}), Duration::from_secs(5)).ok()).and_then(|v| v.as_bool()).unwrap_or(false)
    }

    fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
        self.open_url_in_group(url, None)
    }

    fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
        let url = super::validate_nav_url(url)?;
        let mut params = json!({"url": url});
        if let Some(g) = group {
            params["group"] = Value::from(g);
        }
        let v = self.link()?.call("open_url", params, Duration::from_secs(25))?;
        Ok(TargetInfo {
            kind: Kind::User,
            handle: v["handle"].as_str().ok_or("bridge open_url missing handle")?.to_string(),
            title: v["title"].as_str().unwrap_or("").to_string(),
            app: v["app"].as_str().unwrap_or(&url).to_string(),
        })
    }

    fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
        if let Ok(link) = self.link() {
            let _ = link.call("set_tab_group", json!({"h": handle, "group": group, "move": move_tab}), Duration::from_secs(2));
        }
    }

    fn close_tab_group(&self, group: &str) {
        if let Ok(link) = self.link() {
            let _ = link.call("close_group", json!({"group": group}), Duration::from_secs(3));
        }
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        let _ = self.link()?.call("close", json!({"h": handle}), T_CALL)?;
        Ok(())
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        let v = self.call_agent(handle, "snap", json!([all]), T_CALL)?;
        let dpr = v["dpr"].as_f64().filter(|d| d.is_finite() && *d > 0.0).unwrap_or(1.0);
        let elements = super::observe::snapshot_elements(&v, dpr);
        Ok(RawSnapshot {
            title: v["t"].as_str().unwrap_or("").to_string(),
            location: v["u"].as_str().unwrap_or("").to_string(),
            elements,
            offscreen: v["off"].as_u64().unwrap_or(0) as u32,
            scale: dpr,
        })
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        Ok(self.call_agent(handle, "text", json!([]), T_CALL)?.as_str().unwrap_or("").to_string())
    }

    fn text_at(&self, handle: &str, at: &Pointer) -> Result<String, String> {
        let args = match at {
            Pointer::Key(k) => json!([k, null, null]),
            Pointer::Pixel(x, y) => {
                let v = self.call_agent(handle, "view", json!([]), T_CALL).ok();
                let dpr = v
                    .as_ref()
                    .and_then(|x| x["dpr"].as_f64())
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .unwrap_or(1.0);
                json!([null, x / dpr, y / dpr])
            }
        };
        Ok(self.call_agent(handle, "textIn", args, T_CALL)?.as_str().unwrap_or("").to_string())
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let btn_name = |button: &Button| match button {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
            Button::Back => "back",
            Button::Forward => "forward",
        };
        match action {
            DAction::Click { at, button, count, mods, .. } => {
                let b = btn_name(button);
                let mj = json!({"ctrl": mods.ctrl, "alt": mods.alt, "shift": mods.shift, "meta": mods.meta});
                let args = match at {
                    Pointer::Key(k) => json!([k, 0, 0, b, count, mj]),
                    Pointer::Pixel(x, y) => json!([null, x, y, b, count, mj]),
                };
                let v = self.call_agent(handle, "actClick", args, T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::Hover { at, .. } => {
                let args = match at {
                    Pointer::Key(k) => json!([k, 0, 0]),
                    Pointer::Pixel(x, y) => json!([null, x, y]),
                };
                let v = self.call_agent(handle, "actHover", args, T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::Drag { from, to, button, mods, path, .. } => {
                let b = btn_name(button);
                let mj = json!({"ctrl": mods.ctrl, "alt": mods.alt, "shift": mods.shift, "meta": mods.meta});
                if !path.is_empty() {
                    let first = path[0];
                    let v = self.call_agent(handle, "actMouse", json!([null, first.0, first.1, b, true, mj]), T_CALL)?;
                    check_agent_ok(&v)?;
                    for &(px, py) in &path[1..] {
                        let v = self.call_agent(handle, "actHover", json!([null, px, py]), T_CALL)?;
                        check_agent_ok(&v)?;
                    }
                    let last = *path.last().unwrap();
                    let v = self.call_agent(handle, "actMouse", json!([null, last.0, last.1, b, false, mj]), T_CALL)?;
                    return check_agent_ok(&v);
                }
                let (fk, fx, fy) = match from {
                    Pointer::Key(k) => (Value::from(k.as_str()), 0.0, 0.0),
                    Pointer::Pixel(x, y) => (Value::Null, *x, *y),
                };
                let (tk, tx, ty) = match to {
                    Pointer::Key(k) => (Value::from(k.as_str()), 0.0, 0.0),
                    Pointer::Pixel(x, y) => (Value::Null, *x, *y),
                };
                let v = self.call_agent(handle, "actDrag", json!([fk, fx, fy, tk, tx, ty, b, mj]), T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::MouseDown { at, button, mods, .. } => {
                let b = btn_name(button);
                let mj = json!({"ctrl": mods.ctrl, "alt": mods.alt, "shift": mods.shift, "meta": mods.meta});
                let args = match at {
                    Pointer::Key(k) => json!([k, 0, 0, b, true, mj]),
                    Pointer::Pixel(x, y) => json!([null, x, y, b, true, mj]),
                };
                let v = self.call_agent(handle, "actMouse", args, T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::MouseUp { at, button, mods, .. } => {
                let b = btn_name(button);
                let mj = json!({"ctrl": mods.ctrl, "alt": mods.alt, "shift": mods.shift, "meta": mods.meta});
                let args = match at {
                    Pointer::Key(k) => json!([k, 0, 0, b, false, mj]),
                    Pointer::Pixel(x, y) => json!([null, x, y, b, false, mj]),
                };
                let v = self.call_agent(handle, "actMouse", args, T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::Type { into, text, .. } => {
                let v = self.call_agent(handle, "actType", json!([into, text]), T_CALL)?;
                if v["select"].as_bool() == Some(true)
                    && let Some(k) = into
                {
                    return self.perform(handle, &DAction::Select { key: k.clone(), option: text.clone() });
                }
                check_agent_ok(&v)
            }
            DAction::InjectFile { .. } => {
                Err("paste_file/drop_file requires CDP (live browser CDP or agent browser)".into())
            }
            DAction::Key { chord } => {
                let def = super::keys::key_def(chord);
                let mods = json!({
                    "ctrl": chord.mods.ctrl,
                    "alt": chord.mods.alt,
                    "shift": chord.mods.shift,
                    "meta": chord.mods.meta,
                });
                let v = self.call_agent(handle, "actKey", json!([def.key, def.code, mods, def.vk]), T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::KeyDown { .. } | DAction::KeyUp { .. } => {
                Err("key_down/key_up requires CDP (live browser CDP or agent browser)".into())
            }
            DAction::ScrollTo { key } => {
                let v = self.call_agent(handle, "point", json!([key]), T_CALL)?;
                match v["err"].as_str() {
                    Some("covered") | None => Ok(()),
                    Some(e) => Err(e.to_string()),
                }
            }
            DAction::Wheel { at, dx, dy, .. } => {
                let args = match at {
                    Some(Pointer::Pixel(x, y)) => json!([dx, dy, x, y]),
                    _ => json!([dx, dy]),
                };
                let v = self.call_agent(handle, "actWheel", args, T_CALL)?;
                check_agent_ok(&v)
            }
            DAction::Select { key, option } => {
                let r = self.call_agent(handle, "select", json!([key, option]), T_CALL)?;
                match r.as_str() {
                    Some("ok") => Ok(()),
                    Some(p) if p.starts_with("pick:") => {
                        self.perform(handle, &DAction::Click { at: Pointer::Key(p["pick:".len()..].to_string()), button: Button::Left, count: 1, mods: Mods::default(), warp: false })
                    }
                    Some("custom") => {
                        self.perform(handle, &DAction::Click { at: Pointer::Key(key.clone()), button: Button::Left, count: 1, mods: Mods::default(), warp: false })?;
                        self.settle(handle, Duration::from_millis(800));
                        let opt = self.call_agent(handle, "findOption", json!([option]), T_CALL)?;
                        let k = opt.as_str().ok_or_else(|| format!("no visible option \"{option}\" after opening the list"))?;
                        self.perform(handle, &DAction::Click { at: Pointer::Key(k.to_string()), button: Button::Left, count: 1, mods: Mods::default(), warp: false })
                    }
                    Some(other) => Err(other.to_string()),
                    None => Err("select failed".into()),
                }
            }
            DAction::Navigate { url } => {
                let cmd = url.trim().to_ascii_lowercase();
                let target_url = if matches!(cmd.as_str(), "back" | "forward" | "reload") {
                    cmd
                } else {
                    super::validate_nav_url(url)?
                };
                let _ = self.link()?.call("navigate", json!({"h": handle, "url": target_url}), Duration::from_secs(25))?;
                Ok(())
            }
        }
    }

    fn parse(&self, handle: &str, query: &str) -> Result<crate::engine::ParseView, String> {
        let Value::Array(frames) = self.link()?.call("parse", json!({"h": handle, "query": query}), T_CALL)? else {
            return Err("missing parse frames".into());
        };
        let mut frames = frames.into_iter();
        let mut main = frames.next().ok_or("missing main frame")?;
        let mut view = super::parse::decode(main["result"].take())?;
        for mut child in frames {
            if let Ok(other) = super::parse::decode(child["result"].take()) {
                super::parse::merge(&mut view, other, &child["frameId"].to_string(), query);
            }
        }
        Ok(view)
    }

    fn parse_scroll(&self, handle: &str, at: Option<&Pointer>, up: bool) -> Result<bool, String> {
        let (frame, args) = match at {
            Some(Pointer::Key(k)) => match super::parse_frame_key(k) {
                Some((fid, key)) => (Some(fid), json!([key, null, null, up])),
                None => (None, json!([k, null, null, up])),
            },
            Some(Pointer::Pixel(x, y)) => {
                let v = self.call_agent(handle, "view", json!([]), T_CALL)?;
                let dpr = v["dpr"].as_f64().filter(|n| *n > 0.0).unwrap_or(1.0);
                (None, json!([null, x / dpr, y / dpr, up]))
            }
            None => (None, json!([null, null, null, up])),
        };
        let v = self.link()?.call("call", json!({"h": handle, "fn": "parseScroll", "args": args, "frame": frame}), T_CALL)?;
        v.as_bool().ok_or_else(|| "missing scroll result".into())
    }

    fn styles(&self, handle: &str, find: Option<&str>) -> Result<Option<String>, String> {
        let v = self.call_agent(handle, "styles", json!([find]), T_CALL)?;
        Ok(v.as_str().map(str::to_owned))
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let c = Self::cond_json(cond);
        let deadline = Instant::now() + timeout;
        loop {
            if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
            let left = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(250));
            let r = if left.is_zero() {
                self.call_agent(handle, "check", json!([c]), T_CALL)
            } else {
                self.call_agent(handle, "wait", json!([c, left.as_millis() as u64]), left + Duration::from_secs(2))
            };
            match r {
                Ok(v) if v.as_bool() == Some(true) => return Ok(true),
                Ok(_) if Instant::now() >= deadline => return Ok(false),
                Ok(_) => std::thread::sleep(Duration::from_millis(80)),
                Err(e) if Instant::now() < deadline && !e.contains("disconnected") && !e.contains("No tab with id") => {
                    // Navigation destroys the isolated world mid-wait; retry on the new document.
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        let _ = self.call_agent(handle, "settle", json!([120, timeout.as_millis() as u64]), timeout + Duration::from_secs(2));
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        Ok(self.call_agent(handle, "fp", json!([]), T_CALL)?.as_str().unwrap_or("").to_string())
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let v = self.link()?.call("capture", json!({"h": handle}), Duration::from_secs(20))?;
        let b64 = v["png"].as_str().ok_or("bridge capture returned no png")?;
        let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
        crate::vision::decode_png(&png)
    }

    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        self.call_agent(handle, "loc", json!([key]), T_CALL).ok()?.as_str().map(str::to_string)
    }

    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        Ok(self.call_agent(handle, "findLoc", json!([locator]), T_CALL)?.as_str().map(str::to_string))
    }

    fn net_list(&self, handle: &str, filter: Option<&str>) -> Result<String, String> {
        let v = self.link()?.call("net_list", json!({"h": handle, "filter": filter}), T_CALL)?;
        let rows = v.as_array().cloned().unwrap_or_default();
        let mut out = format!("{} requests (showing {}):\n", rows.len(), rows.len());
        for e in rows {
            let n = e["n"].as_u64().unwrap_or(0);
            let method = e["method"].as_str().unwrap_or("GET");
            let status = match (e["failed"].as_str(), e["status"].as_u64().unwrap_or(0)) {
                (Some(f), _) => format!("FAIL {f}"),
                (None, 0) => "…".into(),
                (None, s) => s.to_string(),
            };
            let kind = e["kind"].as_str().unwrap_or("other");
            let url = e["url"].as_str().unwrap_or("");
            out.push_str(&format!("#{n} {method} {status} {kind} {}\n", crate::model::clip(url, 140)));
        }
        Ok(out)
    }

    fn net_body(&self, _handle: &str, _n: u64) -> Result<(crate::web::cdp::NetEntry, String), String> {
        Err("response bodies of past requests are not exposed by MV3 without chrome.debugger; use `net action=fetch` to fetch the URL with the tab's cookies".into())
    }

    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<(String, String), String> {
        let hdrs = super::parse_fetch_headers(headers)?;
        let v = self
            .link()?
            .call("net_fetch", json!({"h": handle, "url": url, "method": method, "headers": hdrs, "body": body}), Duration::from_secs(60))?;
        super::format_net_fetch_result(method, &v)
    }

    fn page_host(&self, handle: &str) -> Option<String> {
        let url = self.link().ok()?.call("page_url", json!({"h": handle}), Duration::from_secs(5)).ok()?.as_str()?.to_string();
        crate::net::host_of(&url)
    }

    fn layout(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        let v = self.call_agent(handle, "layout", json!([]), T_CALL)?;
        Ok(Some(crate::model::format_web_layout(id, &v)))
    }

    fn console(&self, _handle: &str, id: &str) -> Result<Option<String>, String> {
        Ok(Some(format!(
            "{id} console: (live console capture requires Chrome remote debugging; MV3 bridge does not attach chrome.debugger)"
        )))
    }

    fn export_session(&self, handle: &str) -> Result<SessionSnapshot, String> {
        let v = self.link()?.call("export_session", json!({"h": handle}), T_CALL)?;
        parse_session_snapshot(&v)
    }

    fn selection_text(&self, handle: &str) -> Result<String, String> {
        Ok(self.call_agent(handle, "selection", json!([]), T_CALL)?.as_str().unwrap_or("").to_string())
    }
}

pub fn parse_session_snapshot(v: &Value) -> Result<SessionSnapshot, String> {
    let url = v["url"].as_str().ok_or("session snapshot missing url")?.to_string();
    let origin = v["origin"].as_str().unwrap_or("").to_string();
    let ua = v["ua"].as_str().unwrap_or("").to_string();
    let pairs = |arr: Option<&Vec<Value>>| -> Vec<(String, String)> {
        arr.into_iter()
            .flatten()
            .filter_map(|p| {
                let a = p.as_array()?;
                Some((a.first()?.as_str()?.to_string(), a.get(1)?.as_str()?.to_string()))
            })
            .collect()
    };
    let cookies: Vec<SessionCookie> = v["cookies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            Some(SessionCookie {
                name: c["name"].as_str()?.to_string(),
                value: c["value"].as_str().unwrap_or("").to_string(),
                domain: c["domain"].as_str().unwrap_or("").to_string(),
                path: c["path"].as_str().unwrap_or("/").to_string(),
                secure: c["secure"].as_bool().unwrap_or(false),
                http_only: c["httpOnly"].as_bool().unwrap_or(false),
                same_site: c["sameSite"].as_str().unwrap_or("unspecified").to_string(),
                expires: c["expirationDate"].as_f64().or_else(|| c["expires"].as_f64()).filter(|e| *e > 0.0),
            })
        })
        .collect();
    let vw = v["vw"].as_u64().unwrap_or(0) as u32;
    let vh = v["vh"].as_u64().unwrap_or(0) as u32;
    let dpr = v["dpr"].as_f64().unwrap_or(1.0);
    let [sx, sy] = ["sx", "sy"].map(|k| v[k].as_f64().filter(|n| n.is_finite()).unwrap_or(0.0));
    Ok(SessionSnapshot { url, origin, ua, vw, vh, dpr, sx, sy, local: pairs(v["local"].as_array()), session: pairs(v["session"].as_array()), cookies })
}

// ---------------- Extension installation ----------------

pub struct InstallReport {
    pub extension_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub extension_id: String,
    pub registered_browsers: Vec<&'static str>,
}

/// Write the MV3 extension files and Native Messaging host manifest into `data_dir`.
pub fn write_extension_files(data_dir: &Path, exe: &Path, extra_ids: &[String]) -> Result<(PathBuf, PathBuf), String> {
    let ext_dir = data_dir.join("extension");
    std::fs::create_dir_all(&ext_dir).map_err(|e| format!("create {}: {e}", ext_dir.display()))?;
    std::fs::write(ext_dir.join("manifest.json"), EXT_MANIFEST).map_err(|e| format!("write manifest.json: {e}"))?;
    std::fs::write(ext_dir.join("background.js"), EXT_BACKGROUND).map_err(|e| format!("write background.js: {e}"))?;
    std::fs::write(ext_dir.join("agent.js"), EXT_AGENT).map_err(|e| format!("write agent.js: {e}"))?;

    let mut origins = vec![format!("chrome-extension://{EXTENSION_ID}/")];
    for id in extra_ids {
        let id = id.trim();
        if !id.is_empty() {
            let o = format!("chrome-extension://{id}/");
            if !origins.contains(&o) {
                origins.push(o);
            }
        }
    }
    let host_manifest = json!({
        "name": NATIVE_HOST_NAME,
        "description": "cua-mcp silent MV3 browser bridge",
        "path": exe.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": origins,
    });
    let manifest_path = data_dir.join("native-host.json");
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&host_manifest).unwrap())
        .map_err(|e| format!("write {}: {e}", manifest_path.display()))?;
    Ok((ext_dir, manifest_path))
}

#[cfg(windows)]
fn write_hkcu_default(subkey: &str, value: &str) -> Result<(), String> {
    use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW};
    use windows::core::HSTRING;
    unsafe {
        let mut h = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(subkey), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut h, None)
            .ok()
            .map_err(|e| format!("reg create HKCU\\{subkey}: {e}"))?;
        let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        let bytes = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
        let r = RegSetValueExW(h, None, None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(h);
        r.ok().map_err(|e| format!("reg set HKCU\\{subkey}: {e}"))
    }
}

/// Install the MV3 extension files and register the Native Messaging host for Chrome/Chromium/Edge.
pub fn install_extension(extra_ids: &[String]) -> Result<InstallReport, String> {
    let data_dir = crate::config::data_dir();
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let (extension_dir, manifest_path) = write_extension_files(&data_dir, &exe, extra_ids)?;
    let mut registered_browsers = Vec::new();
    #[cfg(windows)]
    {
        let path_str = manifest_path.to_string_lossy().into_owned();
        for (label, key) in [
            ("Chrome", format!(r"Software\Google\Chrome\NativeMessagingHosts\{NATIVE_HOST_NAME}")),
            ("Edge", format!(r"Software\Microsoft\Edge\NativeMessagingHosts\{NATIVE_HOST_NAME}")),
        ] {
            write_hkcu_default(&key, &path_str)?;
            registered_browsers.push(label);
        }
    }
    #[cfg(unix)]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("HOME is not set")?;
        let cfg_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let manifest_bytes = std::fs::read(&manifest_path).map_err(|e| format!("read {}: {e}", manifest_path.display()))?;
        for (label, rel) in [
            ("Chrome", "google-chrome/NativeMessagingHosts"),
            ("Chromium", "chromium/NativeMessagingHosts"),
            ("Edge", "microsoft-edge/NativeMessagingHosts"),
            ("Brave", "BraveSoftware/Brave-Browser/NativeMessagingHosts"),
        ] {
            let dir = cfg_dir.join(rel);
            if std::fs::create_dir_all(&dir).is_ok() {
                let dst = dir.join(format!("{NATIVE_HOST_NAME}.json"));
                if std::fs::write(&dst, &manifest_bytes).is_ok() {
                    registered_browsers.push(label);
                }
            }
        }
    }
    Ok(InstallReport { extension_dir, manifest_path, extension_id: EXTENSION_ID.into(), registered_browsers })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_messaging_framing_round_trips_and_rejects_oversize() {
        let mut buf = Vec::new();
        write_native_frame(&mut buf, br#"{"hello":true}"#).unwrap();
        write_native_frame(&mut buf, br#"{"id":1,"ok":"pong"}"#).unwrap();
        let mut cur = std::io::Cursor::new(buf);
        assert_eq!(read_native_frame(&mut cur).unwrap().unwrap(), br#"{"hello":true}"#);
        assert_eq!(read_native_frame(&mut cur).unwrap().unwrap(), br#"{"id":1,"ok":"pong"}"#);
        assert_eq!(read_native_frame(&mut cur).unwrap(), None);

        let bogus = (MAX_NATIVE_FRAME as u32 + 1).to_le_bytes();
        let mut bad = std::io::Cursor::new(bogus.as_slice());
        assert!(read_native_frame(&mut bad).is_err());
    }

    #[test]
    fn native_message_truncation_is_distinct_from_clean_eof() {
        let mut wire = Vec::new();
        write_native_frame(&mut wire, "привет".as_bytes()).unwrap();
        assert_eq!(read_native_frame(&mut &wire[..0]).unwrap(), None);
        for end in 1..wire.len() {
            let err = read_native_frame(&mut &wire[..end]).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof, "cut at {end}");
        }
        let mut fragmented = (&wire[..1]).chain(&wire[1..]);
        assert_eq!(read_native_frame(&mut fragmented).unwrap().unwrap(), "привет".as_bytes());
    }

    #[test]
    fn bridge_registry_rejects_a_link_without_a_reply_reader() {
        let registry = BridgeRegistry::new();
        let sec = UserOnly::new().unwrap();
        let name = format!(r"\\.\pipe\cua-reader-start-test-{}", std::process::id());
        let link = Arc::new(BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), 1, "Chrome".into()));
        registry.finish_greeting(link.clone(), Err(std::io::Error::other("thread unavailable")));
        assert!(!link.alive());
        assert!(registry.state.lock().unwrap().links.is_empty());
        assert!(!registry.wait_connected(Duration::ZERO));
    }

    #[test]
    fn busy_profile_does_not_block_selection_by_another_profiles_id() {
        let registry = Arc::new(BridgeRegistry::new());
        let sec = UserOnly::new().unwrap();
        let make = |id| {
            let name = format!(r"\\.\pipe\cua-select-profile-{}-{id}", std::process::id());
            Arc::new(BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), id, "Chrome".into()))
        };
        let busy = make(1);
        let other = make(2);
        registry.admit(busy.clone());
        registry.admit(other.clone());
        let held = busy.pending.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        let lookup = registry.clone();
        let worker = std::thread::spawn(move || {
            tx.send(lookup.select("p2").map(|l| l.link_id())).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(held);
        worker.join().unwrap();
        assert_eq!(result, Ok(Some(2)));
        other.mark_disconnected();
        assert!(registry.select("p2").is_none());
        assert!(registry.select("p3").is_none());
    }

    #[test]
    fn bridge_registry_liveness_does_not_wait_for_pending_calls() {
        let registry = Arc::new(BridgeRegistry::new());
        let sec = UserOnly::new().unwrap();
        let name = format!(r"\\.\pipe\cua-liveness-test-{}", std::process::id());
        let link = Arc::new(BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), 1, "Chrome".into()));
        registry.admit(link.clone());
        let events = link.attach_cdp().unwrap();
        let (reply, result) = mpsc::channel();
        let mut held = link.pending.lock().unwrap();
        held.calls.insert(1, reply);
        let (tx, rx) = mpsc::channel();
        let lookup = registry.clone();
        let worker = std::thread::spawn(move || {
            tx.send((lookup.links().len(), lookup.wait_connected(Duration::ZERO))).unwrap();
        });
        let listed = rx.recv_timeout(Duration::from_secs(2));
        drop(held);
        worker.join().unwrap();
        assert_eq!(listed, Ok((1, true)));

        link.mark_disconnected();
        assert!(registry.links().is_empty());
        assert!(!registry.wait_connected(Duration::ZERO));
        assert!(result.try_recv().unwrap().is_err());
        assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(link.attach_cdp().is_err());
        assert!(link.call("ping", Value::Null, Duration::ZERO).is_err());
        assert!(link.pending.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn shared_browser_profile_keys_invalidate_the_common_launch_hint() {
        let registry = BridgeRegistry::new();
        let sec = UserOnly::new().unwrap();
        let make = |id, key: &str| {
            let name = format!(r"\\.\pipe\cua-shared-profile-{}-{id}", std::process::id());
            let mut l = BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), id, "Chrome".into());
            l.browser_pid = u32::MAX - 5;
            l.profile_name = "Home".into();
            l.profile_key.set(key.into()).unwrap();
            Arc::new(l)
        };
        let (a, b) = (make(1, "a"), make(2, "b"));
        registry.admit(a.clone());
        assert_eq!(registry.select("Home").unwrap().link_id(), 1);
        registry.admit(b.clone());
        assert_eq!(registry.links().len(), 2);
        for id in ["p1", "p2"] {
            let link = registry.select(id).unwrap();
            assert!(link.profile().is_none());
            let info = TargetInfo { kind: Kind::User, handle: "42".into(), title: "Test".into(), app: String::new() };
            assert_eq!(super::super::scoped(info, &link, true).title, format!("[{id}] Test"));
        }
        a.mark_disconnected();
        registry.on_disconnect(a.conn_seq);
        let again = make(3, "b");
        registry.admit(again.clone());
        registry.on_disconnect(b.conn_seq);
        assert!(registry.select("Default").is_none());
        assert!(registry.select("Home").is_none());
        assert!(Arc::ptr_eq(&registry.select("p2").unwrap(), &again));
        assert!(again.profile().is_none());
        assert_eq!(registry.links().len(), 1);
        // The hint stays ambiguous for a worker that comes back alone.
        again.mark_disconnected();
        let worker = make(4, "b");
        registry.admit(worker.clone());
        assert!(registry.select("p2").unwrap().profile().is_none());
        // A new browser that runs only this profile is told apart again.
        worker.mark_disconnected();
        let mut l = BridgeLink::new(Arc::new(Pipe::server(&format!(r"\\.\pipe\cua-ambiguous-next-{}", std::process::id()), &sec, true).unwrap()), 5, "Chrome".into());
        l.browser_pid = u32::MAX - 1;
        l.profile_dir = "Default".into();
        l.profile_name = "Home".into();
        l.profile_key.set("b".into()).unwrap();
        registry.admit(Arc::new(l));
        assert_eq!(registry.select("Home").unwrap().link_id(), 2);
    }

    #[test]
    fn a_reconnected_profile_keeps_its_id_and_a_late_old_reader_cannot_drop_it() {
        let registry = Arc::new(BridgeRegistry::new());
        let sec = UserOnly::new().unwrap();
        let make = |n: u32, key: &str, pid| {
            let name = format!(r"\\.\pipe\cua-stable-profile-{}-{n}", std::process::id());
            let mut l = BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), n, "Chrome".into());
            l.browser_pid = pid;
            if !key.is_empty() { l.profile_key.set(key.into()).unwrap(); }
            Arc::new(l)
        };
        let first = make(1, "k", 200);
        registry.admit(first.clone());
        let (tx, waiter) = mpsc::channel();
        first.pending.lock().unwrap().calls.insert(9, tx);
        let second = make(2, "k", 200);
        registry.admit(second.clone());
        assert_eq!((first.link_id(), second.link_id()), (1, 1));
        assert!(first.conn_seq < second.conn_seq);
        assert!(waiter.try_recv().unwrap().is_err(), "callers of a replaced link fail at once");
        registry.on_disconnect(first.conn_seq);
        assert!(Arc::ptr_eq(&registry.by_id(1).unwrap(), &second));

        // A copied profile folder in another live browser is its own profile, and both stay.
        let copy = make(3, "k", 300);
        registry.admit(copy.clone());
        assert_eq!(copy.link_id(), 2);
        assert!(second.alive() && registry.links().len() == 2);

        // While its worker restarts, the first profile stays the default one and stays first after it.
        assert_eq!(registry.default_id(), Some(1));
        second.mark_disconnected();
        registry.on_disconnect(second.conn_seq);
        assert_eq!(registry.default_id(), Some(1));
        let second = make(8, "k", 200);
        registry.admit(second.clone());
        assert_eq!((second.link_id(), registry.default_id()), (1, Some(1)));

        // Without a key nothing proves the identity while the first link lives.
        let (x, y) = (make(4, "", 200), make(5, "", 200));
        registry.admit(x.clone());
        registry.admit(y.clone());
        assert_eq!((x.link_id(), y.link_id()), (3, 4));
        x.mark_disconnected();
        let z = make(6, "", 200);
        registry.admit(z.clone());
        assert_eq!(z.link_id(), 3);

        // A browser restart rebinds the key once the old link is gone.
        second.mark_disconnected();
        copy.mark_disconnected();
        registry.on_disconnect(second.conn_seq);
        assert!(registry.by_id(1).is_none() && registry.reconnecting(1) && !registry.reconnecting(77));
        let started = Instant::now();
        assert!(registry.await_link(77).is_none());
        assert!(started.elapsed() < Duration::from_millis(500), "an unknown id must not wait");
        let (r2, back) = (registry.clone(), make(7, "k", 200));
        let late = back.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            r2.admit(late);
        });
        assert!(Arc::ptr_eq(&registry.await_link(1).unwrap(), &back), "a call waits out a short reconnect");
        t.join().unwrap();
        assert!(!registry.reconnecting(1));
        back.mark_disconnected();
        registry.on_disconnect(back.conn_seq);
        registry.state.lock().unwrap().profiles[0].lost = Instant::now().checked_sub(PROFILE_LINGER);
        assert!(!registry.reconnecting(1));
        let started = Instant::now();
        assert!(registry.await_link(1).is_none());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_replaced_link_leaves_the_pings_of_its_worker_without_an_answer() {
        let name = format!(r"\\.\pipe\cua-replaced-ping-{}", std::process::id());
        let sec = UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, true).unwrap();
        let client = std::thread::spawn(move || Arc::new(Pipe::connect(&name, Duration::from_secs(5)).unwrap()));
        server.accept().unwrap();
        let client = client.join().unwrap();
        let link = Arc::new(BridgeLink::new(Arc::new(server), 0, "Chrome".into()));
        let reader = link.clone();
        let reading = std::thread::spawn(move || reader.read_replies());
        let (tx, answers) = mpsc::channel();
        let from = client.clone();
        let listening = std::thread::spawn(move || {
            let mut r = BufReader::new(&*from);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(std::mem::take(&mut line));
            }
        });
        let ping = b"{\"type\":\"ping\"}\n";
        client.write_all(ping).unwrap();
        assert!(answers.recv_timeout(Duration::from_secs(5)).unwrap().contains("pong"));
        link.mark_disconnected();
        client.write_all(ping).unwrap();
        client.write_all(b"{\"hello\":{\"browser\":\"Late\",\"cdp\":true}}\n").unwrap();
        assert!(answers.recv_timeout(Duration::from_millis(300)).is_err(), "a pong would keep the old worker alive");
        assert!(!link.supports_cdp() && *link.browser.lock().unwrap() == "Chrome");
        link.close();
        reading.join().unwrap();
        listening.join().unwrap();
    }

    #[test]
    fn a_copied_profile_takes_an_id_only_after_its_browser_exits() {
        let sec = UserOnly::new().unwrap();
        let id_of_next = |first_pid| {
            let registry = BridgeRegistry::new();
            let make = |n: u32, pid| {
                let name = format!(r"\\.\pipe\cua-copied-profile-{}-{first_pid}-{n}", std::process::id());
                let mut l = BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), n, "Chrome".into());
                l.browser_pid = pid;
                l.profile_key.set("k".into()).unwrap();
                Arc::new(l)
            };
            let first = make(1, first_pid);
            registry.admit(first.clone());
            first.mark_disconnected();
            registry.on_disconnect(first.conn_seq);
            let next = make(2, 0x7fff_fff0);
            registry.admit(next.clone());
            next.link_id()
        };
        assert_eq!(id_of_next(std::process::id()), 2, "that browser is only restarting its worker");
        assert_eq!(id_of_next(0x7fff_ff00), 1, "that browser is gone");
    }

    #[test]
    fn an_oversized_message_is_refused_before_it_can_close_the_port() {
        let sec = UserOnly::new().unwrap();
        let name = format!(r"\\.\pipe\cua-oversized-{}", std::process::id());
        let link = BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), 1, "Chrome".into());
        let big = "x".repeat(MAX_TO_EXTENSION);
        assert!(link.send_cdp_raw(&json!({"id": 1, "params": big}), None).unwrap_err().contains("1 MB"));
        assert!(link.call("call", json!({"p": big}), Duration::from_secs(5)).unwrap_err().contains("1 MB"));
        assert!(link.alive() && link.pending.lock().unwrap().calls.is_empty());
    }

    #[test]
    fn simultaneous_profiles_are_independent_and_keep_their_handles_on_reload() {
        let registry = BridgeRegistry::new();
        let sec = UserOnly::new().unwrap();
        let make = |id, dir: &str, profile: &str| {
            let name = format!(r"\\.\pipe\cua-profile-test-{}-{id}", std::process::id());
            let mut l = BridgeLink::new(Arc::new(Pipe::server(&name, &sec, true).unwrap()), id, "Chrome".into());
            l.browser_pid = 200;
            l.profile_dir = dir.into();
            l.profile_name = profile.into();
            Arc::new(l)
        };
        let state = json!({"profile":{"info_cache":{"Profile 2":{"name":"Work","user_name":"joe@example.org"}}}});
        let work = profile_label(&state, "Profile 2");
        assert_eq!(work, "Work (joe@example.org)");
        assert_eq!(profile_label(&Value::Null, "Default"), "Default");
        let a = make(1, "Default", "Home");
        let b = make(2, "Profile 2", &work);
        registry.admit(a.clone());
        registry.admit(b.clone());
        assert!(registry.wait_connected(Duration::ZERO));
        assert_eq!(registry.links().len(), 2);
        for q in ["p2", "PROFILE 2", "JOE@", "Work"] {
            assert_eq!(registry.select(q).unwrap().link_id(), 2);
        }
        assert!(registry.select("chrome").is_none());
        for (link, number, expected) in [(&a, "101", "b1:101"), (&b, "202", "b2:202")] {
            let info = TargetInfo { kind: Kind::User, handle: number.into(), title: "Test".into(), app: "https://site.test/a".into() };
            let tab = super::super::scoped(info, link, true);
            assert_eq!(tab.handle, expected);
            assert_eq!(super::super::bridge_profile(expected), Some(link.link_id()));
            assert_eq!(super::super::tab_handle(expected), number);
            assert_eq!(super::super::tab_handle(number), number);
            assert_eq!(crate::net::host_of(&tab.app).as_deref(), Some("site.test"));
            assert!(tab.title.contains(&link.profile_dir));
        }
        a.mark_disconnected();
        registry.on_disconnect(a.conn_seq);
        assert_eq!(registry.links()[0].link_id(), 2);
        b.mark_disconnected();
        registry.on_disconnect(b.conn_seq);
        registry.admit(make(3, "Profile 2", "Work"));
        assert_eq!(registry.links().len(), 1);
        assert_eq!(registry.links()[0].link_id(), 2);
    }

    #[test]
    fn bridge_link_and_driver_serve_rpc_over_named_pipe() {
        let name = format!(r"\\.\pipe\cua-bridge-test-{}", std::process::id());
        let sec = UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, true).unwrap();
        let client_name = name.clone();
        let client = std::thread::spawn(move || {
            let p = Pipe::connect(&client_name, Duration::from_secs(5)).unwrap();
            let mut r = BufReader::new(&p);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                let m = req["m"].as_str().unwrap();
                let reply = match m {
                    "list" => json!({"id": id, "ok": [{"handle": "42", "title": "Admin", "app": "https://my.site/admin"}]}),
                    "close" => json!({"id": id, "err": "this is one of your own tabs; cua-mcp closes only the tabs it opened"}),
                    "call" if req["p"]["fn"] == "layout" => {
                        json!({"id": id, "ok": {"vw": 1280, "vh": 800, "dpr": 1.0, "elements": 5, "texts": 10, "issues": ["overlap: btn \"A\" and btn \"B\" (12x8px)"]}})
                    }
                    "export_session" => json!({"id": id, "ok": {
                        "url": "https://my.site/admin",
                        "origin": "https://my.site",
                        "ua": "Mozilla/5.0 Test",
                        "vw": 900, "vh": 600, "sx": 0, "sy": 1250.5,
                        "local": [["token", "jwt123"]],
                        "session": [],
                        "cookies": [{"name": "sid", "value": "abc", "domain": "my.site", "path": "/", "secure": true, "httpOnly": true, "sameSite": "lax"}]
                    }}),
                    _ => json!({"id": id, "ok": null}),
                };
                let _ = p.write_all(format!("{reply}\n").as_bytes());
                line.clear();
            }
        });

        server.accept().unwrap();
        let link = Arc::new(BridgeLink::new(Arc::new(server), std::process::id(), "Chrome".into()));
        let reader = link.clone();
        std::thread::spawn(move || reader.read_replies());
        let drv = BridgeDriver::with_link(link.clone());

        let tabs = drv.list(None).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!((tabs[0].kind, tabs[0].handle.as_str(), tabs[0].title.as_str()), (Kind::User, "42", "Admin"));
        assert!(drv.close("42").unwrap_err().contains("your own tabs"));
        let layout = drv.layout("42", "u1").unwrap().unwrap();
        assert!(layout.contains("1 issues") && layout.contains("overlap:"), "{layout}");
        let sess = drv.export_session("42").unwrap();
        assert_eq!(sess.url, "https://my.site/admin");
        assert_eq!((sess.vw, sess.vh, sess.sx, sess.sy), (900, 600, 0.0, 1250.5));
        assert_eq!(sess.cookies.len(), 1);
        assert_eq!(sess.cookies[0].name, "sid");
        assert_eq!(sess.local, vec![("token".into(), "jwt123".into())]);
        link.close();
        drop(drv);
        drop(link);
        let _ = client.join();
    }

    #[test]
    fn extension_install_writes_manifest_background_agent_and_native_host() {
        let dir = std::env::temp_dir().join(format!("cua-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let exe = Path::new(r"C:\app\cua-mcp.exe");
        let (ext_dir, host_path) = write_extension_files(&dir, exe, &["customid123".into()]).unwrap();
        let mf: Value = serde_json::from_str(&std::fs::read_to_string(ext_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(mf["manifest_version"], 3);
        assert_eq!(mf["version"], EXTENSION_VERSION);
        assert!(EXT_BACKGROUND.contains(&format!("version: '{EXTENSION_VERSION}'")));
        let perms = mf["permissions"].as_array().unwrap();
        assert!(perms.iter().any(|p| p == "debugger"), "v0.3 MV3 bridge tunnels CDP via chrome.debugger");
        assert!(perms.iter().any(|p| p == "tabGroups"), "v0.3.1 MV3 bridge groups agent tabs into collapsed cua group");
        assert!(ext_dir.join("background.js").exists());
        assert!(ext_dir.join("agent.js").exists());
        let nh: Value = serde_json::from_str(&std::fs::read_to_string(&host_path).unwrap()).unwrap();
        assert_eq!(nh["name"], NATIVE_HOST_NAME);
        assert_eq!(nh["path"], r"C:\app\cua-mcp.exe");
        let origins = nh["allowed_origins"].as_array().unwrap();
        assert!(origins.iter().any(|o| o == &format!("chrome-extension://{EXTENSION_ID}/")));
        assert!(origins.iter().any(|o| o == "chrome-extension://customid123/"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cdp_over_bridge_round_trips_commands_and_events() {
        let name = format!(r"\\.\pipe\cua-bridge-cdp-test-{}", std::process::id());
        let sec = UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, true).unwrap();
        let client_name = name.clone();
        let client = std::thread::spawn(move || {
            let p = Pipe::connect(&client_name, Duration::from_secs(5)).unwrap();
            let _ = p.write_all(b"{\"hello\":{\"version\":\"0.3.0\",\"browser\":\"Chrome\",\"cdp\":true}}\n");
            let mut r = BufReader::new(&p);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                if let Some(c) = req.get("cdp") {
                    let id = c["id"].as_u64().unwrap();
                    let m = c["method"].as_str().unwrap();
                    let reply = match m {
                        "Target.getTargets" => json!({"cdp_reply": {"id": id, "result": {"targetInfos": [{"targetId": "7", "type": "page", "title": "Mail", "url": "https://mail.google.com"}]}}}),
                        "Runtime.enable" => {
                            let ev = json!({"cdp_event": {"sessionId": "tab:7", "method": "Runtime.consoleAPICalled", "params": {"type": "error", "args": [{"value": "BRIDGE_ERR"}]}}});
                            let _ = p.write_all(format!("{ev}\n").as_bytes());
                            json!({"cdp_reply": {"id": id, "result": {}}})
                        }
                        _ => json!({"cdp_reply": {"id": id, "result": {}}}),
                    };
                    let _ = p.write_all(format!("{reply}\n").as_bytes());
                }
                line.clear();
            }
        });

        server.accept().unwrap();
        let link = Arc::new(BridgeLink::new(Arc::new(server), std::process::id(), "Chrome".into()));
        let reader = link.clone();
        std::thread::spawn(move || reader.read_replies());
        // Wait briefly for hello packet to flip cdp_capable.
        let t0 = Instant::now();
        while !link.supports_cdp() && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(link.supports_cdp());
        assert_eq!(link.extension_version.lock().unwrap().as_str(), "0.3.0");

        let cdp = crate::web::cdp::Cdp::from_bridge(link.clone()).unwrap();
        let ps = cdp.add_page("tab:7", "7");
        let targets = cdp.call(None, "Target.getTargets", json!({}), Duration::from_secs(3)).unwrap();
        assert_eq!(targets["targetInfos"][0]["targetId"], "7");
        cdp.call(Some("tab:7"), "Runtime.enable", json!({}), Duration::from_secs(3)).unwrap();
        assert!(ps.wait_until(Instant::now() + Duration::from_secs(2), |d| d.err_seq > 0));
        let (_, errs) = ps.data.lock().unwrap().errors_since(0);
        assert!(errs.iter().any(|e| e.contains("BRIDGE_ERR")), "{errs:?}");

        link.close();
        drop(cdp);
        drop(link);
        let _ = client.join();
    }

    #[test]
    fn bridge_driver_blocks_disallowed_schemes_and_non_object_headers() {
        let drv = BridgeDriver::global();
        for bad in ["file:///C:/Windows/win.ini", "javascript:alert(1)", "chrome://settings", "https://a.test/\n"] {
            assert!(drv.open_url_in_group(bad, None).unwrap_err().contains("blocked URL"), "{bad}");
            assert!(drv.perform("1", &DAction::Navigate { url: bad.into() }).unwrap_err().contains("blocked URL"), "{bad}");
        }
        for bad_hdr in ["[]", "123", "\"str\"", "true"] {
            assert!(drv.net_fetch("1", "https://a.test", "GET", bad_hdr, "").unwrap_err().contains("JSON object"), "{bad_hdr}");
        }
    }

    #[test]
    fn bridge_link_wait_hello_wakes_on_hello_and_closed_call_fails_immediately() {
        let name = format!(r"\\.\pipe\cua-bridge-hello-test-{}", std::process::id());
        let sec = UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, true).unwrap();
        let client_name = name.clone();
        let client = std::thread::spawn(move || {
            let p = Pipe::connect(&client_name, Duration::from_secs(5)).unwrap();
            let _ = p.write_all(b"{\"hello\":{\"version\":\"0.3.4\",\"browser\":\"Chrome\",\"cdp\":true}}\n");
            let mut buf = [0u8; 64];
            let _ = p.read(&mut buf);
        });
        server.accept().unwrap();
        let link = Arc::new(BridgeLink::new(Arc::new(server), std::process::id(), String::new()));
        let reader = link.clone();
        std::thread::spawn(move || reader.read_replies());
        link.wait_hello(Duration::from_secs(2));
        assert!(link.supports_cdp());
        link.close();
        let t0 = Instant::now();
        assert!(link.call("ping", json!({}), Duration::from_secs(5)).is_err());
        assert!(t0.elapsed() < Duration::from_millis(500));
        let _ = client.join();
    }

    #[test]
    fn bridge_greeting_sends_master_hello_and_driver_closes_tab_groups() {
        let registry = BridgeRegistry::new();
        let name = format!(r"\\.\pipe\cua-bridge-master-hello-{}", std::process::id());
        let sec = UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, true).unwrap();
        let client_name = name.clone();
        let client = std::thread::spawn(move || {
            let p = Pipe::connect(&client_name, Duration::from_secs(5)).unwrap();
            let _ = p.write_all(b"{\"hello\":{\"version\":\"0.3.10\",\"browser\":\"Chrome\",\"cdp\":false}}\n");
            let mut r = BufReader::new(&p);
            let mut line = String::new();
            let mut saw_master_hello = false;
            let mut saw_close_group = None;
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["m"] == "master_hello" {
                    assert!(msg["masterId"].as_str().is_some_and(|s| !s.is_empty()));
                    saw_master_hello = true;
                } else if msg["m"] == "close_group" {
                    let id = msg["id"].as_u64().unwrap();
                    saw_close_group = msg["p"]["group"].as_str().map(str::to_string);
                    let _ = p.write_all(format!("{}\n", json!({"id": id, "ok": {"closed": 1}})).as_bytes());
                    break;
                }
                line.clear();
            }
            (saw_master_hello, saw_close_group)
        });
        server.accept().unwrap();
        let link = Arc::new(BridgeLink::new(Arc::new(server), std::process::id(), "Chrome".into()));
        let reader = link.clone();
        let started = std::thread::Builder::new().spawn(move || reader.read_replies());
        registry.finish_greeting(link.clone(), started);
        assert_eq!(registry.links().len(), 1);
        let drv = BridgeDriver::with_link(link.clone());
        drv.close_tab_group("Claude refund");
        link.close();
        let (saw_hello, closed_group) = client.join().unwrap();
        assert!(saw_hello, "finish_greeting must send master_hello");
        assert_eq!(closed_group.as_deref(), Some("Claude refund"));
    }
}
