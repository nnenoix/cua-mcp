//! Single-instance detached master and the stdio proxy that clients launch.
//!
//! The proxy connects to `\\.\pipe\<instance>`; if nobody listens, one proxy at a time starts the
//! master outside the client's job (WMI Win32_Process.Create, or breakaway when WMI fails), waits for
//! its ready event, checks that the pipe server is this same executable, and relays bytes between
//! stdin/stdout and the pipe.

use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize,
    EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
#[cfg(windows)]
use windows::Win32::System::JobObjects::IsProcessInJob;
#[cfg(windows)]
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT,
    CreateEventW, CreateMutexW, CreateProcessW, DETACHED_PROCESS, GetCurrentProcess, OpenProcess, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, ReleaseMutex, ResetEvent, STARTUPINFOW, SetEvent, SetPriorityClass,
    WaitForSingleObject,
};
#[cfg(windows)]
use windows::Win32::System::Variant::VARIANT;
#[cfg(windows)]
use windows::Win32::System::Wmi::{IWbemClassObject, IWbemContext, IWbemLocator, WBEM_FLAG_RETURN_WBEM_COMPLETE, WbemLocator};
#[cfg(windows)]
use windows::core::{BSTR, HSTRING, Interface, PWSTR, w};

use crate::config::Config;
use crate::engine::Engine;
use crate::security::UserOnly;
use crate::session::{Outbox, Session};
use crate::transport::pipe::{self, Pipe};

/// Names of the per-user objects of one master instance.
#[derive(Clone, Debug)]
pub struct Instance {
    pub name: String,
}

impl Instance {
    pub fn from_env() -> Instance {
        Instance { name: std::env::var("CUA_INSTANCE").unwrap_or_else(|_| "cua-mcp".into()) }
    }

    pub fn pipe(&self) -> String {
        format!(r"\\.\pipe\{}", self.name)
    }

    pub fn agent_pipe(&self) -> String {
        format!(r"\\.\pipe\{}-agent", self.name)
    }

    pub fn bridge_pipe(&self) -> String {
        format!(r"\\.\pipe\{}-bridge", self.name)
    }

    #[cfg(windows)]
    fn ready_event(&self) -> String {
        let sid = crate::security::user_sid().unwrap_or_default();
        format!(r"Local\{}-ready-{sid}", self.name)
    }

    #[cfg(windows)]
    fn spawn_mutex(&self) -> String {
        let sid = crate::security::user_sid().unwrap_or_default();
        format!(r"Local\{}-spawn-{sid}", self.name)
    }
}

// ---------------- proxy ----------------

struct ProxyShared {
    pipe: Option<Arc<Pipe>>,
    init_line: Option<String>,
    /// The client has the answer to `init_line`; its id may name another request since.
    init_answered: bool,
    pending_ids: Vec<serde_json::Value>,
    stdin_closed: bool,
    failed: bool,
}

impl ProxyShared {
    fn new(pipe: Arc<Pipe>) -> Self {
        ProxyShared { pipe: Some(pipe), init_line: None, init_answered: false, pending_ids: Vec::new(), stdin_closed: false, failed: false }
    }

    /// Record a line of the client that waits for an answer.
    fn asked(&mut self, line: &str, is_init: bool, id: Option<&serde_json::Value>) {
        if is_init {
            self.init_line = Some(line.to_string());
            self.init_answered = false;
        }
        self.pending_ids.extend(id.cloned());
    }

    /// Record an answer that goes to the client.
    fn answered(&mut self, id: &serde_json::Value) {
        self.withdraw(id);
        self.init_answered |= self.init_id().as_ref() == Some(id);
    }

    /// Take back a request that was not sent. False when the reader has answered it already.
    fn withdraw(&mut self, id: &serde_json::Value) -> bool {
        let at = self.pending_ids.iter().position(|x| x == id);
        at.map(|at| self.pending_ids.remove(at)).is_some()
    }

    fn init_id(&self) -> Option<serde_json::Value> {
        self.init_line.as_deref().and_then(|l| parse_client_line(l).1)
    }

    /// The requests a closed pipe left without an answer, and whether `initialize` is one more:
    /// it gets the answer of the next master instead of an error.
    fn take_lost(&mut self) -> (Vec<serde_json::Value>, bool) {
        let mut lost = std::mem::take(&mut self.pending_ids);
        let init_id = self.init_id().filter(|_| !self.init_answered);
        let greeting = lost.iter().position(|id| Some(id) == init_id.as_ref()).map(|at| lost.remove(at)).is_some();
        (lost, greeting)
    }
}

/// Whether the line greets the server, and the id it is answered under: the one `protocol::parse` refuses it with too.
fn parse_client_line(line: &str) -> (bool, Option<serde_json::Value>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return (false, None);
    };
    let is_init = v.get("method").and_then(serde_json::Value::as_str) == Some("initialize");
    let req_id = if v.get("method").is_some() {
        v.get("id").filter(|id| !id.is_null()).cloned()
    } else {
        None
    };
    (is_init, req_id)
}

fn response_id_of(line: &str) -> Option<serde_json::Value> {
    let v = serde_json::from_str::<serde_json::Value>(line.trim()).ok()?;
    if v.get("method").is_none() {
        v.get("id").filter(|id| !id.is_null()).cloned()
    } else {
        None
    }
}

fn restart_error_line(id: &serde_json::Value) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32000, "message": "cua-mcp master restarted; retry this call"}
        })
    )
}

/// Introduce the client to a new master; returns the master's answer. `ready`: the client had finished
/// its own greeting, so `initialized` is repeated too.
fn replay_initialize(pipe: &Pipe, init_line: &str, ready: bool) -> Result<String, String> {
    let mut payload = init_line.to_string();
    if !payload.ends_with('\n') {
        payload.push('\n');
    }
    pipe.write_all(payload.as_bytes()).map_err(|e| format!("replay init write: {e}"))?;
    let mut r = BufReader::new(pipe);
    let mut reply = String::new();
    match r.read_line(&mut reply) {
        Ok(_) if !reply.ends_with('\n') => return Err("master closed during initialize replay".into()),
        Ok(_) => {}
        Err(e) => return Err(format!("replay init read: {e}")),
    }
    if ready {
        let _ = pipe.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n");
    }
    Ok(reply)
}

