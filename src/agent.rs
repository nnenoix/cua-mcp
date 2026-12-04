//! Session agent: a helper process where `target isolate` runs apps, out of the user's sight. One
//! lives on a hidden desktop of the user's session (no sign-in; input as window messages), another
//! in the child session (real keyboard and mouse); a master holds a link to each at once.
//! It runs a desktop driver and serves it to the master over `\\.\pipe\<instance>-agent`, one
//! JSON request or reply per line. On the master side `AgentDriver` forwards every Driver call.
//!
//! Admission: the pipe accepts only this same executable, and the master admits an agent only from
//! the current child session, from its own hidden desktop, or (for tests with CUA_AGENT_TEST, in
//! place of the hidden desktop's) from its own session. Apps a hidden-desktop agent starts die with it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

// ---------------- master side ----------------

/// A connected agent.
pub struct Link {
    pipe: Arc<Pipe>,
    write: Mutex<()>,
    pending: Mutex<HashMap<u64, Sender<Result<Value, String>>>>,
    next: AtomicU64,
    alive: AtomicBool,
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
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            mode,
            session,
            pid,
        }
    }

    pub fn real_input(&self) -> bool {
        self.mode == Isolate::Child
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// What `cua/status` shows of it.
    fn view(&self) -> Value {
        json!({"pid": self.pid, "session": self.session, "real_input": self.real_input()})
    }

    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        if !self.alive() {
            return Err("the session agent is gone".into());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut line = serde_json::to_vec(&json!({"id": id, "m": method, "p": params})).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let sent = {
            let _w = self.write.lock().unwrap();
            self.pipe.write_all(&line)
        };
        if let Err(e) = sent {
            self.pending.lock().unwrap().remove(&id);
            return Err(format!("session agent pipe: {e}"));
        }
        match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("the session agent did not answer {method} in {} s", timeout.as_secs()))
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
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(id) = v["id"].as_u64() else { continue };
            let res = match v.get("err").and_then(Value::as_str) {
                Some(e) => Err(e.to_string()),
                None => Ok(v.get("ok").cloned().unwrap_or(Value::Null)),
            };
            if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
                let _ = tx.send(res);
            }
        }
        self.alive.store(false, Ordering::SeqCst);
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err("the session agent disconnected".into()));
        }
        crate::log!("agent pid {} (session {}) disconnected", self.pid, self.session);
    }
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
        *self.slots.lock().unwrap().of(mode) = Some(link);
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
        Ok(Arc::new(AgentDriver { inst: inst.clone(), mode, launched: Mutex::new(std::collections::HashSet::new()) }) as Arc<dyn Driver>)
    })
}

