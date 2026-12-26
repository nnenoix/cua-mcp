//! Session agent: a helper process where `target isolate` runs apps, out of the user's sight. One
//! lives on a hidden desktop of the user's session (no sign-in; input as window messages), another
//! in the child session (real keyboard and mouse); a master holds a link to each at once.
//! It runs a desktop driver and serves it to the master over `\\.\pipe\<instance>-agent`, one
//! JSON request or reply per line (a frame's pixels follow their reply line raw). On the master
//! side `AgentDriver` forwards every Driver call.
//!
//! Admission: the pipe accepts only this same executable, and the master admits an agent only from
//! the current child session, from its own hidden desktop, or (for tests with CUA_AGENT_TEST, in
//! place of the hidden desktop's) from its own session. Apps a hidden-desktop agent starts die with it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::Isolate;
use crate::engine::{DAction, DCond, Driver, Frame, IsolateFactory, Kind, TargetInfo};
use crate::master::Instance;
use crate::model::RawSnapshot;
use crate::security::UserOnly;
use crate::transport::pipe::{self, Pipe};

const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const AGENT_START_TIMEOUT: Duration = Duration::from_secs(90);
const AGENT_DISCONNECTED: &str = "the session agent disconnected";
const NO_ANSWER: &str = "the session agent did not answer";
const UNKNOWN_METHOD: &str = "unknown agent method";
/// The most raw bytes one reply may announce: an 8K by 8K frame.
const MAX_BIN: u64 = 8192 * 8192 * 4;

/// A reply off the pipe: its value and the raw bytes after its line (`bin`; empty for most methods).
type Reply = Result<(Value, Vec<u8>), String>;

// ---------------- master side ----------------

struct LinkState {
    alive: bool,
    pending: HashMap<u64, Sender<Reply>>,
}

/// A connected agent.
pub struct Link {
    pipe: Arc<Pipe>,
    write: Mutex<()>,
    state: Mutex<LinkState>,
    next: AtomicU64,
    /// The isolation it serves; the child session's agent has real input.
    pub mode: Isolate,
    pub session: u32,
    pub pid: u32,
}

impl Link {
    fn new(pipe: Arc<Pipe>, mode: Isolate, session: u32, pid: u32) -> Link {
        Link {
            pipe,
            write: Mutex::new(()),
            state: Mutex::new(LinkState { alive: true, pending: HashMap::new() }),
            next: AtomicU64::new(1),
            mode,
            session,
            pid,
        }
    }

    pub fn real_input(&self) -> bool {
        self.mode == Isolate::Child
    }

    fn alive(&self) -> bool {
        self.state.lock().unwrap().alive
    }

    /// Atomically mark this link dead and fail every pending caller.
    fn mark_dead(&self) {
        let drained: Vec<_> = {
            let mut s = self.state.lock().unwrap();
            s.alive = false;
            s.pending.drain().collect()
        };
        for (_, tx) in drained {
            let _ = tx.send(Err(AGENT_DISCONNECTED.into()));
        }
    }

    /// What `cua/status` shows of it.
    fn view(&self) -> Value {
        json!({"pid": self.pid, "session": self.session, "real_input": self.real_input()})
    }

    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.call_bytes(method, params, timeout).map(|(v, _)| v)
    }

    /// `call` that also returns the raw bytes the reply carried after its line.
    fn call_bytes(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let mut line = serde_json::to_vec(&json!({"id": id, "m": method, "p": params})).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let (tx, rx) = channel();
        {
            let mut s = self.state.lock().unwrap();
            if !s.alive {
                return Err("the session agent is gone".into());
            }
            s.pending.insert(id, tx);
        }
        let sent = {
            let _w = self.write.lock().unwrap();
            self.pipe.write_all(&line)
        };
        if let Err(e) = sent {
            self.state.lock().unwrap().pending.remove(&id);
            return Err(format!("session agent pipe: {e}"));
        }
        match crate::workers::wait_reply(&rx, timeout, method == "wait") {
            Ok(r) => r,
            Err(_) => {
                self.state.lock().unwrap().pending.remove(&id);
                if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
                Err(format!("{NO_ANSWER} {method} in {} s", timeout.as_secs()))
            }
        }
    }

    fn read_replies(self: Arc<Self>) {
        let mut r = BufReader::with_capacity(1 << 20, &*self.pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(mut v) = serde_json::from_str::<Value>(&line) else { continue };
            // The bytes a reply announces are read even when no one waits for it, to stay in step.
            let Ok(bin) = read_bin(&mut r, v["bin"].as_u64().unwrap_or(0)) else { break };
            let Some(id) = v["id"].as_u64() else { continue };
            let res = match v.get("err").and_then(Value::as_str) {
                Some(e) => Err(e.to_string()),
                None => Ok((v.get_mut("ok").map(Value::take).unwrap_or(Value::Null), bin)),
            };
            let tx = self.state.lock().unwrap().pending.remove(&id);
            if let Some(tx) = tx {
                let _ = tx.send(res);
            }
        }
        self.pipe.close_now();
        self.mark_dead();
        crate::log!("agent pid {} (session {}) disconnected", self.pid, self.session);
    }
}

/// The `n` raw bytes that follow a reply line.
fn read_bin(r: &mut impl std::io::Read, n: u64) -> std::io::Result<Vec<u8>> {
    if n > MAX_BIN {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("a reply of {n} raw bytes")));
    }
    let mut bin = vec![0u8; n as usize];
    r.read_exact(&mut bin)?;
    Ok(bin)
}

struct Slots {
    desktop: Option<Arc<Link>>,
    child: Option<Arc<Link>>,
}

impl Slots {
    fn of(&mut self, mode: Isolate) -> &mut Option<Arc<Link>> {
        match mode {
            Isolate::Desktop => &mut self.desktop,
            Isolate::Child => &mut self.child,
        }
    }
}

/// The connected agents: one per isolation mode, side by side on the same pipe.
struct Links {
    slots: Mutex<Slots>,
    arrived: Condvar,
}

impl Links {
    const fn new() -> Links {
        Links { slots: Mutex::new(Slots { desktop: None, child: None }), arrived: Condvar::new() }
    }

    /// A newly admitted agent takes the place of the one of its own mode only.
    fn admit(&self, link: Arc<Link>) {
        let mode = link.mode;
        let old = self.slots.lock().unwrap().of(mode).replace(link);
        if let Some(old) = old {
            old.pipe.close_now();
        }
        self.arrived.notify_all();
    }

    fn current(&self, mode: Isolate) -> Option<Arc<Link>> {
        self.slots.lock().unwrap().of(mode).clone().filter(|l| l.alive())
    }