pub fn run_proxy(inst: &Instance) -> i32 {
    crate::log::init("proxy");
    let first_pipe = match connect_or_spawn(inst) {
        Ok(p) => Arc::new(p),
        Err(e) => {
            crate::log!("proxy: {e}");
            eprintln!("cua-mcp: {e}");
            return 1;
        }
    };
    let shared = Arc::new((
        Mutex::new(ProxyShared::new(first_pipe.clone())),
        Condvar::new(),
    ));
    let out_lock = Arc::new(Mutex::new(()));

    let r_shared = shared.clone();
    let r_out = out_lock.clone();
    let r_inst = inst.clone();
    let reader_handle = std::thread::Builder::new()
        .name("proxy-read".into())
        .spawn(move || {
            let mut cur = first_pipe;
            loop {
                let mut br = BufReader::with_capacity(1 << 16, &*cur);
                let mut line = String::new();
                loop {
                    line.clear();
                    match br.read_line(&mut line) {
                        Err(_) => break,
                        // Nothing, or an answer the master did not live to finish.
                        Ok(_) if !line.ends_with('\n') => break,
                        Ok(_) => {
                            if let Some(id) = response_id_of(&line) {
                                r_shared.0.lock().unwrap().answered(&id);
                            }
                            let _og = r_out.lock().unwrap();
                            let mut out = std::io::stdout().lock();
                            if out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_err() {
                                return;
                            }
                        }
                    }
                }
                let ((lost, greeting), init_line) = {
                    let mut s = r_shared.0.lock().unwrap();
                    if s.stdin_closed {
                        return;
                    }
                    s.pipe = None;
                    (s.take_lost(), s.init_line.clone())
                };
                crate::log!("proxy: master closed the pipe; failing {} pending call(s) and reconnecting", lost.len());
                if !lost.is_empty() {
                    let _og = r_out.lock().unwrap();
                    let mut out = std::io::stdout().lock();
                    for id in &lost {
                        let msg = restart_error_line(id);
                        if out.write_all(msg.as_bytes()).and_then(|_| out.flush()).is_err() {
                            return;
                        }
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut backoff = Duration::from_millis(150);
                let reconnected = loop {
                    if r_shared.0.lock().unwrap().stdin_closed {
                        return;
                    }
                    match connect_or_spawn(&r_inst) {
                        Ok(p) => {
                            let ok = match &init_line {
                                Some(init) => replay_initialize(&p, init, !greeting),
                                None => Ok(String::new()),
                            };
                            match ok {
                                Ok(reply) => {
                                    if greeting {
                                        r_shared.0.lock().unwrap().init_answered = true;
                                        let _og = r_out.lock().unwrap();
                                        let mut out = std::io::stdout().lock();
                                        if out.write_all(reply.as_bytes()).and_then(|_| out.flush()).is_err() {
                                            return;
                                        }
                                    }
                                    break Some(Arc::new(p));
                                }
                                Err(e) => {
                                    crate::log!("proxy reconnect replay failed: {e}");
                                    p.close_now();
                                }
                            }
                        }
                        Err(e) => {
                            crate::log!("proxy reconnect attempt failed: {e}");
                        }
                    }
                    if Instant::now() >= deadline {
                        break None;
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(1));
                };
                match reconnected {
                    Some(new_pipe) => {
                        crate::log!("proxy: reconnected to fresh master");
                        cur = new_pipe.clone();
                        let mut s = r_shared.0.lock().unwrap();
                        s.pipe = Some(new_pipe);
                        r_shared.1.notify_all();
                    }
                    None => {
                        crate::log!("proxy: could not reconnect to master within 20s; exiting");
                        let mut s = r_shared.0.lock().unwrap();
                        s.failed = true;
                        r_shared.1.notify_all();
                        std::process::exit(1);
                    }
                }
            }
        })
        .expect("spawn proxy-read");

    let stdin = std::io::stdin();
    let mut br = BufReader::with_capacity(1 << 16, stdin.lock());
    let mut line = Vec::new();
    loop {
        line.clear();
        match br.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                // The master gets the bytes as they are and refuses those that are no text.
                let text = String::from_utf8_lossy(&line);
                let (is_init, req_id) = parse_client_line(&text);
                let mut prev_pipe: Option<Arc<Pipe>> = None;
                for attempt in 0..2 {
                    let target_pipe = {
                        let mut s = shared.0.lock().unwrap();
                        if attempt == 0 {
                            s.asked(&text, is_init, req_id.as_ref());
                        }
                        let wait_until = Instant::now() + Duration::from_secs(20);
                        loop {
                            // A pipe that came and went while this thread waited took the request with it.
                            if s.failed || req_id.as_ref().is_some_and(|id| !s.pending_ids.contains(id)) {
                                break None;
                            }
                            if let Some(p) = &s.pipe
                                && prev_pipe.as_ref().is_none_or(|old| !Arc::ptr_eq(old, p))
                            {
                                break Some(p.clone());
                            }
                            let left = wait_until.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break None;
                            }
                            s = shared.1.wait_timeout(s, left).unwrap().0;
                        }
                    };
                    let Some(p) = target_pipe else {
                        if let Some(id) = &req_id
                            && shared.0.lock().unwrap().withdraw(id)
                        {
                            let _og = out_lock.lock().unwrap();
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(restart_error_line(id).as_bytes()).and_then(|_| out.flush());
                        }
                        break;
                    };
                    if p.write_all(&line).is_ok() {
                        break;
                    }
                    // The reader answers every request of a broken pipe, so sending one again would answer it twice.
                    if req_id.is_some() {
                        break;
                    }
                    prev_pipe = Some(p);
                }
            }
        }
    }
    let pipe_to_close = {
        let mut s = shared.0.lock().unwrap();
        s.stdin_closed = true;
        shared.1.notify_all();
        s.pipe.take()
    };
    if let Some(p) = pipe_to_close {
        p.close_now();
    }
    let _ = reader_handle.join();
    0
}

pub(crate) fn is_backup_binary_name(own_name: &str, candidate: &str) -> bool {
    let own = own_name.to_ascii_lowercase();
    let cand = candidate.to_ascii_lowercase();
    if own.is_empty() || cand == own {
        return false;
    }
    let stem = own.strip_suffix(".exe").unwrap_or(&own);
    !stem.is_empty() && cand.starts_with(stem) && (cand.contains(".old") || cand.contains(".prev"))
}