fn ensure_agent(inst: &Instance, mode: Isolate) -> Result<Arc<Link>, String> {
    if let Some(l) = LINKS.current(mode) {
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
            if let Some(l) = LINKS.current(mode) {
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

/// Forwards every call to the session agent; reconnects it when it is gone.
pub struct AgentDriver {
    inst: Instance,
    mode: Isolate,
    /// Windows started through `isolate`: kept here, so a restarted agent may still close them.
    launched: Mutex<std::collections::HashSet<String>>,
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

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        self.call::<Value>("perform", json!({"h": handle, "action": action})).map(|_| ())
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        self.call_for("wait", json!({"h": handle, "cond": cond, "ms": timeout.as_millis() as u64}), timeout + Duration::from_secs(30))
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        let _ = self.call_for::<Value>("settle", json!({"h": handle, "ms": timeout.as_millis() as u64}), timeout + Duration::from_secs(30));
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        self.call("fingerprint", json!({"h": handle}))
    }

    fn alive(&self, handle: &str) -> bool {
        window_alive(LINKS.current(self.mode), handle, Duration::from_secs(5), apps_die_with_agent(self.mode))
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let v: Value = self.call("capture", json!({"h": handle}))?;
        let png = base64::engine::general_purpose::STANDARD.decode(v["png"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
        crate::vision::decode_png(&png)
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
    if !single_instance(inst) {
        crate::log!("agent: another agent runs in this session");
        return 0;
    }
    let session = crate::win::current_session();
    crate::log!("agent pid {} started in session {session} on desktop {}", std::process::id(), crate::win::thread_desktop());
    if mode == AgentMode::Child {
        crate::vision::capture::allow_screen();
    }
    // A hidden-desktop agent sits in a kill-on-close job whose only handle it holds: the apps it
    // starts, and all they start, are born in the job and end with the agent, which ends with its
    // master.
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

fn single_instance(inst: &Instance) -> bool {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    let name = windows::core::HSTRING::from(format!(r"Local\{}-agent", inst.name));
    // The handle is never closed: the mutex lives as long as this process.
    match unsafe { CreateMutexW(None, true, &name) } {
        Ok(_) => (unsafe { GetLastError() }) != ERROR_ALREADY_EXISTS,
        Err(_) => false,
    }
}

enum Served {
    Refused,
    Ended,
}

fn serve(p: Pipe, session: u32) -> Served {
    let me = std::env::current_exe().map(|m| m.to_string_lossy().into_owned()).unwrap_or_default();
    let server = p.server_pid().ok().and_then(|pid| pipe::process_path(pid).ok());
    if !server.as_deref().is_some_and(|s| pipe::same_path(s, &me)) {
        crate::log!("agent: pipe server is {server:?}, not this executable");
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
    if reply.get("bye").is_some() {
        crate::log!("agent: master refused: {}", reply["bye"]);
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
        let (d, out, w) = (driver.clone(), p.clone(), write.clone());
        // Control calls answer at once, even while every slot runs a driver call.
        let control = matches!(req["m"].as_str(), Some("ping" | "logoff" | "alive"));
        let call = move || {
            let id = req["id"].clone();
            let m = req["m"].as_str().unwrap_or("");
            let reply = match handle(&d, m, &req["p"]) {
                Ok(v) => json!({"id": id, "ok": v}),
                Err(e) => json!({"id": id, "err": e}),
            };
            let line = format!("{reply}\n");
            let _g = w.lock().unwrap();
            let _ = out.write_all(line.as_bytes());
        };
        if control {
            call();
        } else if let Err(e) = crate::workers::POOL.spawn("agent-call", call) {
            crate::log!("agent: no thread for a call: {e}");
        }
    }
    crate::log!("agent: master went away");
    Served::Ended
}

fn arg<T: DeserializeOwned>(p: &Value, k: &str) -> Result<T, String> {
    serde_json::from_value(p[k].clone()).map_err(|e| format!("bad {k}: {e}"))
}

fn handle(d: &crate::desktop::DesktopDriver, m: &str, p: &Value) -> Result<Value, String> {
    let h = || p["h"].as_str().ok_or_else(|| "no target handle".to_string());
    let ms = |k: &str| Duration::from_millis(p[k].as_u64().unwrap_or(10_000));
    let val = |v: Result<Value, serde_json::Error>| v.map_err(|e| e.to_string());
    match m {
        "ping" => Ok(json!("pong")),
        "alive" => Ok(json!(d.alive(h()?))),
        "list" => val(serde_json::to_value(d.list(p["filter"].as_str())?)),
        "launch" => val(serde_json::to_value(d.launch(p["app"].as_str().unwrap_or(""), p["args"].as_str().unwrap_or(""))?)),
        "close" => {
            if p["ours"].as_bool() == Some(true) {
                d.adopt(h()?);
            }
            d.close(h()?).map(|_| Value::Null)
        }
        "snapshot" => val(serde_json::to_value(d.snapshot(h()?, p["all"].as_bool().unwrap_or(false))?)),
        "text" => Ok(json!(d.text(h()?)?)),
        "perform" => d.perform(h()?, &arg::<DAction>(p, "action")?).map(|_| Value::Null),
        "wait" => Ok(json!(d.wait(h()?, &arg::<DCond>(p, "cond")?, ms("ms"))?)),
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
        "logoff" => {
            crate::log!("agent: logging the child session off");
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                unsafe {
                    let _ = windows::Win32::System::Shutdown::ExitWindowsEx(
                        windows::Win32::System::Shutdown::EWX_LOGOFF,
                        windows::Win32::System::Shutdown::SHUTDOWN_REASON(0),
                    );
                }
            });
            Ok(Value::Null)
        }
        other => Err(format!("unknown agent method '{other}'")),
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
            },
            DAction::Drag {
                from: crate::engine::Pointer::Pixel(10.0, 20.0),
                to: crate::engine::Pointer::Pixel(90.0, 80.0),
                button: Button::Left,
                mods: crate::steps::Mods::default(),
                duration_ms: Some(300),
            },
            DAction::MouseDown { at: crate::engine::Pointer::Pixel(5.0, 6.0), button: Button::Back, mods: crate::steps::Mods::default() },
            DAction::MouseUp { at: crate::engine::Pointer::Pixel(15.0, 16.0), button: Button::Forward, mods: crate::steps::Mods::default() },
            DAction::Key { chord: Chord::parse("Ctrl+S").unwrap() },
            DAction::KeyDown { chord: Chord::parse("ShiftLeft").unwrap() },
            DAction::KeyUp { chord: Chord::parse("ShiftLeft").unwrap() },
            DAction::Type { into: Some("k1".into()), text: "héllo\n".into(), keystrokes: true },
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
        links.current(Isolate::Child).unwrap().alive.store(false, Ordering::SeqCst);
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
        busy.alive.store(false, Ordering::SeqCst);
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

    #[test]
    fn disconnected_agent_driver_list_note_forget_close_never_wake_isolation() {
        // With no admitted child link in this test process, none of these read-only/cleanup calls
        // may trigger child::bring_up or block.
        let d = AgentDriver {
            inst: Instance { name: "cua-never-wake-test".into() },
            mode: Isolate::Child,
            launched: Mutex::new(std::collections::HashSet::from(["dead".to_string()])),
        };
        let t0 = Instant::now();
        assert_eq!(d.list(None), Ok(Vec::new()));
        assert_eq!(d.take_note("dead"), None);
        assert_eq!(d.close("dead"), Ok(()));
        d.forget("dead");
        assert!(t0.elapsed() < Duration::from_millis(500), "took {:?}", t0.elapsed());
    }
}