    fn wait(&self, mode: Isolate, timeout: Duration) -> Option<Arc<Link>> {
        let deadline = Instant::now() + timeout;
        let mut g = self.slots.lock().unwrap();
        loop {
            if let Some(l) = g.of(mode).as_ref().filter(|l| l.alive()) {
                return Some(l.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            g = self.arrived.wait_timeout(g, left).unwrap().0;
        }
    }

    /// `agent` of `cua/status`: the child session's agent while it is connected, else the hidden desktop's.
    fn status_agent(&self) -> Value {
        self.current(Isolate::Child).or_else(|| self.current(Isolate::Desktop)).map_or(Value::Null, |l| l.view())
    }

    /// `agents` of `cua/status`: each mode's agent, or null.
    fn status_agents(&self) -> Value {
        Isolate::ALL.iter().map(|m| (m.name().to_string(), self.current(*m).map_or(Value::Null, |l| l.view()))).collect::<serde_json::Map<_, _>>().into()
    }
}

static LINKS: Links = Links::new();

/// `agent` of `cua/status` (one agent, as clients read it before both modes ran at once).
pub fn status_agent() -> Value {
    LINKS.status_agent()
}

/// `agents` of `cua/status`: {"desktop": ..., "child": ...}.
pub fn status_agents() -> Value {
    LINKS.status_agents()
}

/// Accept session agents on `\\.\pipe\<instance>-agent`.
pub fn start_listener(inst: Instance) {
    let _ = std::thread::Builder::new().name("agent-listener".into()).spawn(move || listen(inst));
}

fn listen(inst: Instance) {
    let sec = match UserOnly::new() {
        Ok(s) => s,
        Err(e) => {
            crate::log!("agent listener: {e}");
            return;
        }
    };
    let name = inst.agent_pipe();
    loop {
        let p = match Pipe::server(&name, &sec, false) {
            Ok(p) => p,
            Err(e) => {
                crate::log!("agent pipe: {e}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        if p.accept().is_err() {
            continue;
        }
        let p = Arc::new(p);
        let inst = inst.clone();
        let _ = std::thread::Builder::new().name("agent-greet".into()).spawn(move || greet(&inst, p));
    }
}

/// The hidden desktop of a master: `cua-<instance>` in the user's window station.
pub fn hidden_desktop_name(inst: &Instance) -> String {
    format!("cua-{}", inst.name)
}

/// Which mode an agent from `session` on `desktop` serves: the child session's (real input), our
/// hidden desktop's (window messages; for tests, an agent in our own session instead), or None:
/// not admitted.
fn admission(inst: &Instance, session: u32, desktop: &str) -> Option<Isolate> {
    if crate::child::session_id() == Some(session) {
        return Some(Isolate::Child);
    }
    let ours = session == crate::win::current_session();
    if ours && desktop.eq_ignore_ascii_case(&hidden_desktop_name(inst)) {
        return Some(Isolate::Desktop);
    }
    if ours && std::env::var_os("CUA_AGENT_TEST").is_some() {
        return Some(Isolate::Desktop);
    }
    None
}

fn greet(inst: &Instance, p: Arc<Pipe>) {
    let pid = p.client_pid().unwrap_or(0);
    let me = std::env::current_exe().map(|m| m.to_string_lossy().into_owned()).unwrap_or_default();
    match pipe::process_path(pid) {
        Ok(path) if pipe::same_path(&path, &me) => {}
        other => {
            crate::log!("agent pipe: refused pid {pid} ({other:?}), not this executable");
            // Tell a hot-swapped `.old` agent to exit immediately so it releases its single-instance
            // mutex and the master can start the updated agent without waiting 90s.
            if let Ok(path) = &other
                && is_stale_binary_path(path)
            {
                let _ = p.write_all(b"{\"bye\":\"stale agent binary; exiting\"}\n");
            }
            return;
        }
    }
    // The agent sends nothing after its hello until it is welcomed, so this reader holds no more.
    let mut line = String::new();
    if BufReader::new(&*p).read_line(&mut line).is_err() {
        return;
    }
    let hello: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let session = hello["hello"]["session"].as_u64().unwrap_or(u64::MAX) as u32;
    let desktop = hello["hello"]["desktop"].as_str().unwrap_or("").to_string();
    let Some(mode) = admission(inst, session, &desktop) else {
        crate::log!("agent pid {pid} from session {session}, desktop {desktop:?} refused: not ours");
        let _ = p.write_all(b"{\"bye\":\"not an agent of this master\"}\n");
        return;
    };
    let link = Arc::new(Link::new(p, mode, session, pid));
    let welcome = format!("{}\n", json!({"welcome": {"real_input": link.real_input()}}));
    if link.pipe.write_all(welcome.as_bytes()).is_err() {
        return;
    }
    crate::log!("agent pid {pid} admitted from session {session} for isolate {} (real input: {})", mode.name(), link.real_input());
    let reader = link.clone();
    let _ = std::thread::Builder::new().name("agent-replies".into()).spawn(move || reader.read_replies());
    LINKS.admit(link);
}

/// Ask the child session's agent to log its session off; false when no such agent is connected.
pub fn shutdown() -> bool {
    LINKS.current(Isolate::Child).is_some_and(|l| l.call("logoff", Value::Null, Duration::from_secs(3)).is_ok())
}

/// Driver factory for `target isolate`: the agent driver of each mode.
pub fn session_factory(inst: Instance) -> IsolateFactory {
    Box::new(move |mode| {
        ensure_agent(&inst, mode)?;
        Ok(Arc::new(AgentDriver {
            inst: inst.clone(),
            mode,
            launched: Mutex::new(std::collections::HashSet::new()),
            action_notes: Mutex::new(std::collections::HashMap::new()),
        }) as Arc<dyn Driver>)
    })
}

fn ensure_agent(inst: &Instance, mode: Isolate) -> Result<Arc<Link>, String> {
    if let Some(l) = LINKS.current(mode)
        && (mode != Isolate::Child || crate::child::session_ready(l.session))
    {
        return Ok(l);
    }
    match mode {
        Isolate::Desktop if std::env::var_os("CUA_AGENT_TEST").is_some() => {
            spawn_here(inst)?;
            LINKS.wait(mode, Duration::from_secs(20)).ok_or_else(|| "the test agent did not connect".into())
        }
        Isolate::Desktop => {
            spawn_hidden(inst)?;
            LINKS
                .wait(mode, Duration::from_secs(20))
                .ok_or_else(|| "the agent on the hidden desktop did not connect; see the master log".to_string())
        }
        Isolate::Child => {
            let _life = crate::child::LIFECYCLE.lock().unwrap();
            if let Some(l) = LINKS.current(mode)
                && crate::child::session_ready(l.session)
            {
                return Ok(l);
            }
            crate::child::bring_up(inst, AGENT_START_TIMEOUT)?;
            let link = LINKS.wait(mode, AGENT_START_TIMEOUT).ok_or_else(|| {
                "the child session is up but its agent did not connect; see the master log (cua-mcp child status)".to_string()
            });
            crate::child_logon::forget_agent_task(inst);
            link
        }
    }
}

/// Start an agent on this master's hidden desktop.
fn spawn_hidden(inst: &Instance) -> Result<(), String> {
    let desktop = hidden_desktop_name(inst);
    crate::win::hidden_desktop(&desktop)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let cmd = format!(
        "\"{}\" session-agent --instance \"{}\" --hidden --data-dir \"{}\"",
        exe.display(),
        inst.name,
        crate::config::data_dir().display()
    );
    let pid = crate::win::spawn_on_desktop(&cmd, &desktop)?;
    crate::log!("agent pid {pid} started on desktop {desktop}");
    Ok(())
}

/// Test mode: an agent in this same session, without real input.
fn spawn_here(inst: &Instance) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .args(["session-agent", "--instance", &inst.name, "--test"])
        .creation_flags(0x0800_0000 | 0x0000_4000) // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("start the test agent: {e}"))
}

/// Whether an agent's window still exists. Without its agent it is gone only where the apps die
/// with the agent; an agent too busy to answer in time keeps it.
fn window_alive(link: Option<Arc<Link>>, handle: &str, timeout: Duration, dies_with_agent: bool) -> bool {
    let Some(l) = link else { return !dies_with_agent };
    match l.call("alive", json!({"h": handle}), timeout) {
        Ok(v) => v.as_bool().unwrap_or(true),
        Err(_) => l.alive() || !dies_with_agent,
    }
}

/// A hidden desktop's agent holds its apps in a kill-on-close job; the child session's apps and
/// the test agent's outlive their agent.
fn apps_die_with_agent(mode: Isolate) -> bool {
    mode == Isolate::Desktop && std::env::var_os("CUA_AGENT_TEST").is_none()
}

/// An agent of an older build (a child-session agent outlives a master restart) lacks newer methods.
fn unknown_method(err: &str, method: &str) -> bool {
    err == format!("{UNKNOWN_METHOD} '{method}'")
}

/// The request went out and no answer came: the agent may have acted on it.
fn unanswered(err: &str) -> bool {
    err == AGENT_DISCONNECTED || err.starts_with(NO_ANSWER)
}

/// The agent hashes its own frame; only the hash crosses the pipe, as a decimal string (a JSON
/// number may pass through an f64 and lose bits).
fn region_hash_call(link: &Link, handle: &str, region: Option<crate::vision::Region>) -> Result<u64, String> {
    match link.call("region_hash", json!({"h": handle, "region": region.map(|r| [r.x, r.y, r.w, r.h])}), CALL_TIMEOUT) {
        Ok(v) => v.as_str().and_then(|s| s.parse().ok()).ok_or_else(|| format!("session agent reply to region_hash: {v}")),
        Err(e) if unknown_method(&e, "region_hash") => Ok(crate::vision::region_hash(&capture_call(link, handle)?, region)),
        Err(e) => Err(e),
    }
}

fn perform_settle_call_with_note(link: &Link, handle: &str, action: &DAction, settle: Option<Duration>) -> Result<Option<String>, String> {
    let ms = settle.map(|t| t.as_millis() as u64);
    match link.call("perform_settle", json!({"h": handle, "action": action, "ms": ms}), CALL_TIMEOUT + settle.unwrap_or_default()) {
        Ok(v) => {
            crate::engine::count_app_wait(Duration::from_micros(v["waited_us"].as_u64().unwrap_or(0)));
            Ok(v["note"].as_str().map(str::to_string))
        }
        Err(e) if unknown_method(&e, "perform_settle") => {
            let note = perform_call_with_note(link, handle, action)?;
            if let Some(t) = settle {
                let t0 = Instant::now();
                settle_call(link, handle, t);
                crate::engine::count_app_wait(t0.elapsed());
            }
            Ok(note)
        }
        Err(e) if unanswered(&e) => Err(format!("{e}; the action may have run")),
        Err(e) => Err(e),
    }
}

/// Perform and settle in one round trip; the agent's settle time counts as the app's here.
#[cfg_attr(not(test), allow(dead_code))]
fn perform_settle_call(link: &Link, handle: &str, action: &DAction, settle: Option<Duration>) -> Result<(), String> {
    perform_settle_call_with_note(link, handle, action, settle).map(|_| ())
}

/// A batch of actions with their settles in one round trip; an older agent gets one call per
/// action. The agent's settle time counts as the app's here.
fn run_batch_call(link: &Link, handle: &str, items: &[crate::engine::BatchItem], snapshot: bool) -> crate::engine::BatchDone {
    let settles: Duration = items.iter().filter_map(|i| i.settle_ms).map(Duration::from_millis).sum();
    let failed = |e: String| crate::engine::BatchDone { failed: Some(e), ..crate::engine::BatchDone::default() };
    match link.call("run_batch", json!({"h": handle, "steps": items, "snap": snapshot}), CALL_TIMEOUT + settles) {
        Ok(v) => {
            crate::engine::count_app_wait(Duration::from_micros(v["waited_us"].as_u64().unwrap_or(0)));
            serde_json::from_value(v).unwrap_or_else(|e| failed(format!("session agent reply to run_batch: {e}; the actions may have run")))
        }
        Err(e) if unknown_method(&e, "run_batch") => crate::engine::run_batch_items(
            items,
            snapshot,
            |a, s| perform_settle_call(link, handle, a, s),
            || link.call("snapshot", json!({"h": handle, "all": false}), CALL_TIMEOUT).ok().and_then(|v| serde_json::from_value(v).ok()),
        ),
        Err(e) if unanswered(&e) => failed(format!("{e}; the actions may have run")),
        Err(e) => failed(e),
    }
}

fn perform_call_with_note(link: &Link, handle: &str, action: &DAction) -> Result<Option<String>, String> {
    link.call("perform", json!({"h": handle, "action": action}), CALL_TIMEOUT)
        .map(|v| v.get("note").and_then(Value::as_str).map(str::to_string))
}

/// A settle that fails is as good as one that timed out.
fn settle_call(link: &Link, handle: &str, timeout: Duration) {
    let _ = link.call("settle", json!({"h": handle, "ms": timeout.as_millis() as u64}), timeout + Duration::from_secs(30));
}

/// Window handles belong to the agent's session, so only the agent can tell whose process one is.
fn window_pid_call(link: &Link, handle: &str) -> Result<u32, String> {
    match link.call("window_pid", json!({"h": handle}), Duration::from_secs(5)) {
        Ok(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| format!("session agent reply to window_pid: {v}")),
        Err(e) if unknown_method(&e, "window_pid") => {
            Err("the session agent is an older build that cannot name the window's process; pass url=\"127.0.0.1:<port>\", or attach_cdp without target_id to find every app".into())
        }
        Err(e) => Err(e),
    }
}

/// The frame's BGRA pixels come raw after the reply line; an older agent sends them as PNG.
fn capture_call(link: &Link, handle: &str) -> Result<Frame, String> {
    match link.call_bytes("capture_raw", json!({"h": handle}), CALL_TIMEOUT) {
        Ok((v, bgra)) => raw_frame(&v, bgra),
        Err(e) if unknown_method(&e, "capture_raw") => png_capture_call(link, handle),
        Err(e) => Err(e),
    }
}

/// A `capture_raw` reply as a frame: rows of `w` pixels, 4 bytes each, no padding.
fn raw_frame(v: &Value, bgra: Vec<u8>) -> Result<Frame, String> {
    let side = |k: &str| v[k].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| format!("session agent reply to capture_raw: {v}"));
    let (width, height) = (side("w")?, side("h")?);
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4));
    if expected != Some(bgra.len() as u64) {
        return Err(format!("session agent sent {} bytes for a {width}x{height} frame", bgra.len()));
    }
    Ok(Frame { width, height, bgra })
}