/// Remove leftover unlocked `*.old*` / `*.prev*` hot-swap backup binaries in our install directory.
pub fn cleanup_old_binaries() {
    let Ok(me) = std::env::current_exe() else { return };
    let (Some(dir), Some(own_name)) = (me.parent(), me.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_backup_binary_name(own_name, &name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Gracefully stop any running master of `inst` (without killing stdio proxies or Chrome's
/// native-host) and start a fresh fully-detached master, returning its PID.
#[cfg(windows)]
pub fn restart_master(inst: &Instance) -> Result<u32, String> {
    cleanup_old_binaries();
    // Held from before the old master leaves, or the proxies it drops would start the next one.
    let guard = SpawnGuard::acquire(inst, GUARD_WAIT)?;
    let name = inst.pipe();
    let mut old_pid = None;
    match Pipe::connect(&name, Duration::from_millis(500)) {
        Ok(p) => {
            let pid = p.server_pid().map_err(|e| format!("pipe server pid: {e}"))?;
            let old = OldMaster::open(pid);
            request_shutdown(p);
            if !old.wait_gone(&name, OLD_EXIT_WAIT) {
                return Err(format!("the old master (pid {pid}) is still running {}s after the shutdown request; not restarted", OLD_EXIT_WAIT.as_secs()));
            }
            old_pid = Some(pid);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("connect {name}: {e}")),
    }
    let pipe = spawn_and_connect(inst, &guard, Instant::now() + CONNECT_LIMIT)?;
    verify_server(&pipe)?;
    let pid = status_pid(&pipe)?;
    drop(guard);
    if old_pid == Some(pid) {
        return Err(format!("the old master (pid {pid}) still answers; not restarted"));
    }
    Ok(pid)
}

/// Gracefully stop any running master of `inst` (without killing stdio proxies or Chrome's
/// native-host) and start a fresh fully-detached master, returning its PID.
#[cfg(unix)]
pub fn restart_master(inst: &Instance) -> Result<u32, String> {
    cleanup_old_binaries();
    let name = inst.pipe();
    if let Ok(p) = Pipe::connect(&name, Duration::from_millis(500)) {
        let old_pid = p.server_pid().ok();
        request_shutdown(p);
        if let Some(pid) = old_pid {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && crate::win::process_alive(pid) {
                std::thread::sleep(Duration::from_millis(30));
            }
        } else {
            std::thread::sleep(Duration::from_millis(300));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if Pipe::connect(&name, Duration::from_millis(100)).is_err() {
        spawn_master(inst)?;
    }
    let pipe = connect_retry(&name, Duration::from_secs(15))?;
    verify_server(&pipe)?;
    status_pid(&pipe)
}

/// Ask a master to leave and wait a little for its answer, which a stuck one never gives.
fn request_shutdown(p: Pipe) {
    let p = Arc::new(p);
    let (tx, answered) = std::sync::mpsc::channel::<()>();
    let talk = p.clone();
    let talker = std::thread::spawn(move || {
        let _ = talk.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"cua/shutdown\",\"params\":{}}\n");
        let _ = BufReader::new(&*talk).read_line(&mut String::new());
        drop(tx);
    });
    let _ = answered.recv_timeout(Duration::from_secs(5));
    p.close_now();
    let _ = talker.join();
}

fn status_pid(pipe: &Pipe) -> Result<u32, String> {
    let _ = pipe.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"cua/status\",\"params\":{}}\n");
    let mut line = String::new();
    BufReader::new(pipe).read_line(&mut line).map_err(|e| format!("read status: {e}"))?;
    let rep: serde_json::Value = serde_json::from_str(&line).map_err(|e| format!("parse status: {e}"))?;
    Ok(rep["result"]["pid"].as_u64().unwrap_or(0) as u32)
}

/// A master told to leave, held by handle so that its pid cannot come to mean another process.
#[cfg(windows)]
struct OldMaster {
    pid: u32,
    /// None: already gone, or not ours to open (elevated).
    process: Option<HANDLE>,
}

#[cfg(windows)]
impl OldMaster {
    fn open(pid: u32) -> OldMaster {
        OldMaster { pid, process: unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok() }
    }

    fn wait_gone(&self, pipe: &str, limit: Duration) -> bool {
        if let Some(h) = self.process {
            return unsafe { WaitForSingleObject(h, millis(limit)) } == WAIT_OBJECT_0;
        }
        let deadline = Instant::now() + limit;
        while Pipe::connect(pipe, Duration::from_millis(100)).is_ok_and(|p| p.server_pid().ok() == Some(self.pid)) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }
}

#[cfg(windows)]
impl Drop for OldMaster {
    fn drop(&mut self) {
        if let Some(h) = self.process {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

/// The whole of one `connect_or_spawn`.
#[cfg(windows)]
const CONNECT_LIMIT: Duration = Duration::from_secs(30);
/// How long a proxy waits for the one that is starting the master.
#[cfg(windows)]
const GUARD_WAIT: Duration = Duration::from_secs(20);
#[cfg(windows)]
const READY_WAIT: Duration = Duration::from_secs(15);
#[cfg(windows)]
const OLD_EXIT_WAIT: Duration = Duration::from_secs(10);
/// How long a server that cannot be identified is taken for one that is exiting.
#[cfg(windows)]
const DYING_WAIT: Duration = Duration::from_secs(2);
#[cfg(windows)]
const WMI_WAIT: Duration = Duration::from_secs(5);

#[cfg(windows)]
fn left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now())
}

#[cfg(windows)]
pub fn connect_or_spawn(inst: &Instance) -> Result<Pipe, String> {
    let name = inst.pipe();
    let until = Instant::now() + CONNECT_LIMIT;
    let mut dying_until = None;
    loop {
        let pipe = match Pipe::connect(&name, left(until).min(Duration::from_secs(5))) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => connect_or_spawn_guarded(inst, until)?,
            Err(e) => return Err(format!("connect {name}: {e}")),
        };
        match check_server(&pipe) {
            Ok(()) => return Ok(pipe),
            Err(ServerError::Wrong(e)) => return Err(e),
            Err(e @ ServerError::Unreadable(_)) => {
                let now = Instant::now();
                if now >= *dying_until.get_or_insert(now + DYING_WAIT) {
                    return Err(e.to_string());
                }
            }
        }
        drop(pipe);
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One proxy at a time gets here: the first starts the master, the others find its pipe.
#[cfg(windows)]
fn connect_or_spawn_guarded(inst: &Instance, until: Instant) -> Result<Pipe, String> {
    let name = inst.pipe();
    let guard = SpawnGuard::acquire(inst, left(until).min(GUARD_WAIT))?;
    match Pipe::connect(&name, left(until).min(Duration::from_secs(5))) {
        Ok(p) => Ok(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => spawn_and_connect(inst, &guard, until),
        Err(e) => Err(format!("connect {name}: {e}")),
    }
}

/// Start a master and connect to it. The caller holds the guard and saw no pipe.
#[cfg(windows)]
fn spawn_and_connect(inst: &Instance, _guard: &SpawnGuard, until: Instant) -> Result<Pipe, String> {
    let ready = ReadyEvent::create(inst)?;
    // A master that is still dying keeps the event, and it stays set.
    ready.reset();
    spawn_master(inst)?;
    let wait = left(until).min(READY_WAIT);
    if !ready.wait(wait) {
        // A master started by somebody else may have set the event just before it was reset.
        return Pipe::connect(&inst.pipe(), Duration::from_millis(100))
            .map_err(|_| format!("master did not become ready in {}s; see %LOCALAPPDATA%\\cua-mcp\\logs\\master.log", wait.as_secs()));
    }
    connect_retry(&inst.pipe(), left(until).min(Duration::from_secs(5)))
}

#[cfg(unix)]
pub fn connect_or_spawn(inst: &Instance) -> Result<Pipe, String> {
    let name = inst.pipe();
    let pipe = match Pipe::connect(&name, Duration::from_secs(5)) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            spawn_master(inst)?;
            connect_retry(&name, Duration::from_secs(15))?
        }
        Err(e) => return Err(format!("connect {name}: {e}")),
    };
    verify_server(&pipe)?;
    Ok(pipe)
}

/// The master may be between accepting one client and listening for the next.
fn connect_retry(name: &str, timeout: Duration) -> Result<Pipe, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match Pipe::connect(name, deadline.saturating_duration_since(Instant::now())) {
            Ok(p) => return Ok(p),
            Err(e)
                if (e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(231))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(format!("connect {name}: {e}")),
        }
    }
}

/// True when `a` and `b` refer to the same binary or its in-place hot-swap backup (`*.exe.old`)
/// inside the exact same installation directory.
pub fn same_install_binary(a: &str, b: &str) -> bool {
    if pipe::same_path(a, b) {
        return true;
    }
    let pa = std::path::Path::new(a);
    let pb = std::path::Path::new(b);
    let (Some(da), Some(db)) = (pa.parent(), pb.parent()) else { return false };
    if !pipe::same_path(&da.to_string_lossy(), &db.to_string_lossy()) {
        return false;
    }
    let strip = |p: &std::path::Path| -> Option<String> {
        let name = p.file_name()?.to_string_lossy().to_ascii_lowercase();
        let base = match name.split_once(".old") {
            Some((b, rest))
                if rest.is_empty()
                    || ((rest.starts_with('.') || rest.starts_with('-'))
                        && rest.len() > 1
                        && rest[1..].bytes().all(|c| c.is_ascii_digit())) =>
            {
                b
            }
            _ => &name,
        };
        Some(base.to_string())
    };
    matches!((strip(pa), strip(pb)), (Some(na), Some(nb)) if na == nb && !na.is_empty())
}

/// Why a pipe server was not accepted.
enum ServerError {
    /// Its program cannot be read, which passes when the process is on its way out.
    #[cfg(windows)]
    Unreadable(String),
    Wrong(String),
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            #[cfg(windows)]
            ServerError::Unreadable(e) => write!(f, "{e}; that process is exiting or runs elevated"),
            ServerError::Wrong(e) => f.write_str(e),
        }
    }
}

/// Refuse to talk to a pipe server that is not this same executable (or its in-place `.old` sibling during upgrade).
pub fn verify_server(p: &Pipe) -> Result<(), String> {
    check_server(p).map_err(|e| e.to_string())
}

fn check_server(p: &Pipe) -> Result<(), ServerError> {
    let pid = p.server_pid().map_err(|e| ServerError::Wrong(format!("pipe server pid: {e}")))?;
    let path = pipe::process_path(pid).map_err(|e| unreadable_server(pid, &e))?;
    let me = std::env::current_exe().map_err(|e| ServerError::Wrong(e.to_string()))?;
    if !same_install_binary(&path, &me.to_string_lossy()) {
        return Err(ServerError::Wrong(format!(
            "pipe server is {path} (pid {pid}), not this executable {}; refusing to connect (stop the other master or set CUA_INSTANCE)",
            me.display()
        )));
    }
    Ok(())
}

fn unreadable_server(pid: u32, e: &std::io::Error) -> ServerError {
    let msg = format!("pipe server {pid} path: {e}");
    // ERROR_ACCESS_DENIED, ERROR_GEN_FAILURE, ERROR_INVALID_PARAMETER: a process being torn down, or gone.
    #[cfg(windows)]
    if matches!(e.raw_os_error(), Some(5 | 31 | 87)) {
        return ServerError::Unreadable(msg);
    }
    ServerError::Wrong(msg)
}

#[cfg(windows)]
fn millis(t: Duration) -> u32 {
    t.as_millis().min(u32::MAX as u128) as u32
}

/// Held by the one process that may start or replace the master of an instance. The mutex belongs to
/// the thread that took it, so it is dropped there too (the raw handle keeps it from being sent).
#[cfg(windows)]
struct SpawnGuard(HANDLE);

#[cfg(windows)]
impl SpawnGuard {
    fn acquire(inst: &Instance, limit: Duration) -> Result<SpawnGuard, String> {
        let sec = UserOnly::new()?;
        let h = unsafe { CreateMutexW(Some(&sec.sa), false, &HSTRING::from(inst.spawn_mutex())) }.map_err(|e| format!("spawn guard: {e}"))?;
        let got = unsafe { WaitForSingleObject(h, millis(limit)) };
        // Abandoned: its last owner died while starting the master, and the pipe is checked next anyway.
        if got == WAIT_OBJECT_0 || got == WAIT_ABANDONED {
            return Ok(SpawnGuard(h));
        }
        unsafe {
            let _ = CloseHandle(h);
        }
        Err(format!("another process has been starting the master for over {}s", limit.as_secs()))
    }
}

#[cfg(windows)]
impl Drop for SpawnGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
struct ReadyEvent(HANDLE);

#[cfg(windows)]
impl ReadyEvent {
    fn create(inst: &Instance) -> Result<ReadyEvent, String> {
        let sec = UserOnly::new()?;
        unsafe { CreateEventW(Some(&sec.sa), true, false, &HSTRING::from(inst.ready_event())) }
            .map(ReadyEvent)
            .map_err(|e| format!("ready event: {e}"))
    }

    fn wait(&self, t: Duration) -> bool {
        unsafe { WaitForSingleObject(self.0, millis(t)) == WAIT_OBJECT_0 }
    }

    fn reset(&self) {
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }

    fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
}

#[cfg(windows)]
impl Drop for ReadyEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn in_job() -> bool {
    let mut b = windows::core::BOOL(0);
    unsafe { IsProcessInJob(GetCurrentProcess(), None, &mut b) }.is_ok() && b.as_bool()
}

/// CUA_* settings packed into one command-line-safe argument (URL-safe base64 of "K=V" lines).
pub fn encode_env(vars: impl IntoIterator<Item = (String, String)>) -> Option<String> {
    use base64::Engine as _;
    let text = vars.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n");
    (!text.is_empty()).then(|| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text))
}

pub fn decode_env(s: &str) -> Vec<(String, String)> {
    use base64::Engine as _;
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim()) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .split('\n')
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .filter(|(k, _)| k.starts_with("CUA_"))
        .collect()
}

#[cfg(windows)]
pub fn spawn_master(inst: &Instance) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = format!("\"{}\" master --instance {}", exe.display(), inst.name);
    // WMI-started processes do not inherit our environment: hand the master every CUA_* setting.
    let vars = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| k.starts_with("CUA_") && k != "CUA_INSTANCE");
    if let Some(e) = encode_env(vars) {
        cmd.push_str(&format!(" --env {e}"));
    }
    let dir = crate::config::data_dir().to_string_lossy().into_owned();
    let mut flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT | BELOW_NORMAL_PRIORITY_CLASS;
    let jailed = in_job();
    let mut wmi_err = String::new();
    let mut wmi_slow = false;
    if jailed {
        // Breakaway leaves only the innermost job; a job around it still kills the master with its client.
        match wmi_create_within(&cmd, &dir, WMI_WAIT) {
            Ok(Some(pid)) => {
                crate::log!("spawned master pid {pid} through WMI (in_job=true)");
                return Ok(());
            }
            Ok(None) => {
                crate::log!("no answer from WMI within {}s; trying job breakaway", WMI_WAIT.as_secs());
                wmi_slow = true;
            }
            Err(e) => {
                crate::log!("WMI did not start the master ({e}); trying job breakaway");
                wmi_err = format!(" (WMI: {e})");
            }
        }
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    let pid = match create_process(&cmd, &dir, flags) {
        Ok(pid) => pid,
        Err(e) if wmi_slow => {
            // The caller waits for the ready event, which the master that WMI still starts will set.
            crate::log!("job breakaway refused ({e}); waiting for WMI");
            return Ok(());
        }
        Err(e) => return Err(format!("start master: {e}{wmi_err}")),
    };
    crate::log!("spawned master pid {pid} directly (in_job={jailed}, breakaway={jailed})");
    Ok(())
}