fn png_capture_call(link: &Link, handle: &str) -> Result<Frame, String> {
    let v = link.call("capture", json!({"h": handle}), CALL_TIMEOUT)?;
    let png = base64::engine::general_purpose::STANDARD.decode(v["png"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
    crate::vision::decode_png(&png)
}

/// Forwards every call to the session agent; reconnects it when it is gone.
pub struct AgentDriver {
    inst: Instance,
    mode: Isolate,
    /// Windows started through `isolate`: kept here, so a restarted agent may still close them.
    launched: Mutex<std::collections::HashSet<String>>,
    /// Per-window action note returned by the isolated agent's last `perform` / `perform_settle`.
    action_notes: Mutex<std::collections::HashMap<String, String>>,
}

impl AgentDriver {
    fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T, String> {
        self.call_for(method, params, CALL_TIMEOUT)
    }

    fn call_for<T: DeserializeOwned>(&self, method: &str, params: Value, timeout: Duration) -> Result<T, String> {
        let link = ensure_agent(&self.inst, self.mode)?;
        let v = link.call(method, params, timeout)?;
        serde_json::from_value(v).map_err(|e| format!("session agent reply to {method}: {e}"))
    }

    /// Call the session agent only if it is already connected; never wakes or signs in a stopped
    /// child session or hidden desktop on read-only / cleanup calls (`list`, `take_note`, `forget`).
    fn call_if_connected<T: DeserializeOwned>(&self, method: &str, params: Value, timeout: Duration) -> Option<Result<T, String>> {
        let link = LINKS.current(self.mode)?;
        let v = match link.call(method, params, timeout) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        Some(serde_json::from_value(v).map_err(|e| format!("session agent reply to {method}: {e}")))
    }

    /// The agent's desktop driver calls its windows Window; here they are this mode's.
    fn session_target(&self, mut t: TargetInfo) -> TargetInfo {
        t.kind = Kind::Session(self.mode);
        t
    }
}

impl Driver for AgentDriver {
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        let Some(res) = self.call_if_connected::<Vec<TargetInfo>>("list", json!({"filter": filter}), Duration::from_secs(5)) else {
            return Ok(Vec::new());
        };
        Ok(res?.into_iter().map(|t| self.session_target(t)).collect())
    }

    fn launch(&self, app: &str, args: &str) -> Result<TargetInfo, String> {
        let t = self.call("launch", json!({"app": app, "args": args})).map(|t| self.session_target(t))?;
        self.launched.lock().unwrap().insert(t.handle.clone());
        Ok(t)
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        let ours = self.launched.lock().unwrap().contains(handle);
        if let Some(res) = self.call_if_connected::<Value>("close", json!({"h": handle, "ours": ours}), CALL_TIMEOUT) {
            res?;
        }
        self.launched.lock().unwrap().remove(handle);
        Ok(())
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        self.call("snapshot", json!({"h": handle, "all": all}))
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        self.call("text", json!({"h": handle}))
    }

    fn text_at(&self, handle: &str, at: &crate::engine::Pointer) -> Result<String, String> {
        let link = ensure_agent(&self.inst, self.mode)?;
        match link.call("text_at", json!({"h": handle, "at": at}), CALL_TIMEOUT) {
            Ok(v) => serde_json::from_value(v).map_err(|e| format!("session agent reply to text_at: {e}")),
            Err(e) if unknown_method(&e, "text_at") => self.text(handle),
            Err(e) => Err(e),
        }
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let link = ensure_agent(&self.inst, self.mode)?;
        let note = perform_call_with_note(&link, handle, action)?;
        if let Some(n) = note {
            self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.to_string(), n);
        }
        Ok(())
    }

    fn perform_and_settle(&self, handle: &str, action: &DAction, settle: Option<Duration>) -> Result<(), String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let link = ensure_agent(&self.inst, self.mode)?;
        let note = perform_settle_call_with_note(&link, handle, action, settle)?;
        if let Some(n) = note {
            self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.to_string(), n);
        }
        Ok(())
    }

    fn take_action_note(&self, handle: &str) -> Option<String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle)
    }

    fn perform_batch(&self, handle: &str, items: &[crate::engine::BatchItem], snapshot: bool) -> crate::engine::BatchDone {
        match ensure_agent(&self.inst, self.mode) {
            Ok(link) => run_batch_call(&link, handle, items, snapshot),
            Err(e) => crate::engine::BatchDone { failed: Some(e), ..crate::engine::BatchDone::default() },
        }
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let until = Instant::now() + timeout;
        loop {
            if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
            let slice = until.saturating_duration_since(Instant::now()).min(Duration::from_millis(250));
            let met: bool = self.call_for("wait", json!({"h": handle, "cond": cond, "ms": slice.as_millis() as u64}), slice + Duration::from_secs(5))?;
            if met || Instant::now() >= until { return Ok(met); }
        }
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        if let Ok(link) = ensure_agent(&self.inst, self.mode) {
            settle_call(&link, handle, timeout);
        }
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        self.call("fingerprint", json!({"h": handle}))
    }

    fn alive(&self, handle: &str) -> bool {
        window_alive(LINKS.current(self.mode), handle, Duration::from_secs(5), apps_die_with_agent(self.mode))
    }

    fn window_pid(&self, handle: &str) -> Result<u32, String> {
        window_pid_call(&*LINKS.current(self.mode).ok_or("the isolated session is not running")?, handle)
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let link = ensure_agent(&self.inst, self.mode)?;
        capture_call(&link, handle)
    }

    fn region_hash(&self, handle: &str, region: Option<crate::vision::Region>) -> Result<u64, String> {
        let link = ensure_agent(&self.inst, self.mode)?;
        region_hash_call(&link, handle, region)
    }

    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        self.call("locator", json!({"h": handle, "key": key})).ok().flatten()
    }

    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        self.call("find", json!({"h": handle, "locator": locator}))
    }

    fn take_note(&self, handle: &str) -> Option<String> {
        self.call_if_connected("take_note", json!({"h": handle}), Duration::from_secs(2))?.ok().flatten()
    }

    fn forget(&self, handle: &str) {
        self.launched.lock().unwrap().remove(handle);
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let _ = self.call_if_connected::<Value>("forget", json!({"h": handle}), Duration::from_secs(2));
    }

    fn clipboard_get(&self) -> Result<String, String> {
        self.call("clipboard_get", Value::Null)
    }

    fn clipboard_set(&self, text: &str) -> Result<(), String> {
        self.call::<Value>("clipboard_set", json!({"text": text})).map(|_| ())
    }

    fn resize(&self, handle: &str, spec: &crate::engine::ResizeSpec) -> Result<(), String> {
        self.call::<Value>("resize", json!({"h": handle, "spec": spec})).map(|_| ())
    }
}