#[cfg(unix)]
pub fn spawn_master(inst: &Instance) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = crate::config::data_dir();
    let mut cmd = Command::new(&exe);
    cmd.args(["master", "--instance", &inst.name])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let vars = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| k.starts_with("CUA_") && k != "CUA_INSTANCE");
    if let Some(e) = encode_env(vars) {
        cmd.args(["--env", &e]);
    }
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 5);
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| format!("start master: {e}"))?;
    crate::log!("spawned detached master pid {}", child.id());
    Ok(())
}

#[cfg(windows)]
fn create_process(cmd: &str, dir: &str, flags: PROCESS_CREATION_FLAGS) -> Result<u32, String> {
    let run = |desktop: Option<&str>| -> Result<u32, String> {
        let mut cmdw: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
        let mut desk: Vec<u16> = desktop.map(|d| d.encode_utf16().chain(Some(0)).collect()).unwrap_or_default();
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: if desk.is_empty() { PWSTR::null() } else { PWSTR(desk.as_mut_ptr()) },
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                None,
                Some(PWSTR(cmdw.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                None,
                &HSTRING::from(dir),
                &si,
                &mut pi,
            )
            .map_err(|e| e.to_string())?;
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
        Ok(pi.dwProcessId)
    };
    // Always bind the interactive session's master to `WinSta0\Default` even if spawned from a
    // sandboxed helper desktop (e.g. `exebox-*`), falling back to inherited desktop if restricted.
    if crate::win::current_session() != 0
        && !crate::win::thread_desktop().eq_ignore_ascii_case("Default")
        && let Ok(pid) = run(Some(r"WinSta0\Default"))
    {
        return Ok(pid);
    }
    run(None)
}

/// `wmi_create` on its own thread; None after `limit`, as a stuck WMI service answers no call. A
/// master it still starts later finds the pipe owned and exits.
#[cfg(windows)]
fn wmi_create_within(cmd: &str, dir: &str, limit: Duration) -> Result<Option<u32>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (cmd, dir) = (cmd.to_string(), dir.to_string());
    std::thread::Builder::new()
        .name("wmi-create".into())
        .spawn(move || {
            let _ = tx.send(wmi_create(&cmd, &dir));
        })
        .map_err(|e| format!("no thread for WMI: {e}"))?;
    match rx.recv_timeout(limit) {
        Ok(started) => started.map(Some),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(e) => Err(format!("WMI thread: {e}")),
    }
}

/// COM on the current thread, left when dropped.
#[cfg(windows)]
struct ComThread(bool);

#[cfg(windows)]
impl ComThread {
    fn enter() -> ComThread {
        ComThread(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

#[cfg(windows)]
impl Drop for ComThread {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Start a process through WMI: its parent is WmiPrvSE, so the caller's job cannot hold it.
#[cfg(windows)]
pub fn wmi_create(cmd: &str, dir: &str) -> Result<u32, String> {
    // Declared first, so it is dropped after every COM object below.
    let _com = ComThread::enter();
    unsafe {
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("WbemLocator: {e}"))?;
        let svc = loc
            .ConnectServer(&BSTR::from("ROOT\\CIMV2"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None::<&IWbemContext>)
            .map_err(|e| format!("WMI connect: {e}"))?;
        CoSetProxyBlanket(&svc, 10, 0, None, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE)
            .map_err(|e| format!("WMI blanket: {e}"))?;
        let get = |path: &str| -> Result<IWbemClassObject, String> {
            let mut o: Option<IWbemClassObject> = None;
            svc.GetObject(&BSTR::from(path), WBEM_FLAG_RETURN_WBEM_COMPLETE, None::<&IWbemContext>, Some(&mut o), None)
                .map_err(|e| format!("WMI {path}: {e}"))?;
            o.ok_or_else(|| format!("WMI {path}: no object"))
        };
        let startup = get("Win32_ProcessStartup")?.SpawnInstance(0).map_err(|e| e.to_string())?;
        startup.Put(w!("ShowWindow"), 0, &VARIANT::from(0i32), 0).map_err(|e| format!("ShowWindow: {e}"))?;
        startup.Put(w!("CreateFlags"), 0, &VARIANT::from(8i32), 0).map_err(|e| format!("CreateFlags: {e}"))?;
        startup.Put(w!("PriorityClass"), 0, &VARIANT::from(0x4000i32), 0).map_err(|e| format!("PriorityClass: {e}"))?;
        let _ = startup.Put(w!("WinstationDesktop"), 0, &VARIANT::from(BSTR::from(r"WinSta0\Default")), 0);
        let class = get("Win32_Process")?;
        let mut in_sig: Option<IWbemClassObject> = None;
        class.GetMethod(w!("Create"), 0, &mut in_sig, std::ptr::null_mut()).map_err(|e| format!("GetMethod: {e}"))?;
        let params = in_sig.ok_or("Create has no input signature")?.SpawnInstance(0).map_err(|e| e.to_string())?;
        params.Put(w!("CommandLine"), 0, &VARIANT::from(BSTR::from(cmd)), 0).map_err(|e| format!("CommandLine: {e}"))?;
        params.Put(w!("CurrentDirectory"), 0, &VARIANT::from(BSTR::from(dir)), 0).map_err(|e| format!("CurrentDirectory: {e}"))?;
        let unk: windows::core::IUnknown = startup.cast().map_err(|e| e.to_string())?;
        params.Put(w!("ProcessStartupInformation"), 0, &VARIANT::from(unk), 0).map_err(|e| format!("ProcessStartupInformation: {e}"))?;
        let mut out: Option<IWbemClassObject> = None;
        svc.ExecMethod(
            &BSTR::from("Win32_Process"),
            &BSTR::from("Create"),
            WBEM_FLAG_RETURN_WBEM_COMPLETE,
            None::<&IWbemContext>,
            &params,
            Some(&mut out),
            None,
        )
        .map_err(|e| format!("Win32_Process.Create: {e}"))?;
        let out = out.ok_or("Create returned nothing")?;
        let mut rv = VARIANT::default();
        out.Get(w!("ReturnValue"), 0, &mut rv, None, None).map_err(|e| e.to_string())?;
        let code = i32::try_from(&rv).unwrap_or(-1);
        if code != 0 {
            return Err(format!("Win32_Process.Create returned {code}"));
        }
        let mut pid = VARIANT::default();
        out.Get(w!("ProcessId"), 0, &mut pid, None, None).map_err(|e| e.to_string())?;
        Ok(u32::try_from(&pid).or_else(|_| i32::try_from(&pid).map(|v| v as u32)).unwrap_or(0))
    }
}

// ---------------- master ----------------

struct PipeOut(Arc<Pipe>);

impl Outbox for PipeOut {
    fn send(&self, msg: serde_json::Value) {
        let mut line = msg.to_string();
        line.push('\n');
        let _ = self.0.write_all(line.as_bytes());
    }
}

pub struct MasterState {
    /// Connected pipe clients (stdio proxies).
    pub clients: AtomicUsize,
    pub last_activity: std::sync::Mutex<Instant>,
}

/// What keeps the master from leaving.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Busy {
    clients: usize,
    /// Tool calls running or waiting for a slot.
    calls: usize,
    http_requests: usize,
    /// HTTP sessions not expired yet.
    http_sessions: usize,
    targets: usize,
    /// Keep the master alive while an approved user-Chrome CDP WebSocket is open so Chrome does
    /// not ask for Allow again after an idle period.
    user_cdp: bool,
}

/// The master leaves once nothing has kept it busy for `limit`.
fn idle_exit_due(busy: Busy, quiet: Duration, limit: Duration) -> bool {
    busy == Busy::default() && quiet >= limit
}

/// The child session logs off on its own once no child targets or tool calls remain for `limit`.
fn child_idle_due(session_up: bool, child_targets: usize, calls: usize, quiet: Duration, limit: Duration) -> bool {
    session_up && child_targets == 0 && calls == 0 && quiet >= limit
}

pub fn run_master(inst: &Instance, build: impl FnOnce(Config) -> Arc<Engine>) -> i32 {
    crate::log::init("master");
    cleanup_old_binaries();
    #[cfg(windows)]
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    #[cfg(unix)]
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 5);
    }
    let sec = match UserOnly::new() {
        Ok(s) => s,
        Err(e) => {
            crate::log!("master: {e}");
            return 1;
        }
    };
    // The session agent checks which program serves its pipe; an elevated master must let it.
    if let Err(e) = crate::security::let_user_see_self() {
        crate::log!("master: {e}");
    }
    let name = inst.pipe();
    let first = match Pipe::server(&name, &sec, true) {
        Ok(p) => p,
        Err(e) => {
            crate::log!("master: {name} already owned ({e}); exiting");
            return 0;
        }
    };
    crate::log::init_trace();
    #[cfg(windows)]
    let ready = match ReadyEvent::create(inst) {
        Ok(r) => r,
        Err(e) => {
            crate::log!("master: {e}");
            return 1;
        }
    };
    let cfg = Config::load();
    crate::workers::POOL.set_base_limit(cfg.workers_limit);
    crate::workers::POOL.set_game_cap(crate::hud::resource_cap_reason(&cfg.games).is_some());
    crate::net::update_global_limits(cfg.net_max_mbps, cfg.host_burst_limit);
    let idle_exit = cfg.idle_exit_secs;
    let child_idle = cfg.child_idle_secs;
    let http_port = cfg.http_port;
    let engine = build(cfg);
    let state = Arc::new(MasterState { clients: AtomicUsize::new(0), last_activity: std::sync::Mutex::new(Instant::now()) });
    let http = if http_port != 0 { crate::transport::http::start(engine.clone(), state.clone(), http_port) } else { None };
    crate::agent::start_listener(inst.clone());
    crate::web::bridge::start_listener(inst.clone());
    #[cfg(windows)]
    ready.set();
    crate::log!("master ready on {name} (pid {})", std::process::id());
    {
        let (s, e) = (state.clone(), engine.clone());
        let limit = (idle_exit > 0).then(|| Duration::from_secs(idle_exit));
        let child_limit = (child_idle > 0).then(|| Duration::from_secs(child_idle));
        std::thread::Builder::new()
            .name("idle-watch".into())
            .spawn(move || idle_watch(s, e, http, limit, child_limit))
            .expect("spawn idle-watch");
    }
    let mut cur = first;
    loop {
        if let Err(e) = cur.accept() {
            crate::log!("accept: {e}");
            cur.close_now();
            cur = loop {
                match Pipe::server(&name, &sec, false) {
                    Ok(p) => break p,
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            };
            continue;
        }
        let next = loop {
            match Pipe::server(&name, &sec, false) {
                Ok(p) => break p,
                Err(e) => {
                    crate::log!("next pipe instance: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        let conn = Arc::new(std::mem::replace(&mut cur, next));
        let (e, s) = (engine.clone(), state.clone());
        std::thread::Builder::new().name("client".into()).spawn(move || serve_client(conn, e, s)).expect("spawn client");
    }
}

fn serve_client(conn: Arc<Pipe>, engine: Arc<Engine>, state: Arc<MasterState>) {
    let pid = conn.client_pid().unwrap_or(0);
    state.clients.fetch_add(1, Ordering::SeqCst);
    let sess = Session::new(engine, Arc::new(PipeOut(conn.clone())));
    crate::log!("client pid {pid} connected as session {}", sess.id);
    let mut reader = BufReader::with_capacity(1 << 16, &*conn);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                *state.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                sess.handle_text(&line);
            }
        }
    }
    sess.close();
    state.clients.fetch_sub(1, Ordering::SeqCst);
    *state.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    crate::log!("session {} closed", sess.id);
}

/// Every tick: drop expired HTTP sessions, log off an idle child session after `child_limit`, and
/// leave when nothing kept the master busy for `limit` (None: never).
fn idle_watch(
    state: Arc<MasterState>,
    engine: Arc<Engine>,
    http: Option<Arc<crate::transport::http::Server>>,
    limit: Option<Duration>,
    child_limit: Option<Duration>,
) {
    let mut tick = IDLE_TICK;
    if let Some(l) = limit {
        tick = tick.min(l);
    }
    if let Some(cl) = child_limit {
        tick = tick.min(cl);
    }
    let fast_tick = tick.min(Duration::from_secs(2));
    let mut last_full = Instant::now();
    let mut child_last_used = Instant::now();
    let cfg_path = crate::config::data_dir_path().join("config.json");
    let mut last_cfg_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
    loop {
        std::thread::sleep(fast_tick);
        crate::workers::POOL.set_game_cap(engine.resource_cap_active());
        let cur_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
        if cur_mtime != last_cfg_mtime {
            last_cfg_mtime = cur_mtime;
            let data_dir = crate::config::data_dir_path();
            let new_lim = crate::config::effective_workers_limit_from_disk(&data_dir);
            let new_mbps = crate::config::effective_net_max_mbps_from_disk(&data_dir);
            let new_host_burst = crate::config::effective_host_burst_limit_from_disk(&data_dir);
            crate::workers::POOL.set_base_limit(new_lim);
            crate::net::update_global_limits(new_mbps, new_host_burst);
            crate::log!(
                "reloaded workers_limit={new_lim} net_max_mbps={new_mbps} host_burst_limit={new_host_burst} from config.json"
            );
        }
        if last_full.elapsed() < tick {
            continue;
        }
        last_full = Instant::now();
        let (http_requests, http_sessions) = http.as_ref().map_or((0, 0), |h| h.load(Instant::now()));
        let w = crate::workers::POOL.stats();
        let calls = w.active + w.queued;
        if crate::child::session_id().is_some() {
            let child_targets = engine.held_child_targets();
            if child_targets > 0 || calls > 0 {
                child_last_used = Instant::now();
            } else if let Some(cl) = child_limit
                && child_idle_due(true, child_targets, calls, child_last_used.elapsed(), cl)
            {
                let _life = crate::child::LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                let w2 = crate::workers::POOL.stats();
                let calls2 = w2.active + w2.queued;
                if crate::child::session_id().is_some()
                    && calls2 == 0
                    && engine.held_child_targets() == 0
                {
                    let idle_s = child_last_used.elapsed().as_secs();
                    if crate::child::log_off(Duration::from_secs(20)) {
                        crate::log!("child session idle for {idle_s}s with no child targets; logged off");
                    } else {
                        crate::log!("child session idle for {idle_s}s with no child targets; logoff attempt failed");
                    }
                }
                child_last_used = Instant::now();
            }
        } else {
            child_last_used = Instant::now();
        }
        engine.reap_idle_user_tabs();
        let busy = Busy {
            clients: state.clients.load(Ordering::SeqCst),
            calls,
            http_requests,
            http_sessions,
            targets: engine.held_targets(),
            user_cdp: engine.has_live_user_cdp(),
        };
        if busy != Busy::default() {
            *state.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            continue;
        }
        let quiet = state.last_activity.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
        if let Some(limit) = limit
            && idle_exit_due(busy, quiet, limit)
        {
            crate::log!("master idle for {}s with nothing open; exiting", quiet.as_secs());
            engine.shutdown();
            crate::child::log_off(Duration::from_secs(20));
            std::process::exit(0);
        }
    }
}

const IDLE_TICK: Duration = Duration::from_secs(15);

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn test_instance(name: &str) -> Instance {
        Instance { name: format!("cua-test-{name}-{}", std::process::id()) }
    }

    #[test]
    fn only_an_unanswered_initialize_waits_for_the_next_master() {
        let mut s = ProxyShared { pipe: None, init_line: None, init_answered: false, pending_ids: Vec::new(), stdin_closed: false, failed: false };
        let ask = |s: &mut ProxyShared, line: &str| {
            let (is_init, id) = parse_client_line(line);
            s.asked(line, is_init, id.as_ref());
        };
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let call = |id: u32| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{}}}}"#);
        let id = |n: u32| serde_json::json!(n);