// ---------------- agent side ----------------

/// `cua-mcp session-agent`: connect to the master and serve its desktop-driver calls until it goes
/// away, then wait for the next master.
/// Where an agent runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentMode {
    /// In the child session (started by its logon), real keyboard and mouse.
    Child,
    /// On the master's hidden desktop; leaves with the master, and so do the apps it started.
    Hidden,
    /// In the master's own session, for tests.
    Test,
}

pub fn run_agent(inst: &Instance, mode: AgentMode) -> i32 {
    crate::log::init("agent");
    // Outside a Remote Desktop session (a RunOnce entry consumed by a normal logon) there is
    // nothing to serve.
    if mode == AgentMode::Child && unsafe { windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_REMOTESESSION) } == 0 {
        crate::log!("agent: not in a remote (child) session; exiting");
        return 0;
    }
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let Some(instance_guard) = single_instance(inst) else {
        crate::log!("agent: another agent runs in this session");
        return 0;
    };
    let session = crate::win::current_session();
    crate::log!("agent pid {} started in session {session} on desktop {}", std::process::id(), crate::win::thread_desktop());
    if mode == AgentMode::Child {
        crate::vision::capture::allow_screen();
    }
    // A hidden-desktop agent sits in a kill-on-close job whose only handle it holds: the apps it
    // starts, and all they start, are born in the job and end with the agent, which ends with its
    // master.
    if mode == AgentMode::Hidden {
        let cfg = crate::config::Config::load();
        crate::workers::POOL.set_base_limit(cfg.workers_limit);
        crate::workers::POOL.set_game_cap(crate::hud::resource_cap_reason(&cfg.games).is_some());
        let games = cfg.games.clone();
        let cfg_path = crate::config::data_dir_path().join("config.json");
        let _ = std::thread::Builder::new().name("agent-guard".into()).spawn(move || {
            let mut last_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
            loop {
                std::thread::sleep(Duration::from_secs(2));
                crate::workers::POOL.set_game_cap(crate::hud::resource_cap_reason(&games).is_some());
                let cur = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
                if cur != last_mtime {
                    last_mtime = cur;
                    let lim = crate::config::effective_workers_limit_from_disk(&crate::config::data_dir_path());
                    crate::workers::POOL.set_base_limit(lim);
                }
            }
        });
    }
    if mode == AgentMode::Hidden
        && let Err(e) = crate::win::kill_on_close_job().and_then(crate::win::join_job)
    {
        crate::log!("agent: {e}");
    }
    let mut idle_since = Instant::now();
    loop {
        match Pipe::connect(&inst.agent_pipe(), Duration::from_secs(5)) {
            Ok(p) => {
                match serve(p, session) {
                    Served::Refused => return 0,
                    Served::Upgrade(new_exe) => {
                        drop(instance_guard);
                        if mode == AgentMode::Child {
                            spawn_upgraded_child_agent(&new_exe, inst);
                        }
                        return 0;
                    }
                    // The hidden desktop belongs to that master: leave with it (and take the apps).
                    Served::Ended if mode == AgentMode::Hidden => return 0,
                    Served::Ended => {}
                }
                idle_since = Instant::now();
            }
            Err(_) => {
                // The child session lives as long as the user's session; give up after a day alone.
                if idle_since.elapsed() > Duration::from_secs(24 * 3600) {
                    return 0;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

fn single_instance(inst: &Instance) -> Option<SingleInstanceGuard> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    let name = windows::core::HSTRING::from(format!(r"Local\{}-agent", inst.name));
    match unsafe { CreateMutexW(None, true, &name) } {
        Ok(h) if (unsafe { GetLastError() }) != ERROR_ALREADY_EXISTS => Some(SingleInstanceGuard(h)),
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            None
        }
        Err(_) => None,
    }
}

fn is_stale_binary_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains(".old") || lower.contains(".prev") || (!path.is_empty() && !std::path::Path::new(path).exists())
}

fn upgrade_target(me: &str, server: Option<&str>) -> Option<std::path::PathBuf> {
    let s = server?.trim();
    if s.is_empty() || !is_stale_binary_path(me) || pipe::same_path(s, me) {
        return None;
    }
    let (me_dir, srv_path) = (std::path::Path::new(me).parent()?, std::path::Path::new(s));
    let srv_dir = srv_path.parent()?;
    if !pipe::same_path(&me_dir.to_string_lossy(), &srv_dir.to_string_lossy()) || !srv_path.is_file() {
        return None;
    }
    Some(srv_path.to_path_buf())
}

fn spawn_upgraded_child_agent(new_exe: &std::path::Path, inst: &Instance) {
    use std::os::windows::process::CommandExt;
    let data = crate::config::data_dir();
    match std::process::Command::new(new_exe)
        .args(["session-agent", "--instance", &inst.name, "--data-dir", &data.to_string_lossy()])
        .creation_flags(0x0800_0000 | 0x0000_4000) // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        .spawn()
    {
        Ok(child) => crate::log!("agent: handed child session off to upgraded {} (pid {})", new_exe.display(), child.id()),
        Err(e) => crate::log!("agent: failed to start upgraded {}: {e}", new_exe.display()),
    }
}

/// Log off the current child RDP session from inside it, escalating from `EWX_FORCEIFHUNG` to
/// `EWX_FORCE` if an unsaved window in the headless child session blocks graceful sign-out.
/// Refuses to run in the physical console session (`SM_REMOTESESSION == 0` or active console ID).
pub fn logoff_child_session_here(expected_session: Option<u32>) -> i32 {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows::Win32::System::Shutdown::{EWX_FORCE, EWX_FORCEIFHUNG, EWX_LOGOFF, ExitWindowsEx, SHUTDOWN_REASON};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
    let cur = crate::win::current_session();
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    let is_remote = unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0;
    if !is_remote || cur == 0 || cur == console || expected_session.is_some_and(|exp| exp != cur) {
        crate::log!(
            "agent: refusing child logoff in session {cur} (remote={is_remote}, console={console}, expected={expected_session:?})"
        );
        return 1;
    }
    unsafe {
        let _ = ExitWindowsEx(EWX_LOGOFF | EWX_FORCEIFHUNG, SHUTDOWN_REASON(0));
    }
    std::thread::sleep(Duration::from_millis(1_500));
    unsafe {
        let _ = ExitWindowsEx(EWX_LOGOFF | EWX_FORCE, SHUTDOWN_REASON(0));
    }
    0
}

enum Served {
    Refused,
    Upgrade(std::path::PathBuf),
    Ended,
}

fn serve(p: Pipe, session: u32) -> Served {
    // Prefer QueryFullProcessImageNameW over std::env::current_exe() (GetModuleFileNameW), which
    // caches the pre-rename path on Windows and misses hot-swapped `.old.*` upgrades.
    let me = pipe::process_path(std::process::id())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::current_exe().ok().map(|m| m.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let server = p.server_pid().ok().and_then(|pid| pipe::process_path(pid).ok());
    if !server.as_deref().is_some_and(|s| pipe::same_path(s, &me)) {
        crate::log!("agent: pipe server is {server:?}, not this executable ({me})");
        if let Some(up) = upgrade_target(&me, server.as_deref()) {
            return Served::Upgrade(up);
        }
        if is_stale_binary_path(&me) {
            return Served::Refused;
        }
        return Served::Ended;
    }
    let hello = format!(
        "{}\n",
        json!({"hello": {"session": session, "desktop": crate::win::thread_desktop(), "pid": std::process::id(), "ver": env!("CARGO_PKG_VERSION")}})
    );
    if p.write_all(hello.as_bytes()).is_err() {
        return Served::Ended;
    }
    let p = Arc::new(p);
    let mut reader = BufReader::with_capacity(1 << 16, &*p);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return Served::Ended;
    }
    let reply: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    if let Some(bye) = reply.get("bye").and_then(Value::as_str) {
        crate::log!("agent: master refused: {bye}");
        if bye.contains("stale agent binary")
            && let Some(up) = upgrade_target(&me, server.as_deref())
        {
            return Served::Upgrade(up);
        }
        return Served::Refused;
    }
    let real_input = reply["welcome"]["real_input"].as_bool().unwrap_or(false);
    let driver = match if real_input { crate::desktop::DesktopDriver::with_real_input() } else { crate::desktop::DesktopDriver::new() } {
        Ok(d) => Arc::new(d),
        Err(e) => {
            crate::log!("agent: desktop driver: {e}");
            return Served::Ended;
        }
    };
    crate::log!("agent: serving (real input: {real_input})");
    let write = Arc::new(Mutex::new(()));
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let req_id = req["id"].clone();
        let (d, out, w) = (driver.clone(), p.clone(), write.clone());
        // Control calls answer at once, even while every slot runs a driver call.
        let control = matches!(req["m"].as_str(), Some("ping" | "logoff" | "alive"));
        let call = move || {
            let bytes = answer_catching(&*d, &req, |m, p| handle(&d, m, p));
            send_reply(&out, &w, &bytes);
        };
        if control {
            call();
        } else if let Err(e) = crate::workers::POOL.spawn("agent-call", call) {
            crate::log!("agent: no thread for a call: {e}");
            let err_bytes = reply_line(req_id, Err(format!("agent worker pool error: {e}"))).into_bytes();
            send_reply(&p, &write, &err_bytes);
        }
    }
    crate::log!("agent: master went away");
    Served::Ended
}

fn send_reply(out: &Pipe, write: &Mutex<()>, bytes: &[u8]) {
    let _g = write.lock().unwrap();
    if out.write_all(bytes).is_err() {
        out.close_now();
    }
}

fn answer_catching(d: &dyn Driver, req: &Value, dispatch: impl FnOnce(&str, &Value) -> Result<Value, String>) -> Vec<u8> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(d, req, dispatch))) {
        Ok(bytes) => bytes,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            reply_line(req["id"].clone(), Err(format!("agent call panicked: {msg}"))).into_bytes()
        }
    }
}

fn arg<T: DeserializeOwned>(p: &Value, k: &str) -> Result<T, String> {
    serde_json::from_value(p[k].clone()).map_err(|e| format!("bad {k}: {e}"))
}

fn target_handle(p: &Value) -> Result<&str, String> {
    p["h"].as_str().ok_or_else(|| "no target handle".to_string())
}

/// One reply line on the agent's pipe.
fn reply_line(id: Value, res: Result<Value, String>) -> String {
    let reply = match res {
        Ok(v) => json!({"id": id, "ok": v}),
        Err(e) => json!({"id": id, "err": e}),
    };
    format!("{reply}\n")
}

/// The bytes that answer one request: a reply line, and after a `capture_raw` reply the frame's
/// BGRA pixels raw (`bin` of them); every other method goes to `dispatch`.
fn answer(d: &dyn Driver, req: &Value, dispatch: impl FnOnce(&str, &Value) -> Result<Value, String>) -> Vec<u8> {
    let (id, m, p) = (req["id"].clone(), req["m"].as_str().unwrap_or(""), &req["p"]);
    if m != "capture_raw" {
        return reply_line(id, dispatch(m, p)).into_bytes();
    }
    match target_handle(p).and_then(|h| d.capture(h)) {
        Ok(f) => {
            let mut out = format!("{}\n", json!({"id": id, "ok": {"w": f.width, "h": f.height}, "bin": f.bgra.len()})).into_bytes();
            out.extend_from_slice(&f.bgra);
            out
        }
        Err(e) => reply_line(id, Err(e)).into_bytes(),
    }
}

/// The agent's own calls; the rest are calls on its desktop driver.
fn handle(d: &crate::desktop::DesktopDriver, m: &str, p: &Value) -> Result<Value, String> {
    match m {
        "ping" => Ok(json!("pong")),
        "close" => {
            let h = target_handle(p)?;
            if p["ours"].as_bool() == Some(true) {
                d.adopt(h);
            }
            d.close(h).map(|_| Value::Null)
        }
        "logoff" => {
            crate::log!("agent: logging the child session off");
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                let _ = logoff_child_session_here(None);
            });
            Ok(Value::Null)
        }
        _ => handle_driver(d, m, p),
    }
}