        ask(&mut s, init);
        ask(&mut s, &call(2));
        assert_eq!(s.take_lost(), (vec![id(2)], true), "the client still waits for its greeting");
        s.init_answered = true;
        assert_eq!(s.take_lost(), (vec![], false));

        // A client may count anew after the greeting.
        ask(&mut s, &call(1));
        ask(&mut s, &call(3));
        assert_eq!(s.take_lost(), (vec![id(1), id(3)], false), "a call gets the restart error, not the answer to initialize");
        assert!(restart_error_line(&id(1)).contains("-32000"));

        ask(&mut s, init);
        s.answered(&id(7));
        assert!(!s.init_answered);
        s.answered(&id(1));
        assert!(s.init_answered && s.pending_ids.is_empty());
        ask(&mut s, &call(1));
        s.answered(&id(1));
        ask(&mut s, &call(1));
        assert_eq!(s.take_lost(), (vec![id(1)], false));

        ask(&mut s, init);
        assert_eq!(s.take_lost(), (vec![], true), "a new greeting waits again");

        ask(&mut s, &call(4));
        assert!(s.withdraw(&id(4)) && !s.withdraw(&id(4)), "one answer to each request");
    }

    #[cfg(windows)]
    #[test]
    fn the_spawn_guard_lets_one_holder_in_at_a_time() {
        let inst = test_instance("guard");
        let held = SpawnGuard::acquire(&inst, Duration::ZERO).unwrap();
        let other = inst.clone();
        let refused = std::thread::spawn(move || SpawnGuard::acquire(&other, Duration::from_millis(100)).err()).join().unwrap();
        assert!(refused.is_some_and(|e| e.contains("starting the master")), "a second holder must time out");
        let unrelated = test_instance("guard-other");
        std::thread::spawn(move || SpawnGuard::acquire(&unrelated, Duration::ZERO).map(drop)).join().unwrap().unwrap();
        drop(held);
        std::thread::spawn(move || SpawnGuard::acquire(&inst, Duration::ZERO).map(drop)).join().unwrap().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_spawn_guard_whose_holder_died_can_be_taken() {
        let inst = test_instance("abandoned");
        let dead = inst.clone();
        std::thread::spawn(move || std::mem::forget(SpawnGuard::acquire(&dead, Duration::ZERO).unwrap())).join().unwrap();
        drop(SpawnGuard::acquire(&inst, Duration::from_secs(2)).unwrap());
        std::thread::spawn(move || SpawnGuard::acquire(&inst, Duration::ZERO).map(drop)).join().unwrap().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_set_ready_event_is_cleared_before_the_next_master() {
        let inst = test_instance("ready");
        let dying = ReadyEvent::create(&inst).unwrap();
        dying.set();
        let ready = ReadyEvent::create(&inst).unwrap();
        assert!(ready.wait(Duration::ZERO), "the event outlives its master while a handle is open");
        ready.reset();
        assert!(!ready.wait(Duration::ZERO));
    }

    #[cfg(windows)]
    #[test]
    fn only_a_server_that_may_be_exiting_is_worth_another_try() {
        for code in [5, 31, 87] {
            let e = unreadable_server(7, &std::io::Error::from_raw_os_error(code));
            assert!(matches!(e, ServerError::Unreadable(_)), "{code}");
            assert!(e.to_string().contains("pipe server 7 path") && e.to_string().contains("exiting or runs elevated"), "{e}");
        }
        assert!(matches!(unreadable_server(7, &std::io::Error::from_raw_os_error(8)), ServerError::Wrong(_)));
    }

    #[test]
    fn env_survives_the_command_line() {
        let vars = vec![
            ("CUA_DATA_DIR".to_string(), r"C:\Users\Ада\cua dir\".to_string()),
            ("CUA_NET_ALLOW".to_string(), "a.com, b.org".to_string()),
            ("CUA_X".to_string(), "say \"hi\" = ok".to_string()),
        ];
        let e = encode_env(vars.clone()).unwrap();
        assert!(e.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'), "{e}");
        assert_eq!(decode_env(&e), vars);
        assert_eq!(encode_env(Vec::new()), None);
        assert!(decode_env("not base64 !!").is_empty());
    }

    #[test]
    fn the_master_exits_only_after_a_quiet_spell_with_nothing_open() {
        let limit = Duration::from_secs(1800);
        let quiet = Duration::from_secs(1800);
        assert!(idle_exit_due(Busy::default(), quiet, limit));
        assert!(!idle_exit_due(Busy::default(), Duration::from_secs(1799), limit), "not quiet long enough");
        let held_by = [
            Busy { clients: 1, ..Busy::default() },
            Busy { calls: 1, ..Busy::default() },
            Busy { http_requests: 1, ..Busy::default() },
            Busy { http_sessions: 1, ..Busy::default() },
            Busy { targets: 1, ..Busy::default() },
            Busy { user_cdp: true, ..Busy::default() },
        ];
        for b in held_by {
            assert!(!idle_exit_due(b, quiet, limit), "{b:?}");
        }
    }

    #[test]
    fn the_child_session_logs_off_only_when_up_and_idle_without_child_targets_or_calls() {
        let limit = Duration::from_secs(300);
        assert!(child_idle_due(true, 0, 0, limit, limit));
        assert!(!child_idle_due(false, 0, 0, limit, limit), "no session to log off");
        assert!(!child_idle_due(true, 1, 0, limit, limit), "a child target is open");
        assert!(!child_idle_due(true, 0, 1, limit, limit), "a call is running");
        assert!(!child_idle_due(true, 0, 0, Duration::from_secs(299), limit), "not quiet long enough");
    }

    #[test]
    fn only_cua_settings_are_taken() {
        let e = encode_env(vec![("PATH".to_string(), "x".to_string()), ("CUA_HUD".to_string(), "0".to_string())]).unwrap();
        assert_eq!(decode_env(&e), vec![("CUA_HUD".to_string(), "0".to_string())]);
    }

    #[test]
    fn same_install_binary_allows_inplace_old_swap_only_in_same_dir() {
        assert!(same_install_binary(r"C:\app\cua-mcp.exe", r"C:\app\cua-mcp.exe"));
        assert!(same_install_binary(r"C:\app\cua-mcp.exe.old", r"C:\app\cua-mcp.exe"));
        assert!(same_install_binary(r"C:\app\cua-mcp.exe", r"C:\app\CUA-MCP.EXE.OLD"));
        assert!(same_install_binary(r"C:\app\cua-mcp.exe.old.224919", r"C:\app\cua-mcp.exe"));
        assert!(same_install_binary(r"C:\app\cua-mcp.exe.old-20261205213251", r"C:\app\cua-mcp.exe"));
        assert!(!same_install_binary(r"C:\other\cua-mcp.exe.old", r"C:\app\cua-mcp.exe"));
        assert!(!same_install_binary(r"C:\app\evil.exe", r"C:\app\cua-mcp.exe"));
    }

    #[test]
    fn backup_binary_filter_matches_old_and_prev_variants_without_touching_live_files() {
        assert!(is_backup_binary_name("cua-mcp.exe", "cua-mcp.exe.old"));
        assert!(is_backup_binary_name("cua-mcp.exe", "cua-mcp.exe.old.224919"));
        assert!(is_backup_binary_name("cua-mcp.exe", "cua-mcp.exe.old-20261205213251"));
        assert!(is_backup_binary_name("cua-mcp.exe", "cua-mcp.old.exe"));
        assert!(is_backup_binary_name("cua-mcp.exe", "cua-mcp.exe.prev"));
        assert!(is_backup_binary_name("cua-mcp.exe", "cua-mcp.prev-1.exe"));
        assert!(!is_backup_binary_name("cua-mcp.exe", "cua-mcp.exe"));
        assert!(!is_backup_binary_name("cua-mcp.exe", "CUA-MCP.EXE"));
        assert!(!is_backup_binary_name("cua-mcp.exe", "cua_vfocus.dll"));
    }

    #[test]
    fn proxy_line_parsers_track_init_requests_and_responses() {
        let (is_init, id) = parse_client_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        assert!(is_init);
        assert_eq!(id, Some(serde_json::json!(1)));
        let (is_init2, id2) = parse_client_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert!(!is_init2);
        assert_eq!(id2, None);
        assert_eq!(response_id_of(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#), Some(serde_json::json!(7)));
        assert_eq!(response_id_of(r#"{"jsonrpc":"2.0","id":7,"method":"elicitation/create"}"#), None);
        let err: serde_json::Value = serde_json::from_str(&restart_error_line(&serde_json::json!(9))).unwrap();
        assert_eq!(err["id"], 9);
        assert_eq!(err["error"]["code"], -32000);
    }
}