/// A Driver call off the wire: decode its arguments, run it, encode its result.
fn handle_driver(d: &dyn Driver, m: &str, p: &Value) -> Result<Value, String> {
    let h = || target_handle(p);
    let ms = |k: &str| Duration::from_millis(p[k].as_u64().unwrap_or(10_000));
    let val = |v: Result<Value, serde_json::Error>| v.map_err(|e| e.to_string());
    match m {
        "alive" => Ok(json!(d.alive(h()?))),
        "window_pid" => Ok(json!(d.window_pid(h()?)?)),
        "list" => val(serde_json::to_value(d.list(p["filter"].as_str())?)),
        "launch" => val(serde_json::to_value(d.launch(p["app"].as_str().unwrap_or(""), p["args"].as_str().unwrap_or(""))?)),
        "snapshot" => val(serde_json::to_value(d.snapshot(h()?, p["all"].as_bool().unwrap_or(false))?)),
        "text" => Ok(json!(d.text(h()?)?)),
        "text_at" => Ok(json!(d.text_at(h()?, &arg::<crate::engine::Pointer>(p, "at")?)?)),
        "perform" => {
            let handle = h()?;
            d.perform(handle, &arg::<DAction>(p, "action")?)?;
            Ok(d.take_action_note(handle).map_or(Value::Null, |n| json!({"note": n})))
        }
        "wait" => Ok(json!(d.wait(h()?, &arg::<DCond>(p, "cond")?, ms("ms"))?)),
        "perform_settle" => {
            let handle = h()?;
            let settle = p["ms"].as_u64().map(Duration::from_millis);
            let waited = crate::engine::app_waited();
            d.perform_and_settle(handle, &arg::<DAction>(p, "action")?, settle)?;
            let mut rep = json!({"waited_us": crate::engine::app_waited().saturating_sub(waited).as_micros() as u64});
            if let Some(n) = d.take_action_note(handle) {
                rep["note"] = json!(n);
            }
            Ok(rep)
        }
        "run_batch" => {
            let waited = crate::engine::app_waited();
            let out = d.perform_batch(h()?, &arg::<Vec<crate::engine::BatchItem>>(p, "steps")?, p["snap"].as_bool().unwrap_or(false));
            let mut v = serde_json::to_value(out).map_err(|e| e.to_string())?;
            v["waited_us"] = json!(crate::engine::app_waited().saturating_sub(waited).as_micros() as u64);
            Ok(v)
        }
        "settle" => {
            d.settle(h()?, ms("ms"));
            Ok(Value::Null)
        }
        "fingerprint" => Ok(json!(d.fingerprint(h()?)?)),
        "capture" => {
            let f = d.capture(h()?)?;
            let png = crate::vision::encode_png(&f)?;
            Ok(json!({"w": f.width, "h": f.height, "png": base64::engine::general_purpose::STANDARD.encode(png)}))
        }
        "region_hash" => {
            let region = arg::<Option<[u32; 4]>>(p, "region")?.map(|[x, y, w, h]| crate::vision::Region { x, y, w, h });
            Ok(json!(d.region_hash(h()?, region)?.to_string()))
        }
        "locator" => Ok(json!(d.locator(h()?, p["key"].as_str().unwrap_or("")))),
        "find" => Ok(json!(d.find(h()?, p["locator"].as_str().unwrap_or(""))?)),
        "take_note" => Ok(json!(d.take_note(h()?))),
        "forget" => {
            d.forget(h()?);
            Ok(Value::Null)
        }
        "clipboard_get" => Ok(json!(d.clipboard_get()?)),
        "clipboard_set" => d.clipboard_set(p["text"].as_str().unwrap_or("")).map(|_| Value::Null),
        "resize" => d.resize(h()?, &arg::<crate::engine::ResizeSpec>(p, "spec")?).map(|_| Value::Null),
        other => Err(format!("{UNKNOWN_METHOD} '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Flags, RawElement, Rect, Role};
    use crate::steps::{Button, Chord};

    #[test]
    fn driver_values_survive_the_wire() {
        let actions = vec![
            DAction::Click {
                at: crate::engine::Pointer::Pixel(10.5, 20.0),
                button: Button::Right,
                count: 2,
                mods: crate::steps::Mods { ctrl: true, ..Default::default() },
                warp: true,
            },
            DAction::Hover {
                at: crate::engine::Pointer::Pixel(12.0, 14.0),
                warp: true,
            },
            DAction::Drag {
                from: crate::engine::Pointer::Pixel(10.0, 20.0),
                to: crate::engine::Pointer::Pixel(90.0, 80.0),
                button: Button::Left,
                mods: crate::steps::Mods::default(),
                duration_ms: Some(300),
                human: false,
                relative: false,
                path: Vec::new(),
                warp: true,
            },
            DAction::MouseDown { at: crate::engine::Pointer::Pixel(5.0, 6.0), button: Button::Back, mods: crate::steps::Mods::default(), warp: false },
            DAction::MouseUp { at: crate::engine::Pointer::Pixel(15.0, 16.0), button: Button::Forward, mods: crate::steps::Mods::default(), warp: false },
            DAction::Key { chord: Chord::parse("Ctrl+S").unwrap() },
            DAction::KeyDown { chord: Chord::parse("ShiftLeft").unwrap() },
            DAction::KeyUp { chord: Chord::parse("ShiftLeft").unwrap() },
            DAction::Type { into: Some("k1".into()), text: "héllo\n".into(), keystrokes: true, clear: false },
            DAction::Wheel { at: Some(crate::engine::Pointer::Pixel(100.0, 200.0)), dx: 0.0, dy: 300.0, mods: crate::steps::Mods { ctrl: true, ..Default::default() } },
        ];
        for a in actions {
            let back: DAction = serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
            assert_eq!(back, a);
        }
        let snap = RawSnapshot {
            title: "T".into(),
            elements: vec![RawElement {
                key: "k".into(),
                role: Role::Button,
                name: "Add".into(),
                value: None,
                flags: Flags(3),
                rect: Rect { x: 1.0, y: 2.0, w: 3.0, h: 4.0 },
                locator: Some("aid=x".into()),
            }],
            ..RawSnapshot::default()
        };
        let back: RawSnapshot = serde_json::from_value(serde_json::to_value(&snap).unwrap()).unwrap();
        assert_eq!(back, snap);
        let cond = DCond::Value("k".into(), "v".into());
        assert_eq!(serde_json::from_value::<DCond>(serde_json::to_value(&cond).unwrap()).unwrap(), cond);
    }

    /// A link over a pipe of its own; nothing is ever sent on it.
    fn link(mode: Isolate, pid: u32) -> Arc<Link> {
        static N: AtomicU64 = AtomicU64::new(0);
        let name = format!(r"\\.\pipe\cua-links-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst));
        let pipe = Pipe::server(&name, &UserOnly::new().unwrap(), false).unwrap();
        Arc::new(Link::new(Arc::new(pipe), mode, 100 + pid, pid))
    }

    fn pid(l: Option<Arc<Link>>) -> Option<u32> {
        l.map(|l| l.pid)
    }

    #[test]
    fn an_agent_of_each_mode_is_kept_side_by_side() {
        let links = Links::new();
        links.admit(link(Isolate::Desktop, 1));
        links.admit(link(Isolate::Child, 2));
        assert_eq!((pid(links.current(Isolate::Desktop)), pid(links.current(Isolate::Child))), (Some(1), Some(2)));
        links.admit(link(Isolate::Desktop, 3));
        assert_eq!((pid(links.current(Isolate::Desktop)), pid(links.current(Isolate::Child))), (Some(3), Some(2)), "a new agent replaces only its own mode's");
        links.current(Isolate::Child).unwrap().mark_dead();
        assert_eq!(pid(links.current(Isolate::Child)), None, "a disconnected agent is not current");
        assert_eq!(pid(links.current(Isolate::Desktop)), Some(3));
    }

    #[test]
    fn waiting_for_an_agent_is_not_answered_by_the_other_mode() {
        let links = Arc::new(Links::new());
        assert_eq!(pid(links.wait(Isolate::Child, Duration::from_millis(20))), None);
        let waiter = {
            let links = links.clone();
            std::thread::spawn(move || pid(links.wait(Isolate::Child, Duration::from_secs(5))))
        };
        links.admit(link(Isolate::Desktop, 5));
        std::thread::sleep(Duration::from_millis(50));
        links.admit(link(Isolate::Child, 6));
        assert_eq!(waiter.join().unwrap(), Some(6));
        assert_eq!(pid(links.wait(Isolate::Desktop, Duration::ZERO)), Some(5));
    }

    #[test]
    fn status_shows_the_child_agent_first_and_each_mode_apart() {
        let links = Links::new();
        assert_eq!((links.status_agent(), links.status_agents()), (Value::Null, json!({"desktop": null, "child": null})));
        links.admit(link(Isolate::Desktop, 11));
        let desk = json!({"pid": 11, "session": 111, "real_input": false});
        assert_eq!((links.status_agent(), links.status_agents()), (desk.clone(), json!({"desktop": desk, "child": null})));
        links.admit(link(Isolate::Child, 22));
        let child = json!({"pid": 22, "session": 122, "real_input": true});
        assert_eq!((links.status_agent(), links.status_agents()), (child.clone(), json!({"desktop": desk, "child": child})));
    }

    #[test]
    fn an_isolated_window_is_gone_with_its_agent_and_kept_while_the_agent_is_busy() {
        let t = Duration::from_millis(50);
        assert!(!window_alive(None, "h", t, true), "no agent, and its apps died with it");
        assert!(window_alive(None, "h", t, false), "no agent, but its apps outlive it (child session)");
        let busy = link(Isolate::Desktop, 31);
        assert!(window_alive(Some(busy.clone()), "h", t, true), "no answer in time: it may still be there");
        busy.mark_dead();
        assert!(!window_alive(Some(busy.clone()), "h", t, true), "its agent disconnected and took its apps along");
        assert!(window_alive(Some(busy), "h", t, false));
        assert!(apps_die_with_agent(Isolate::Desktop) != std::env::var_os("CUA_AGENT_TEST").is_some());
        assert!(!apps_die_with_agent(Isolate::Child));
    }

    #[test]
    fn admission_tells_the_two_modes_apart() {
        let inst = Instance { name: "cua-admission-test".into() };
        let ours = crate::win::current_session();
        assert_eq!(admission(&inst, ours, "CUA-cua-admission-test"), Some(Isolate::Desktop));
        assert_eq!(admission(&inst, u32::MAX - 1, "cua-cua-admission-test"), None, "a desktop of that name in another session");
        if let Some(child) = crate::child::session_id() {
            assert_eq!(admission(&inst, child, "Default"), Some(Isolate::Child));
        }
    }

    /// A window whose frame and actions an agent serves; it logs what it was asked to do.
    struct Painted {
        frame: Frame,
        log: Mutex<Vec<String>>,
    }

    impl Driver for Painted {
        fn list(&self, _: Option<&str>) -> Result<Vec<TargetInfo>, String> {
            Ok(Vec::new())
        }
        fn close(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn snapshot(&self, _: &str, _: bool) -> Result<RawSnapshot, String> {
            Ok(RawSnapshot::default())
        }
        fn text(&self, _: &str) -> Result<String, String> {
            Ok("full window".into())
        }
        fn text_at(&self, _: &str, at: &crate::engine::Pointer) -> Result<String, String> {
            Ok(format!("pane:{at:?}"))
        }
        fn perform(&self, h: &str, a: &DAction) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("perform {h}"));
            match a {
                DAction::Click { .. } => Err("element is gone".into()),
                _ => Ok(()),
            }
        }
        fn take_action_note(&self, _: &str) -> Option<String> {
            Some("scroll: y 80%->50%".into())
        }
        fn wait(&self, _: &str, _: &DCond, _: Duration) -> Result<bool, String> {
            Ok(true)
        }
        fn settle(&self, h: &str, t: Duration) {
            std::thread::sleep(Duration::from_millis(30));
            self.log.lock().unwrap().push(format!("settle {h} {}", t.as_millis()));
        }
        fn fingerprint(&self, _: &str) -> Result<String, String> {
            Ok(String::new())
        }
        fn capture(&self, _: &str) -> Result<Frame, String> {
            Ok(self.frame.clone())
        }
        fn window_pid(&self, h: &str) -> Result<u32, String> {
            if h == "w1" { Ok(4242) } else { Err("window is gone".into()) }
        }
    }

    /// A master's link to an agent serving `d` at the other end of a pipe of its own.
    fn wired(d: Arc<Painted>) -> Arc<Link> {
        wired_with(d, handle_driver)
    }

    /// An agent of an older build: it knows neither `region_hash` nor `perform_settle` nor `window_pid`.
    fn older_agent(d: &dyn Driver, m: &str, p: &Value) -> Result<Value, String> {
        match m {
            "region_hash" | "perform_settle" | "window_pid" => Err(format!("unknown agent method '{m}'")),
            _ => handle_driver(d, m, p),
        }
    }

    /// What a test agent returns to hang up instead of answering.
    const HANG_UP: &str = "\0hang up";

    /// An agent that dies while it settles: the action has run, the reply never comes.
    fn dying_agent(d: &dyn Driver, m: &str, p: &Value) -> Result<Value, String> {
        if m == "perform_settle" {
            d.perform(target_handle(p)?, &arg::<DAction>(p, "action")?)?;
            return Err(HANG_UP.into());
        }
        handle_driver(d, m, p)
    }

    fn wired_with(d: Arc<Painted>, serve: fn(&dyn Driver, &str, &Value) -> Result<Value, String>) -> Arc<Link> {
        wire(d, move |d, req| {
            let mut hang_up = false;
            let out = answer(d, req, |m, p| {
                let res = serve(d, m, p);
                hang_up = res.as_ref().err().is_some_and(|e| e == HANG_UP);
                res
            });
            (!hang_up).then_some(out)
        })
    }

    /// An agent of an older build: JSON lines only, no `capture_raw`, `region_hash` or `perform_settle`.
    fn wired_old(d: Arc<Painted>) -> Arc<Link> {
        wire(d, |d, req| {
            let m = req["m"].as_str().unwrap_or("");
            let res = if m == "capture_raw" { Err(format!("unknown agent method '{m}'")) } else { older_agent(d, m, &req["p"]) };
            Some(reply_line(req["id"].clone(), res).into_bytes())
        })
    }

    /// A link to a test agent that answers each request with the bytes `agent` returns; None hangs up.
    fn wire(d: Arc<Painted>, agent: impl Fn(&dyn Driver, &Value) -> Option<Vec<u8>> + Send + 'static) -> Arc<Link> {
        static N: AtomicU64 = AtomicU64::new(0);
        let name = format!(r"\\.\pipe\cua-wire-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst));
        let server = Pipe::server(&name, &UserOnly::new().unwrap(), false).unwrap();
        let client = Pipe::connect(&name, Duration::from_secs(5)).unwrap();
        server.accept().unwrap();
        let link = Arc::new(Link::new(Arc::new(server), Isolate::Desktop, 0, 0));
        let reader = link.clone();
        std::thread::spawn(move || reader.read_replies());
        std::thread::spawn(move || {
            let mut r = BufReader::new(&client);
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                let Some(out) = agent(d.as_ref(), &req) else {
                    client.close_now();
                    break;
                };
                if client.write_all(&out).is_err() {
                    break;
                }
                line.clear();
            }
        });
        link
    }

    /// A 7x3 frame (odd width, unequal sides) whose bytes hold newlines and braces.
    fn odd_frame() -> Frame {
        Frame { width: 7, height: 3, bgra: (0..7 * 3 * 4u32).map(|i| [b'\n', b'}', (i * 13 % 251) as u8][i as usize % 3]).collect() }
    }

    fn painted(frame: Frame) -> Arc<Painted> {
        Arc::new(Painted { frame, log: Mutex::new(Vec::new()) })
    }

    #[test]
    fn a_frame_crosses_the_pipe_raw_and_whole() {
        let frame = odd_frame();
        let link = wired(painted(frame.clone()));
        let (v, bgra) = link.call_bytes("capture_raw", json!({"h": "w1"}), CALL_TIMEOUT).unwrap();
        assert_eq!((v, bgra.len()), (json!({"w": 7, "h": 3}), 7 * 3 * 4), "the pixels follow the reply line raw: no PNG, no base64");
        assert_eq!(capture_call(&link, "w1"), Ok(frame.clone()));
        let wait = link.call("wait", json!({"h": "w1", "cond": DCond::Text("x".into()), "ms": 10}), CALL_TIMEOUT);
        assert_eq!(wait, Ok(json!(true)), "the reply after the pixels is read whole");
        assert_eq!(capture_call(&link, "w1"), Ok(frame));
        link.pipe.close_now();
    }

    #[test]
    fn the_agent_names_the_process_of_its_window_and_an_older_one_is_told_apart() {
        let link = wired(painted(odd_frame()));
        assert_eq!(window_pid_call(&link, "w1"), Ok(4242));
        assert_eq!(window_pid_call(&link, "w2"), Err("window is gone".into()));
        link.pipe.close_now();
        let old = wired_old(painted(odd_frame()));
        let err = window_pid_call(&old, "w1").unwrap_err();
        assert!(err.contains("older build") && err.contains("127.0.0.1:<port>"), "{err}");
        old.pipe.close_now();
    }

    #[test]
    fn an_older_agent_still_sends_its_frame_as_png() {
        let frame = odd_frame();
        let link = wired_old(painted(frame.clone()));
        assert_eq!(capture_call(&link, "w1"), Ok(frame.clone()));
        assert_eq!(region_hash_call(&link, "w1", None), Ok(crate::vision::region_hash(&frame, None)));
        link.pipe.close_now();
    }

    #[test]
    fn raw_pixels_that_do_not_fill_the_frame_are_refused_and_the_link_reads_on() {
        let link = wire(painted(odd_frame()), |d, req| match req["m"].as_str() {
            Some("capture_raw") => {
                let mut out = format!("{}\n", json!({"id": req["id"], "ok": {"w": 7, "h": 3}, "bin": 4})).into_bytes();
                out.extend_from_slice(b"\n\n}}");
                Some(out)
            }
            _ => Some(answer(d, req, |m, p| handle_driver(d, m, p))),
        });
        let err = capture_call(&link, "w1").unwrap_err();
        assert!(err.contains("7x3") && err.contains("4 bytes"), "{err}");
        assert_eq!(link.call("ping_driver_list", Value::Null, CALL_TIMEOUT), Err("unknown agent method 'ping_driver_list'".into()));
        link.pipe.close_now();
    }

    #[test]
    fn a_frame_hash_and_a_settled_action_cross_the_pipe_in_one_call_each() {
        let frame = Frame { width: 8, height: 8, bgra: (0..8 * 8 * 4).map(|i| (i * 7 % 251) as u8).collect() };
        let painted = Arc::new(Painted { frame: frame.clone(), log: Mutex::new(Vec::new()) });
        let link = wired(painted.clone());
        let region = crate::vision::Region { x: 2, y: 1, w: 4, h: 5 };

        let whole = region_hash_call(&link, "w1", None).unwrap();
        assert_eq!(whole, crate::vision::region_hash(&frame, None));
        assert!(whole > 1 << 53, "a hash past f64's exact range: {whole}");
        assert_eq!(region_hash_call(&link, "w1", Some(region)).unwrap(), crate::vision::region_hash(&frame, Some(region)));

        let tab = DAction::Key { chord: Chord::parse("Tab").unwrap() };
        let waited = crate::engine::app_waited();
        perform_settle_call(&link, "w1", &tab, Some(Duration::from_millis(250))).unwrap();
        assert!(crate::engine::app_waited() - waited >= Duration::from_millis(30), "the agent's settle counts as the app's time");
        perform_settle_call(&link, "w1", &tab, None).unwrap();
        let click = DAction::Click { at: crate::engine::Pointer::Pixel(1.0, 1.0), button: Button::Left, count: 1, mods: crate::steps::Mods::default(), warp: false };
        assert_eq!(perform_settle_call(&link, "w1", &click, Some(Duration::from_millis(250))), Err("element is gone".into()));
        assert_eq!(*painted.log.lock().unwrap(), ["perform w1", "settle w1 250", "perform w1", "perform w1"], "no settle without one or after a failure");
        link.pipe.close_now();
    }

    #[test]
    fn an_older_agent_still_hashes_frames_and_settles_actions() {
        let frame = Frame { width: 8, height: 8, bgra: (0..8 * 8 * 4).map(|i| (i * 5 % 251) as u8).collect() };
        let painted = Arc::new(Painted { frame: frame.clone(), log: Mutex::new(Vec::new()) });
        let link = wired_with(painted.clone(), older_agent);
        let region = crate::vision::Region { x: 1, y: 2, w: 3, h: 4 };
        assert_eq!(region_hash_call(&link, "w1", Some(region)), Ok(crate::vision::region_hash(&frame, Some(region))));
        let tab = DAction::Key { chord: Chord::parse("Tab").unwrap() };
        let waited = crate::engine::app_waited();
        assert_eq!(perform_settle_call(&link, "w1", &tab, Some(Duration::from_millis(250))), Ok(()));
        assert!(crate::engine::app_waited() - waited >= Duration::from_millis(30), "the settle counts as the app's time");
        assert_eq!(*painted.log.lock().unwrap(), ["perform w1", "settle w1 250"]);
        link.pipe.close_now();
    }

    #[test]
    fn an_agent_lost_after_the_request_says_the_action_may_have_run() {
        let painted = Arc::new(Painted { frame: Frame { width: 1, height: 1, bgra: vec![0; 4] }, log: Mutex::new(Vec::new()) });
        let link = wired_with(painted.clone(), dying_agent);
        let tab = DAction::Key { chord: Chord::parse("Tab").unwrap() };
        let err = perform_settle_call(&link, "w1", &tab, Some(Duration::from_millis(250))).unwrap_err();
        assert!(err.contains("may have run"), "{err}");
        assert_eq!(*painted.log.lock().unwrap(), ["perform w1"]);
    }

    fn batch(painted: &Painted) -> (Vec<crate::engine::BatchItem>, &Mutex<Vec<String>>) {
        let tab = DAction::Key { chord: Chord::parse("Tab").unwrap() };
        let click = DAction::Click { at: crate::engine::Pointer::Pixel(1.0, 1.0), button: Button::Left, count: 1, mods: crate::steps::Mods::default(), warp: false };
        let item = |action: &DAction, settle_ms| crate::engine::BatchItem { action: action.clone(), settle_ms };
        (vec![item(&tab, None), item(&tab, Some(250)), item(&click, Some(250)), item(&tab, None)], &painted.log)
    }

    fn blank_painted() -> Arc<Painted> {
        Arc::new(Painted { frame: Frame { width: 1, height: 1, bgra: vec![0; 4] }, log: Mutex::new(Vec::new()) })
    }

    /// What a batch that fails at its third action (the click) reports.
    fn stopped_at_the_click() -> crate::engine::BatchDone {
        crate::engine::BatchDone {
            done: 2,
            failed: Some("element is gone".into()),
            note: Some("action 3 of 4 failed; 1 later did not run".into()),
            snapshot: Some(RawSnapshot::default()),
        }
    }

    #[test]
    fn a_batch_of_actions_and_settles_crosses_the_pipe_in_one_call() {
        let painted = blank_painted();
        let link = wired(painted.clone());
        let (items, log) = batch(&painted);
        let waited = crate::engine::app_waited();
        assert_eq!(run_batch_call(&link, "w1", &items, true), stopped_at_the_click());
        assert_eq!(link.next.load(Ordering::SeqCst), 2, "one request");
        assert!(crate::engine::app_waited() - waited >= Duration::from_millis(30), "the agent's settles count as the app's time");
        assert_eq!(*log.lock().unwrap(), ["perform w1", "perform w1", "settle w1 250", "perform w1"], "nothing after the failed click");
        link.pipe.close_now();
    }

    /// An agent from before batches.
    fn pre_batch_agent(d: &dyn Driver, m: &str, p: &Value) -> Result<Value, String> {
        match m {
            "run_batch" => Err(format!("unknown agent method '{m}'")),
            _ => handle_driver(d, m, p),
        }
    }

    #[test]
    fn an_agent_from_before_batches_runs_one_call_per_action_to_the_same_end() {
        let painted = blank_painted();
        let link = wired_with(painted.clone(), pre_batch_agent);
        let (items, log) = batch(&painted);
        assert_eq!(run_batch_call(&link, "w1", &items, true), stopped_at_the_click());
        assert_eq!(*log.lock().unwrap(), ["perform w1", "perform w1", "settle w1 250", "perform w1"]);
        link.pipe.close_now();
    }

    /// An agent that dies in a batch: its first action has run, the reply never comes.
    fn dying_batch_agent(d: &dyn Driver, m: &str, p: &Value) -> Result<Value, String> {
        if m == "run_batch" {
            let items = arg::<Vec<crate::engine::BatchItem>>(p, "steps")?;
            d.perform(target_handle(p)?, &items[0].action)?;
            return Err(HANG_UP.into());
        }
        handle_driver(d, m, p)
    }

    #[test]
    fn an_agent_lost_in_a_batch_says_its_actions_may_have_run() {
        let painted = blank_painted();
        let link = wired_with(painted.clone(), dying_batch_agent);
        let (items, log) = batch(&painted);
        let out = run_batch_call(&link, "w1", &items, false);
        assert_eq!(out.done, 0, "{out:?}");
        assert!(out.failed.as_deref().is_some_and(|e| e.contains("may have run")), "{out:?}");
        assert_eq!(*log.lock().unwrap(), ["perform w1"]);
    }

    #[test]
    fn a_condition_wait_crosses_the_pipe() {
        let painted = Arc::new(Painted { frame: Frame { width: 1, height: 1, bgra: vec![0; 4] }, log: Mutex::new(Vec::new()) });
        let link = wired(painted);
        let cond = DCond::Text("ready".into());
        let v = link.call("wait", json!({"h": "w1", "cond": cond, "ms": 100}), CALL_TIMEOUT);
        assert_eq!(v, Ok(json!(true)));
        link.pipe.close_now();
    }

    #[test]
    fn disconnected_agent_driver_list_note_forget_close_never_wake_isolation() {
        // With no admitted child link in this test process, none of these read-only/cleanup calls
        // may trigger child::bring_up or block.
        let d = AgentDriver {
            inst: Instance { name: "cua-never-wake-test".into() },
            mode: Isolate::Child,
            launched: Mutex::new(std::collections::HashSet::from(["dead".to_string()])),
            action_notes: Mutex::new(std::collections::HashMap::new()),
        };
        let t0 = Instant::now();
        assert_eq!(d.list(None), Ok(Vec::new()));
        assert_eq!(d.take_note("dead"), None);
        assert_eq!(d.close("dead"), Ok(()));
        d.forget("dead");
        assert!(t0.elapsed() < Duration::from_millis(500), "took {:?}", t0.elapsed());
    }

    #[test]
    fn raw_frame_rejects_dimension_multiplication_overflow() {
        let err = raw_frame(&json!({"w": u32::MAX, "h": u32::MAX}), Vec::new()).unwrap_err();
        assert!(err.contains("0 bytes"), "{err}");
    }

    #[test]
    fn answer_catching_turns_panics_into_error_replies() {
        let p = blank_painted();
        let req = json!({"id": 7, "m": "boom", "p": {}});
        let bytes = answer_catching(p.as_ref(), &req, |_, _| panic!("handler crashed"));
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["id"], 7);
        assert!(v["err"].as_str().is_some_and(|e| e.contains("handler crashed")), "{v}");
    }

    #[test]
    fn replacing_link_closes_old_pipe_and_dead_link_refuses_calls() {
        let links = Links::new();
        let first = wired(blank_painted());
        links.admit(first.clone());
        links.admit(link(Isolate::Desktop, 99));
        // Closing the replaced link's pipe wakes its reader thread, marking it dead promptly.
        let deadline = Instant::now() + Duration::from_secs(2);
        while first.alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!first.alive(), "replaced link must be closed and marked dead");
        assert!(first.call("ping", Value::Null, Duration::from_millis(50)).is_err());
        assert!(first.state.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn text_at_and_scroll_action_note_cross_the_agent_pipe() {
        let link = wired(blank_painted());
        let txt = link
            .call("text_at", json!({"h": "w1", "at": crate::engine::Pointer::Pixel(600.0, 300.0)}), CALL_TIMEOUT)
            .unwrap();
        assert_eq!(txt, json!("pane:Pixel(600.0, 300.0)"));
        let note = perform_settle_call_with_note(
            &link,
            "w1",
            &DAction::Wheel { at: Some(crate::engine::Pointer::Pixel(600.0, 300.0)), dx: 0.0, dy: -400.0, mods: crate::steps::Mods::default() },
            Some(Duration::from_millis(50)),
        )
        .unwrap();
        assert_eq!(note.as_deref(), Some("scroll: y 80%->50%"));
        link.pipe.close_now();
    }
}
