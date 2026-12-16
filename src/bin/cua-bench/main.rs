//! Automatic test bench for cua-mcp: cross-platform Win11 + Linux/WSL2 profiles.

#[cfg(windows)]
mod audit;
#[cfg(windows)]
mod detect;
#[cfg(windows)]
mod e2e;
#[cfg(windows)]
mod gpumem;
#[cfg(windows)]
mod hud;
#[cfg(windows)]
mod isolate;
#[cfg(windows)]
mod live;
#[cfg(windows)]
mod menus;
mod site;
#[cfg(windows)]
mod watchdog;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use cua_mcp::client::{Client, Elicit};
use serde_json::{Value, json};

struct Report {
    rows: Vec<(String, bool, String)>,
}

impl Report {
    fn new() -> Self {
        Report { rows: Vec::new() }
    }
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        self.rows.push((name.to_string(), ok, detail));
    }
    fn finish(&self) -> i32 {
        let failed = self.rows.iter().filter(|r| !r.1).count();
        println!("== {} checks, {} failed", self.rows.len(), failed);
        if failed == 0 { 0 } else { 1 }
    }
}

fn exe() -> String {
    let me = std::env::current_exe().unwrap();
    let name = if cfg!(windows) { "cua-mcp.exe" } else { "cua-mcp" };
    me.with_file_name(name).to_string_lossy().into_owned()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

struct TestInstance {
    envs: Vec<(&'static str, String)>,
    dir: std::path::PathBuf,
    port: u16,
}

impl TestInstance {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cua-bench-{tag}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let port = free_port();
        let envs = vec![
            ("CUA_INSTANCE", format!("cua-bench-{tag}-{}", std::process::id())),
            ("CUA_DATA_DIR", dir.to_string_lossy().into_owned()),
            ("CUA_HTTP_PORT", port.to_string()),
        ];
        TestInstance { envs, dir, port }
    }

    fn client(&self, elicit: Elicit) -> Result<Client, String> {
        Client::spawn(&exe(), &[], &self.envs, elicit)
    }
}

impl Drop for TestInstance {
    fn drop(&mut self) {
        remove_dir_patiently(&self.dir);
    }
}

/// Remove a bench's folder once the processes that wrote into it (a master just killed, its
/// browser, its agent) have let go of their files: a first try right after a kill fails halfway.
fn remove_dir_patiently(dir: &std::path::Path) {
    let until = Instant::now() + Duration::from_secs(5);
    while dir.exists() && std::fs::remove_dir_all(dir).is_err() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn status(c: &Client) -> Value {
    c.request("cua/status", json!({}), Duration::from_secs(10)).map(|v| v["result"].clone()).unwrap_or(Value::Null)
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, 0);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    if pid != 0 {
        let _ = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).output();
    }
}

#[cfg(windows)]
fn first_line(t: &str) -> String {
    t.lines().next().unwrap_or("").to_string()
}

#[cfg(windows)]
fn observe_p95(c: &Client, id: &str, n: usize) -> (f64, f64) {
    let _ = stats(c, true);
    for _ in 0..n {
        let _ = c.call("observe", json!({"target_id": id}));
    }
    let s = stats(c, true);
    (s["observe"]["p50_ms"].as_f64().unwrap_or(f64::MAX), s["observe"]["p95_ms"].as_f64().unwrap_or(f64::MAX))
}

#[cfg(windows)]
const WINUI_APP: &str = "Microsoft.WinUI3ControlsGallery_8wekyb3d8bbwe!App";
#[cfg(windows)]
const WINUI_EXE: &str = "WinUIGallery.exe";
#[cfg(windows)]
const QPROMPT: &str = r"C:\Program Files\qprompt 2.0.1\bin\QPrompt.exe";

#[cfg(windows)]
fn pids_of(exe: &str) -> Vec<u32> {
    cua_mcp::win::running_processes().into_iter().filter(|(_, n)| n.eq_ignore_ascii_case(exe)).map(|(p, _)| p).collect()
}

#[cfg(windows)]
fn describe_pids(exe: &str) -> String {
    let parents = cua_mcp::win::processes_with_parents();
    let names = cua_mcp::win::running_processes();
    let now = cua_mcp::win::now_filetime();
    let list: Vec<String> = pids_of(exe)
        .into_iter()
        .map(|p| {
            let parent = parents.iter().find(|(q, _)| *q == p).map_or(0, |(_, pp)| *pp);
            let pname = names.iter().find(|(q, _)| *q == parent).map_or("?", |(_, n)| n.as_str());
            let age = cua_mcp::win::process_started(p).map_or(-1, |s| (now.saturating_sub(s) / 10_000) as i64);
            format!("{p} (session {:?}, parent {parent} {pname}, started {age} ms ago)", cua_mcp::win::session_of(p))
        })
        .collect();
    format!("[{}]", list.join(", "))
}

#[cfg(windows)]
struct ScreenWatch {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::JoinHandle<(Vec<String>, u32)>,
}

#[cfg(windows)]
impl ScreenWatch {
    fn start(exes: &'static [&'static str]) -> ScreenWatch {
        use std::sync::atomic::Ordering;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::spawn(move || {
            let screen = unsafe {
                let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
                RECT { left: x, top: y, right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN), bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN) }
            };
            let mut seen: Vec<String> = Vec::new();
            let mut on_ms = 0u32;
            while !s.load(Ordering::SeqCst) {
                let t0 = Instant::now();
                let mut on = false;
                for (pid, name) in cua_mcp::win::running_processes() {
                    if !exes.iter().any(|e| name.eq_ignore_ascii_case(e)) {
                        continue;
                    }
                    for h in cua_mcp::win::windows_of(pid) {
                        if !unsafe { IsWindowVisible(h) }.as_bool() || cua_mcp::win::is_minimized(h) {
                            continue;
                        }
                        let Some(rc) = cua_mcp::win::frame_bounds(h) else { continue };
                        let big = rc.right - rc.left >= 50 && rc.bottom - rc.top >= 50;
                        let shown = rc.left < screen.right && rc.right > screen.left && rc.top < screen.bottom && rc.bottom > screen.top;
                        if big && shown {
                            on = true;
                            let d = format!("{name} \"{}\" at {},{}", cua_mcp::win::title(h), rc.left, rc.top);
                            if !seen.contains(&d) {
                                seen.push(d);
                            }
                        }
                    }
                }
                if on {
                    on_ms += t0.elapsed().as_millis().max(15) as u32;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            (seen, on_ms)
        });
        ScreenWatch { stop, thread }
    }

    fn stop(self) -> (Vec<String>, u32) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.thread.join().unwrap_or_default()
    }
}

fn http(port: u16, method: &str, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return (0, String::new(), String::new()) };
    let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
    let mut req = format!("{method} /mcp HTTP/1.1\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    let _ = s.write_all(req.as_bytes());
    let mut raw = Vec::new();
    let res = s.read_to_end(&mut raw);
    let out = String::from_utf8_lossy(&raw).into_owned();
    if std::env::var_os("CUA_BENCH_HTTP_DEBUG").is_some() {
        println!("http {method}: {} bytes, read {res:?}: {}", raw.len(), out.chars().take(300).collect::<String>().replace("\r\n", " | "));
    }
    let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
    let code = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (code, head.to_string(), body.to_string())
}

fn phase0() -> i32 {
    let mut r = Report::new();
    let ti = TestInstance::new("p0");
    let a = match ti.client(Elicit::Unsupported) {
        Ok(c) => c,
        Err(e) => {
            r.check("client A initializes through the proxy", false, e);
            return r.finish();
        }
    };
    let sa = status(&a);
    let master = sa["pid"].as_u64().unwrap_or(0) as u32;
    r.check("client A initializes through the proxy", master != 0, format!("master pid {master}"));
    r.check("master is a separate detached process", master != a.pid() && master != std::process::id(), format!("proxy {} master {master}", a.pid()));
    let b = ti.client(Elicit::Unsupported).expect("client B");
    let sb = status(&b);
    r.check(
        "two stdio clients share one master",
        sb["pid"].as_u64() == Some(master as u64) && sb["sessions"].as_u64() == Some(2),
        format!("B sees master {} with {} sessions", sb["pid"], sb["sessions"]),
    );
    let tools = b.list_tools().unwrap_or(Value::Null);
    let names: Vec<&str> = tools.as_array().map(|a| a.iter().filter_map(|t| t["name"].as_str()).collect()).unwrap_or_default();
    r.check("6 tools listed", names == ["target", "observe", "act", "vision", "net", "skill"], format!("{names:?}"));
    let schema = serde_json::to_string(&tools).unwrap_or_default();
    r.check(
        "schemas are flat and <= 5400 B (no oneOf/anyOf/allOf/$ref)",
        !["oneOf", "anyOf", "allOf", "$ref"].iter().any(|k| schema.contains(k)) && schema.len() <= 5400,
        format!("{} bytes ~{} tokens", schema.len(), schema.len().div_ceil(3)),
    );
    a.close();
    let t = Instant::now();
    let mut alive = false;
    while t.elapsed() < Duration::from_secs(5) {
        let s = status(&b);
        if s["pid"].as_u64() == Some(master as u64) && s["sessions"].as_u64() == Some(1) {
            alive = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    r.check("closing client A keeps the master and client B alive", alive, format!("after {}ms", t.elapsed().as_millis()));
    r.check("client B still works", b.list_tools().is_ok(), "tools/list ok");

    // HTTP transport
    let token = std::fs::read_to_string(ti.dir.join("http-token")).unwrap_or_default().trim().to_string();
    let host = format!("127.0.0.1:{}", ti.port);
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"bench","version":"1"}}}).to_string();
    let bearer = format!("Bearer {token}");
    let (c1, _, _) = http(ti.port, "POST", &[("Host", &host), ("Content-Type", "application/json")], &init);
    r.check("HTTP without token -> 403", c1 == 403, format!("{c1}"));
    let (c2, _, _) = http(ti.port, "POST", &[("Host", &host), ("Authorization", "Bearer wrong"), ("Content-Type", "application/json")], &init);
    r.check("HTTP with wrong token -> 403", c2 == 403, format!("{c2}"));
    let (c3, _, _) = http(
        ti.port,
        "POST",
        &[("Host", &host), ("Authorization", &bearer), ("Origin", "https://evil.example"), ("Content-Type", "application/json")],
        &init,
    );
    r.check("HTTP with foreign Origin -> 403", c3 == 403, format!("{c3}"));
    let (c4, _, _) = http(ti.port, "POST", &[("Host", "evil.example"), ("Authorization", &bearer), ("Content-Type", "application/json")], &init);
    r.check("HTTP with rebinding Host -> 403", c4 == 403, format!("{c4}"));
    let t5 = Instant::now();
    let (c5, head, body) = http(
        ti.port,
        "POST",
        &[("Host", &host), ("Authorization", &bearer), ("Accept", "application/json, text/event-stream"), ("Content-Type", "application/json")],
        &init,
    );
    let ms5 = t5.elapsed().as_millis();
    r.check("HTTP honors Connection: close (the reply ends the connection)", c5 != 0 && ms5 < 2000, format!("{ms5} ms"));
    let sid = head
        .lines()
        .find_map(|l| l.strip_prefix("Mcp-Session-Id: ").map(str::to_string))
        .unwrap_or_default();
    r.check("HTTP with token initializes", c5 == 200 && !sid.is_empty() && body.contains("protocolVersion"), format!("{c5} session {sid}"));
    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}).to_string();
    let (c6, _, body6) = http(
        ti.port,
        "POST",
        &[("Host", &host), ("Authorization", &bearer), ("Mcp-Session-Id", &sid), ("Content-Type", "application/json")],
        &list,
    );
    r.check("HTTP tools/list in session", c6 == 200 && body6.contains("\"act\""), format!("{c6}"));
    let (c7, _, _) = http(ti.port, "POST", &[("Host", &host), ("Authorization", &bearer), ("Mcp-Session-Id", "nope")], &list);
    r.check("HTTP unknown session -> 404", c7 == 404, format!("{c7}"));
    let tok_acl = token_acl(&ti.dir.join("http-token"));
    r.check("token file is readable by the user only", tok_acl.0, tok_acl.1);

    b.close();
    kill_pid(master);
    r.finish()
}

/// (only one ACE for the current user, description)
#[cfg(windows)]
fn token_acl(path: &std::path::Path) -> (bool, String) {
    let out = std::process::Command::new("icacls").arg(path).output();
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).to_string();
            let aces: Vec<&str> = s.lines().filter(|l| l.contains(":(")).collect();
            (aces.len() == 1, aces.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" | "))
        }
        Err(e) => (false, e.to_string()),
    }
}

#[cfg(unix)]
fn token_acl(path: &std::path::Path) -> (bool, String) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(m) => {
            let mode = m.permissions().mode() & 0o777;
            (mode == 0o600, format!("{mode:04o}"))
        }
        Err(e) => (false, e.to_string()),
    }
}

/// What the model knows about a target's elements, kept current from full lists and deltas.
#[derive(Default)]
struct Book {
    els: BTreeMap<u32, (String, String)>,
    rev: u64,
}

impl Book {
    fn absorb(&mut self, text: &str) {
        for line in text.lines() {
            if let Some(r) = line.split(" rev ").nth(1).and_then(|s| s.split_whitespace().next()).and_then(|n| n.parse().ok())
                && (line.starts_with('t') || line.starts_with('w') || line.starts_with('s')) {
                    self.rev = r;
                    if !line.contains("since") && !line.contains("unchanged") && !line.contains("find") {
                        self.els.clear();
                    }
                }
            if let Some(rest) = line.strip_prefix('-') {
                for id in rest.split(',') {
                    if let Ok(n) = id.trim().trim_start_matches('[').trim_end_matches(']').parse::<u32>() {
                        self.els.remove(&n);
                    }
                }
                continue;
            }
            let l = line.trim_start_matches(['+', '~']);
            let Some(l) = l.strip_prefix('[') else { continue };
            let Some((id, rest)) = l.split_once("] ") else { continue };
            let Ok(id) = id.parse::<u32>() else { continue };
            let (role, after) = rest.split_once(' ').unwrap_or((rest, ""));
            let name = after.strip_prefix('"').and_then(|a| a.split_once('"')).map(|(n, _)| n).unwrap_or("");
            self.els.insert(id, (role.to_string(), name.to_string()));
        }
    }

    fn find(&self, role: &str, name: &str) -> Option<u32> {
        self.els.iter().find(|(_, (r, n))| r == role && n == name).map(|(id, _)| *id)
    }
}

#[cfg(windows)]
fn all_chrome_windows() -> Vec<windows::Win32::Foundation::HWND> {
    cua_mcp::win::running_processes()
        .into_iter()
        .filter(|(_, n)| n == "chrome.exe" || n == "msedge.exe")
        .flat_map(|(pid, _)| cua_mcp::win::windows_of(pid))
        .filter(|h| cua_mcp::win::class(*h).starts_with("Chrome_WidgetWin"))
        .collect()
}

/// Programs Task Scheduler started in the last `window` (its Operational log, event 129), for
/// tasks outside `\Microsoft\` and other than cua-mcp's: task path and process id.
#[cfg(windows)]
fn task_launches(window: Duration) -> Result<Vec<(String, u32)>, String> {
    use std::os::windows::process::CommandExt;
    let q = format!("*[System[(EventID=129) and TimeCreated[timediff(@SystemTime) <= {}]]]", window.as_millis());
    let out = std::process::Command::new("wevtutil")
        .args(["qe", "Microsoft-Windows-TaskScheduler/Operational", &format!("/q:{q}"), "/f:xml"])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("wevtutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("the Task Scheduler log is not readable: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let xml = String::from_utf8_lossy(&out.stdout);
    let field = |e: &str, name: &str| e.split(&format!("<Data Name='{name}'>")).nth(1).and_then(|x| x.split('<').next()).map(str::to_string);
    Ok(xml
        .split("<Event ")
        .skip(1)
        .filter_map(|e| Some((field(e, "TaskName")?, field(e, "ProcessID")?.parse().ok()?)))
        .filter(|(t, _): &(String, u32)| !t.starts_with(r"\Microsoft\") && !t.trim_start_matches('\\').starts_with(cua_mcp::child_logon::AGENT_TASK_PREFIX))
        .collect())
}

/// Processes in `session` that a logon task's program launched in `window` is, or started.
#[cfg(windows)]
fn logon_task_leftovers(session: u32, window: Duration) -> Result<Vec<String>, String> {
    let launched = task_launches(window)?;
    let pids: std::collections::HashMap<u32, String> = launched.into_iter().map(|(t, p)| (p, t)).collect();
    Ok(cua_mcp::win::processes_with_parents()
        .into_iter()
        .filter(|(pid, ppid)| (pids.contains_key(pid) || pids.contains_key(ppid)) && cua_mcp::win::session_of(*pid) == Some(session))
        .map(|(pid, ppid)| format!("{} pid {pid} ({})", pids.get(&pid).or(pids.get(&ppid)).cloned().unwrap_or_default(), cua_mcp::win::process_path(pid)))
        .collect())
}

/// Lines of the test instance's logs that contain `needle`.
#[cfg(windows)]
fn master_log_lines(ti: &TestInstance, needle: &str) -> Vec<String> {
    std::fs::read_dir(ti.dir.join("logs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .flat_map(|s| s.lines().filter(|l| l.contains(needle)).map(str::to_string).collect::<Vec<_>>())
        .collect()
}

/// Windows the test instance's own browser (its profile is in the instance folder) showed on the
/// user's desktop.
#[cfg(windows)]
fn agent_browser_shows(w: &watchdog::WatchLog, ti: &TestInstance) -> Vec<String> {
    let profile = ti.dir.join("chrome-profile").to_string_lossy().to_lowercase();
    w.browser_shows.iter().filter(|s| s.cmd.to_lowercase().contains(&profile)).map(|s| s.line.clone()).collect()
}

/// Failed Windows sign-ins (Security log event 4625) a browser made in the last `window`; Err if
/// the log cannot be read (it needs an elevated run).
#[cfg(windows)]
fn browser_failed_signins(window: Duration) -> Result<Vec<String>, String> {
    use std::os::windows::process::CommandExt;
    let q = format!("*[System[(EventID=4625) and TimeCreated[timediff(@SystemTime) <= {}]]]", window.as_millis());
    let out = std::process::Command::new("wevtutil")
        .args(["qe", "Security", &format!("/q:{q}"), "/f:xml"])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("wevtutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("the Security log is not readable (run elevated): {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let xml = String::from_utf8_lossy(&out.stdout);
    Ok(xml
        .split("<Event ")
        .skip(1)
        .filter_map(|e| {
            let path = e.split("<Data Name='ProcessName'>").nth(1)?.split('<').next()?;
            let exe = path.rsplit('\\').next()?.to_lowercase();
            let at = e.split("SystemTime='").nth(1)?.split('\'').next()?;
            (exe == "chrome.exe" || exe == "msedge.exe").then(|| format!("{at} {exe}"))
        })
        .collect())
}

/// This account's lockout counter (failed sign-ins) and its count of sign-ins, which a user can
/// read without elevation.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct SigninCounters {
    bad: u64,
    logons: u64,
}

#[cfg(windows)]
fn signin_counters() -> Result<SigninCounters, String> {
    use std::os::windows::process::CommandExt;
    let script = "$me = [Security.Principal.WindowsIdentity]::GetCurrent().Name; \
        Get-CimInstance Win32_NetworkLoginProfile | Where-Object Name -eq $me | \
        ForEach-Object { '{0} {1}' -f $_.BadPasswordCount, $_.NumberOfLogons }";
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("powershell: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut n = text.split_whitespace().map(str::parse::<u64>);
    match (n.next(), n.next()) {
        (Some(Ok(bad)), Some(Ok(logons))) => Ok(SigninCounters { bad, logons }),
        _ => Err(format!("this account's sign-in counters are not readable: {:?}", text.trim())),
    }
}

/// Watches for failed Windows sign-ins during a bench: the Security log when it is readable,
/// else the account's lockout counter between the start and `browser_started`.
#[cfg(windows)]
struct SigninWatch {
    since: Instant,
    before: Result<SigninCounters, String>,
    after: Option<Result<SigninCounters, String>>,
}

#[cfg(windows)]
impl SigninWatch {
    fn start() -> SigninWatch {
        SigninWatch { since: Instant::now(), before: signin_counters(), after: None }
    }

    /// The agent's browser is up (it tries the password only at its start): a later sign-in, such
    /// as the child session's, resets the lockout counter, so the counter is read now.
    fn browser_started(&mut self) {
        self.after = Some(signin_counters());
    }

    /// Failed sign-ins seen and where they were read, or why none can be vouched for.
    fn failures(&self) -> Result<(Vec<String>, String), String> {
        let log = match browser_failed_signins(self.since.elapsed() + Duration::from_secs(2)) {
            Ok(v) => return Ok((v, "Security log".into())),
            Err(e) => e,
        };
        let before = self.before.clone().map_err(|e| format!("{log}; {e}"))?;
        let after = self.after.clone().unwrap_or_else(signin_counters).map_err(|e| format!("{log}; {e}"))?;
        let seen = counter_failures(before, after).map_err(|e| format!("{log}; {e}"))?;
        Ok((seen, format!("Security log not readable without elevation; lockout counter {} -> {}", before.bad, after.bad)))
    }
}

/// Failed sign-ins between two readings of the account's counters. A sign-in in between resets
/// the lockout counter, so then nothing can be said.
#[cfg(windows)]
fn counter_failures(before: SigninCounters, after: SigninCounters) -> Result<Vec<String>, String> {
    if after.logons != before.logons {
        return Err(format!("a sign-in between the readings reset the lockout counter ({} -> {} sign-ins)", before.logons, after.logons));
    }
    Ok(if after.bad > before.bad {
        vec![format!("the account's lockout counter rose {} -> {}", before.bad, after.bad)]
    } else {
        Vec::new()
    })
}

/// The check that the agent's browser never tried the user's Windows password.
#[cfg(windows)]
fn check_no_failed_signins(r: &mut Report, watch: &SigninWatch) {
    let got = watch.failures();
    r.check(
        "the agent's browser made no failed Windows sign-in (Security log 4625, or the account's lockout counter)",
        got.as_ref().is_ok_and(|(v, _)| v.is_empty()),
        match got {
            Ok((v, from)) if v.is_empty() => format!("none ({from})"),
            Ok((v, from)) => format!("{} ({from})", v.join("; ")),
            Err(e) => e,
        },
    );
}

fn act(c: &Client, tid: &str, rev: u64, steps: Value) -> Result<(bool, String), String> {
    c.call("act", json!({"target_id": tid, "rev": rev, "steps": steps}))
}

fn stats(c: &Client, reset: bool) -> Value {
    c.request("cua/stats", json!({"reset": reset}), Duration::from_secs(10)).map(|v| v["result"].clone()).unwrap_or(Value::Null)
}

fn web20(mode: &str) -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let mut ti = TestInstance::new("w20");
    ti.envs.push(("CUA_CHROME_MODE", mode.to_string()));
    #[cfg(windows)]
    let watch = watchdog::start();
    let t0 = Instant::now();
    #[cfg(windows)]
    let signins = SigninWatch::start();
    let c = match ti.client(Elicit::Accept) {
        Ok(c) => c,
        Err(e) => {
            r.check("client starts", false, e);
            return r.finish();
        }
    };
    let _ = c.list_tools();
    let mut book = Book::default();
    let url = format!("http://127.0.0.1:{port}/");
    let mut run = || -> Result<(String, String), String> {
        let (err, t) = c.call("target", json!({"action": "open_url", "url": url}))?;
        if err {
            return Err(format!("open_url: {t}"));
        }
        let tid = t.split_whitespace().next().unwrap_or("").to_string();
        println!("--- call 1 (open_url) ->\n{t}");
        book.absorb(&t);
        let id = |role: &str, name: &str| book.find(role, name).ok_or_else(|| format!("no {role} \"{name}\" in:\n{t}"));
        let steps = json!([
            {"op": "type", "id": id("input", "Email")?, "text": "ada@example.com"},
            {"op": "type", "id": id("input", "Password")?, "text": "secret1"},
            {"op": "click", "id": id("check", "Remember me")?},
            {"op": "click", "id": id("btn", "Sign in")?, "expect": "text:Products"}
        ]);
        let mut last = String::new();
        let calls = [
            steps,
            json!([
                {"op": "type", "name": "Search", "text": "lamp"},
                {"op": "key", "key": "Enter", "expect": "text:Desk Lamp"},
                {"op": "select", "name": "Sort by", "text": "Price: low to high"},
                {"op": "click", "name": "Add Desk Lamp to cart"},
                {"op": "click", "name": "Add Floor Lamp to cart"},
                {"op": "click", "name": "Cart (2)", "expect": "text:Total"}
            ]),
            json!([
                {"op": "click", "name": "Checkout", "expect": "text:Shipping"},
                {"op": "type", "name": "Full name", "text": "Ada Lovelace"},
                {"op": "type", "name": "Address", "text": "1 Main St"},
                {"op": "select", "name": "City", "text": "Paris"},
                {"op": "click", "name": "Courier"}
            ]),
            json!([
                {"op": "click", "name": "Place order", "expect": "text:Place the order"},
                {"op": "click", "name": "Confirm"},
                {"op": "wait_for", "text": "Order #"},
                {"op": "assert", "expect": "text:Thank you"}
            ]),
        ];
        for (i, s) in calls.into_iter().enumerate() {
            let (err, t) = act(&c, &tid, book.rev, s)?;
            println!("--- call {} (act) ->\n{t}", i + 2);
            book.absorb(&t);
            if err {
                return Err(format!("call {} failed: {t}", i + 2));
            }
            last = t;
        }
        Ok((tid, last))
    };
    let res = run();
    let elapsed = t0.elapsed();
    let ok = res.is_ok();
    let m = c.meter.lock().unwrap().clone();
    let steps_total = 1 + 4 + 6 + 5 + 4;
    r.check("20-step web scenario succeeds", ok, match &res {
        Ok((_, last)) => format!("{steps_total} steps in {:.1}s; last: {}", elapsed.as_secs_f64(), last.lines().next().unwrap_or("")),
        Err(e) => e.clone(),
    });
    r.check("<= 5 MCP tool calls", m.calls <= 5, format!("{} calls", m.calls));
    r.check(
        "<= 6000 tokens incl. schemas (bytes/3 estimate)",
        m.tokens() <= 6000,
        format!("{} tokens = schemas {}B + results {}B", m.tokens(), m.schema_bytes, m.result_bytes),
    );
    for (name, bytes, el) in &m.per_call {
        println!("  {name}: {bytes}B in {}ms", el.as_millis());
    }
    if let Ok((tid, _)) = &res {
        // Latency of observe deltas on an unchanged page, measured inside the engine.
        let _ = stats(&c, true);
        for _ in 0..100 {
            let _ = c.call("observe", json!({"target_id": tid}));
        }
        let s = stats(&c, true);
        let p95 = s["observe"]["p95_ms"].as_f64().unwrap_or(f64::MAX);
        r.check("observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {} ms, p95 {p95} ms (n=100)", s["observe"]["p50_ms"]));
        // A step on an unchanged page: act overhead.
        for _ in 0..50 {
            let _ = c.call("act", json!({"target_id": tid, "steps": [{"op": "assert", "expect": "text:Thank you"}]}));
        }
        let s = stats(&c, true);
        let ap95 = s["act"]["p95_ms"].as_f64().unwrap_or(f64::MAX);
        r.check("act step <= 50 ms p95", ap95 <= 50.0, format!("p50 {} ms, p95 {ap95} ms (n=50)", s["act"]["p50_ms"]));
        match web_steps_and_deltas(&ti, &c, &url, 30) {
            Ok(w) => {
                println!("    act, a type step that changes the page: p50 {} ms, p95 {} ms (n={})", w.typing["act"]["p50_ms"], w.typing["act"]["p95_ms"], w.n);
                println!("    act, a click step that changes the page: p50 {} ms, p95 {} ms (n={})", w.clicking["act"]["p50_ms"], w.clicking["act"]["p95_ms"], w.n);
                println!(
                    "    observe of a change made since the last look: p50 {} / {} ms, p95 {} / {} ms after a type / click (n={} each); {} of {} reported it",
                    w.typing["observe"]["p50_ms"],
                    w.clicking["observe"]["p50_ms"],
                    w.typing["observe"]["p95_ms"],
                    w.clicking["observe"]["p95_ms"],
                    w.n,
                    w.deltas,
                    2 * w.n
                );
            }
            Err(e) => println!("    act and observe on a changing page not measured: {e}"),
        }
    }
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    #[cfg(windows)]
    if mode == "parked" {
        // Agent windows sit on the agent's own desktop, off every monitor there, not minimized;
        // none on the user's desktop.
        fn shop_windows() -> Vec<String> {
            all_chrome_windows()
                .into_iter()
                .filter(|h| cua_mcp::win::title(*h).starts_with("Shop"))
                .map(|h| {
                    let r = cua_mcp::win::frame_bounds(h).unwrap_or_default();
                    format!("{}x{} at {},{} min={}", r.right - r.left, r.bottom - r.top, r.left, r.top, cua_mcp::win::is_minimized(h))
                })
                .collect()
        }
        let on_users = shop_windows();
        let wins = cua_mcp::win::on_desktop(&cua_mcp::web::chrome::web_desktop(master), shop_windows).unwrap_or_else(|e| vec![e]);
        let parked = on_users.is_empty() && !wins.is_empty() && wins.iter().all(|w| w.contains(" at -1") && w.ends_with("min=false"));
        r.check(
            "parked agent window is on the agent's desktop, off-screen and not minimized; none on yours",
            parked,
            format!("agent desktop: {}; yours: {}", wins.join("; "), on_users.join("; ")),
        );
    }
    c.close();
    kill_pid(master);
    #[cfg(windows)]
    {
        let w = watch.stop();
        let v = w.violations();
        for f in &w.fg {
            println!("fg {} ms -> {} \"{}\" ({}) user_caused={} undo={}", f.at_ms, f.process, f.title, f.class, f.user_caused, f.undo);
        }
        for s in &w.browser_shows {
            println!("{}", s.line);
        }
        let ours = agent_browser_shows(&w, &ti);
        r.check(
            "the agent browser showed no window on your desktop",
            ours.is_empty(),
            if ours.is_empty() { format!("{} windows of other browsers", w.browser_shows.len()) } else { ours.join("; ") },
        );
        check_no_failed_signins(&mut r, &signins);
        r.check(
            "FocusWatchdog: 0 violations",
            v.is_empty(),
            if v.is_empty() { format!("{} fg changes all user-caused, {} user input events", w.fg.len(), w.user_events) } else { v.join("; ") },
        );
    }
    r.finish()
}

/// Engine-side `cua/stats` of a series of steps that change a page, and how many of the observes
/// that followed them reported a change.
struct WebSteps {
    typing: Value,
    clicking: Value,
    deltas: usize,
    n: usize,
}

/// On a fresh sign-in form, a second client types and clicks `n` times each; after every step
/// `c`, whose last look predates it, observes the change.
fn web_steps_and_deltas(ti: &TestInstance, c: &Client, url: &str, n: usize) -> Result<WebSteps, String> {
    let (err, t) = c.call("target", json!({"action": "open_url", "url": url}))?;
    if err {
        return Err(format!("open_url: {t}"));
    }
    let tid = first_token(&t);
    let b = ti.client(Elicit::Accept)?;
    let res = (|| -> Result<WebSteps, String> {
        let (err, seen) = b.call("observe", json!({"target_id": tid}))?;
        if err {
            return Err(format!("observe: {seen}"));
        }
        let mut book = Book::default();
        book.absorb(&seen);
        let email = book.find("input", "Email").ok_or_else(|| format!("no input \"Email\" in:\n{seen}"))?;
        let remember = book.find("check", "Remember me").ok_or_else(|| format!("no check \"Remember me\" in:\n{seen}"))?;
        let mut deltas = 0;
        let mut series = |step: &dyn Fn(usize) -> Value| -> Result<Value, String> {
            let _ = stats(c, true);
            for i in 0..n {
                let (err, t) = b.call("act", json!({"target_id": tid, "steps": [step(i)]}))?;
                if err {
                    return Err(format!("act: {t}"));
                }
                let (_, t) = c.call("observe", json!({"target_id": tid}))?;
                if !t.contains(" unchanged since ") {
                    deltas += 1;
                }
            }
            Ok(stats(c, true))
        };
        let typing = series(&|i| json!({"op": "type", "id": email, "text": format!("user{i}@example.com")}))?;
        let clicking = series(&|_| json!({"op": "click", "id": remember}))?;
        Ok(WebSteps { typing, clicking, deltas, n })
    })();
    // The second client holds the tab's lease, so it closes it.
    let _ = b.call("target", json!({"action": "close", "target_id": tid}));
    b.close();
    res
}

/// net policy, leases, dialogs, skills, text/find modes on the shop.
fn webx() -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let mut ti = TestInstance::new("wx");
    ti.envs.push(("CUA_CHROME_MODE", "headless".into()));
    let base = format!("http://127.0.0.1:{port}");
    let a = ti.client(Elicit::Accept).expect("client A");
    let b = ti.client(Elicit::Decline).expect("client B");
    let c = ti.client(Elicit::Unsupported).expect("client C");
    let (_, t) = a.call("target", json!({"action": "open_url", "url": format!("{base}/")})).unwrap();
    let tid = t.split_whitespace().next().unwrap_or("").to_string();

    let (e, t) = a.call("act", json!({"target_id": tid, "steps": [{"op": "click", "name": "Help"}]})).unwrap();
    let dialog_seen = !e && t.contains("OK (confirm: Open the help center?)") && t.contains("Cancel");
    r.check("JS confirm dialog shows as elements", dialog_seen, t.lines().take(4).collect::<Vec<_>>().join(" | "));
    let (e, t) = a
        .call("act", json!({"target_id": tid, "steps": [{"op": "click", "name": "OK (confirm: Open the help center?)", "expect": "text:Help center"}]}))
        .unwrap();
    r.check("dialog accepted by clicking OK", !e, t.lines().next().unwrap_or("").to_string());

    let (e, t) = b.call("act", json!({"target_id": tid, "steps": [{"op": "click", "name": "Help"}]})).unwrap();
    r.check("second client cannot act on a leased tab", e && t.contains("leased by another client"), t.lines().next().unwrap_or(""));

    let (e, t) = a
        .call("act", json!({"target_id": tid, "steps": [
            {"op": "type", "name": "Email", "text": "ada@example.com"},
            {"op": "type", "name": "Password", "text": "secret1"},
            {"op": "click", "name": "Sign in", "expect": "text:Signed in as"}
        ]}))
        .unwrap();
    r.check("login by names", !e, t.lines().next().unwrap_or(""));
    let (_, list) = a.call("net", json!({"target_id": tid, "action": "list", "filter": "api"})).unwrap();
    let n = list.lines().find(|l| l.contains("/api/products")).and_then(|l| l.split_whitespace().next()).and_then(|s| s.trim_start_matches('#').parse::<u64>().ok());
    r.check("net list shows the page's API call", n.is_some(), list.lines().nth(1).unwrap_or("").to_string());
    if let Some(n) = n {
        let (e, body) = a.call("net", json!({"target_id": tid, "action": "get", "n": n})).unwrap();
        r.check("net get returns the response body (same origin allowed)", !e && body.contains("Desk Lamp"), crate_clip(&body));
    }
    let (e, t) = a.call("net", json!({"target_id": tid, "action": "fetch", "url": format!("{base}/api/products?q=chair")})).unwrap();
    r.check("net fetch GET runs in the page", !e && t.contains("Office Chair"), crate_clip(&t));
    let (e, t) = a.call("net", json!({"target_id": tid, "action": "fetch", "url": "https://example.com/"})).unwrap();
    r.check("net fetch to a non-allowlisted domain is refused", e && t.contains("not in net_allowlist"), crate_clip(&t));
    let (e, t) = a.call("net", json!({"target_id": tid, "action": "fetch", "url": format!("{base}/api/order"), "method": "POST", "body": "{}"})).unwrap();
    r.check("net POST runs after the user accepts (elicitation)", !e && t.contains("\"order\""), crate_clip(&t));

    // Text and find modes.
    let (_, t) = a.call("observe", json!({"target_id": tid, "mode": "text"})).unwrap();
    r.check("observe text mode", t.contains("Signed in as ada@example.com"), crate_clip(&t));
    let (_, t) = a.call("observe", json!({"target_id": tid, "find": "lamp"})).unwrap();
    r.check("observe find", t.contains("Add Desk Lamp to cart") && !t.contains("Chair"), crate_clip(&t));

    // Typing into a drop-down picks the option; nothing leaks into the field focused before it.
    let _ = a.call("act", json!({"target_id": tid, "steps": [
        {"op": "click", "name": "Add Desk Lamp to cart"},
        {"op": "click", "name": "Cart (1)", "expect": "text:Total"},
        {"op": "click", "name": "Checkout", "expect": "text:Shipping"}
    ]}));
    let (e, t) = a
        .call("act", json!({"target_id": tid, "steps": [
            {"op": "type", "name": "Full name", "text": "Ada"},
            {"op": "type", "name": "Address", "text": "1 Main St"},
            {"op": "type", "name": "City", "text": "Paris"}
        ]}))
        .unwrap();
    let (_, now) = a.call("observe", json!({"target_id": tid, "find": "Address"})).unwrap();
    let (_, city) = a.call("observe", json!({"target_id": tid, "find": "City"})).unwrap();
    r.check(
        "type into a drop-down picks the option and leaves other fields alone",
        !e && now.contains("=\"1 Main St\"") && city.contains("=\"Paris\""),
        format!("{} | {} | {}", t.lines().next().unwrap_or(""), crate_clip(&now), crate_clip(&city)),
    );

    // Skill: record a login, replay it with another email on a new tab.
    let (_, t2) = a.call("target", json!({"action": "open_url", "url": format!("{base}/")})).unwrap();
    let t2id = t2.split_whitespace().next().unwrap_or("").to_string();
    a.call("skill", json!({"action": "record", "target_id": t2id})).unwrap();
    let (e, t) = a
        .call("act", json!({"target_id": t2id, "steps": [
            {"op": "type", "name": "Email", "text": "ada@example.com"},
            {"op": "type", "name": "Password", "text": "secret1"},
            {"op": "click", "name": "Remember me"},
            {"op": "click", "name": "Sign in", "expect": "text:Signed in as"}
        ]}))
        .unwrap();
    r.check("recorded login works", !e, t.lines().next().unwrap_or(""));
    let (e, t) = a.call("skill", json!({"action": "save", "name": "shop-login", "params": "{\"email\":\"ada@example.com\"}"})).unwrap();
    r.check("skill saved with a param", !e && t.contains("params [email]"), t.clone());
    let (_, show) = a.call("skill", json!({"action": "show", "name": "shop-login"})).unwrap();
    r.check("skill file uses stable locators, not ids", show.contains("css=#email") && !show.contains("#id="), crate_clip(&show));
    let (e, t) = a.call("skill", json!({"action": "run", "name": "shop-login", "params": "{\"email\":\"bob@example.com\"}"})).unwrap();
    let ran_ok = !e && t.contains("4/4 steps ok");
    r.check("skill replays on a fresh tab with a new param", ran_ok, t.lines().next().unwrap_or(""));
    let new_tab = t.split(" on ").nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("").to_string();
    let (_, txt) = a.call("observe", json!({"target_id": new_tab, "mode": "text"})).unwrap();
    r.check("replay used the new param", txt.contains("Signed in as bob@example.com"), crate_clip(&txt));
    let ms: Option<u64> = t.split(" in ").nth(1).and_then(|s| s.trim_end_matches(|c: char| !c.is_ascii_digit()).split("ms").next()).and_then(|s| s.trim().parse().ok());
    println!("  skill run took {ms:?} ms including page load and the sign-in delay");

    // Decline / unsupported elicitation, once A lets go of its tabs.
    a.close();
    std::thread::sleep(Duration::from_millis(300));
    let (e, t) = b.call("net", json!({"target_id": tid, "action": "fetch", "url": format!("{base}/api/order"), "method": "POST", "body": "{}"})).unwrap();
    r.check("net POST is not sent when the user declines", e && t.contains("declined"), crate_clip(&t));
    let (_, tc) = c.call("target", json!({"action": "open_url", "url": format!("{base}/")})).unwrap();
    let tcid = tc.split_whitespace().next().unwrap_or("").to_string();
    let (e, t) = c.call("net", json!({"target_id": tcid, "action": "fetch", "url": format!("{base}/api/order"), "method": "POST", "body": "{}"})).unwrap();
    r.check("net POST fails closed without elicitation support", e && t.contains("does not support elicitation"), crate_clip(&t));

    // Layout geometry audit catches overlapping buttons and clipped text without a screenshot.
    let (e, tl) = b.call("target", json!({"action": "open_url", "url": format!("{base}/layout")})).unwrap();
    let lid = first_token(&tl);
    let (el, lay) = b.call("observe", json!({"target_id": lid, "mode": "layout"})).unwrap();
    r.check(
        "observe mode=layout flags overlapping buttons and clipped overflow",
        !e && !el && lay.contains("overlap:") && lay.contains("Save") && lay.contains("Cancel") && lay.contains("clipped-x:"),
        crate_clip(&lay),
    );
    let _ = b.call("target", json!({"action": "close", "target_id": lid}));

    // Lazy Runtime.enable: HTTP 500 auto-surfaces on act, mode=console lazily activates Runtime.enable
    // and captures warnings/errors/exceptions, and subsequent acts auto-surface console errors too.
    let (ed, td) = b.call("target", json!({"action": "open_url", "url": format!("{base}/debug")})).unwrap();
    let did = first_token(&td);
    let (ea, ta) = b
        .call("act", json!({"target_id": did, "steps": [{"op": "click", "name": "Trigger Error", "expect": "text:TRIGGERED"}]}))
        .unwrap();
    let (_, con) = b.call("observe", json!({"target_id": did, "mode": "console"})).unwrap();
    let (ea2, ta2) = b
        .call("act", json!({"target_id": did, "steps": [{"op": "click", "name": "Trigger Error"}]}))
        .unwrap();
    r.check(
        "act auto-surfaces HTTP 500 with lazy Runtime.enable; mode=console activates console + subsequent error surfacing",
        !ed && !ea && !ea2
            && ta.contains("errors:")
            && ta.contains("http 500")
            && con.contains("SOFT_WARN")
            && con.contains("SAVE_FAILED")
            && ta2.contains("SAVE_FAILED"),
        format!("act1={} | console={} | act2={}", crate_clip(&ta), crate_clip(&con), crate_clip(&ta2)),
    );

    // net block, net mock, and net cookies via CDP Fetch.enable + Network.*Cookies.
    let (en, tn) = b.call("target", json!({"action": "open_url", "url": format!("{base}/net-test")})).unwrap();
    let nid = first_token(&tn);
    let (e_ck1, ck1) = b.call("net", json!({"target_id": nid, "action": "cookies"})).unwrap();
    r.check("net cookies list reads cookies set by the page", !en && !e_ck1 && ck1.contains("seed_ck=hello"), crate_clip(&ck1));
    let (e_ck2, _) = b
        .call("net", json!({"target_id": nid, "action": "cookies", "filter": "set", "headers": "{\"agent_ck\":\"42\"}"}))
        .unwrap();
    let (_, ck_act) = b
        .call("act", json!({"target_id": nid, "steps": [{"op": "click", "name": "Check Cookies", "expect": "text:agent_ck=42"}]}))
        .unwrap();
    let (e_ck3, _) = b
        .call("net", json!({"target_id": nid, "action": "cookies", "filter": "delete", "body": "agent_ck"}))
        .unwrap();
    let (_, ck_after) = b.call("net", json!({"target_id": nid, "action": "cookies"})).unwrap();
    r.check(
        "net cookies set reaches server and delete removes it",
        !e_ck2 && !e_ck3 && ck_act.contains("agent_ck=42") && !ck_after.contains("agent_ck="),
        format!("act={} | after={}", crate_clip(&ck_act), crate_clip(&ck_after)),
    );
    let (e_mk, t_mk) = b
        .call(
            "net",
            json!({"target_id": nid, "action": "mock", "url": "*/api/mockable*", "n": 200, "body": "{\"source\":\"mocked\"}"}),
        )
        .unwrap();
    let (_, mk_act) = b
        .call("act", json!({"target_id": nid, "steps": [{"op": "click", "name": "Fetch Mockable", "expect": "text:mocked"}]}))
        .unwrap();
    r.check("net mock intercepts fetch and returns stub body", !e_mk && mk_act.contains("mocked"), format!("{} | {}", crate_clip(&t_mk), crate_clip(&mk_act)));
    let (e_bl, t_bl) = b
        .call("net", json!({"target_id": nid, "action": "block", "filter": "image"}))
        .unwrap();
    let (_, bl_act) = b
        .call("act", json!({"target_id": nid, "steps": [{"op": "navigate", "text": "reload"}, {"op": "wait_for", "text": "IMG_BLOCKED"}]}))
        .unwrap();
    let _ = b.call("net", json!({"target_id": nid, "action": "block", "filter": "clear"}));
    let _ = b.call("net", json!({"target_id": nid, "action": "mock", "filter": "clear"}));
    r.check("net block aborts image requests via CDP Fetch.enable", !e_bl && bl_act.contains("done 2/2"), format!("{} | {}", crate_clip(&t_bl), crate_clip(&bl_act)));
    let _ = b.call("target", json!({"action": "close", "target_id": nid}));

    // Flight Recorder CLI generates a self-contained HTML timeline from this run's tools.jsonl.
    let trace_out = ti.dir.join("trace-check.html");
    let tr_status = std::process::Command::new(exe())
        .env("CUA_DATA_DIR", &ti.dir)
        .args(["trace", "--last", "50", "--out", &trace_out.to_string_lossy()])
        .output();
    let tr_html = std::fs::read_to_string(&trace_out).unwrap_or_default();
    r.check(
        "cua-mcp trace renders a self-contained HTML Flight Recorder from tools.jsonl",
        tr_status.as_ref().is_ok_and(|o| o.status.success()) && tr_html.contains("cua-mcp Flight Recorder") && !tr_html.contains("seed_ck=hello"),
        format!("{} bytes", tr_html.len()),
    );
    let sample = std::env::temp_dir().join(format!("cua-upload-{}.txt", std::process::id()));
    std::fs::write(&sample, "hello upload").unwrap();
    let sample_name = sample.file_name().unwrap().to_string_lossy().into_owned();
    // Relative path is rejected before even prompting.
    let (erel, trel) = b
        .call("act", json!({"target_id": did, "steps": [{"op": "type", "name": "Attachment", "text": "token"}]}))
        .unwrap();
    r.check("file upload rejects relative paths", erel && trel.contains("absolute local file path"), crate_clip(&trel));
    // Client B declines elicitation -> file upload is blocked.
    let (edec, tdec) = b
        .call("act", json!({"target_id": did, "steps": [{"op": "type", "name": "Attachment", "text": sample.to_string_lossy()}]}))
        .unwrap();
    r.check("file upload is blocked when user declines elicitation", edec && tdec.contains("declined"), crate_clip(&tdec));
    let _ = b.call("target", json!({"action": "close", "target_id": did}));

    // Client D accepts elicitation -> real file upload succeeds via DOM.setFileInputFiles.
    let d_ok = ti.client(Elicit::Accept).expect("client D");
    let (_, td2) = d_ok.call("target", json!({"action": "open_url", "url": format!("{base}/debug")})).unwrap();
    let did2 = first_token(&td2);
    let (eu, tu) = d_ok
        .call("act", json!({"target_id": did2, "steps": [{"op": "type", "name": "Attachment", "text": sample.to_string_lossy(), "expect": format!("text:UPLOADED:{sample_name}")}]}))
        .unwrap();
    let _ = std::fs::remove_file(&sample);
    r.check("type on <input type=file> uploads a real file after user confirms", !eu && tu.contains(&format!("UPLOADED:{sample_name}")), crate_clip(&tu));
    let _ = d_ok.call("target", json!({"action": "close", "target_id": did2}));
    d_ok.close();

    // Cross-origin OOPIF iframe (127.0.0.1 page embedding http://localhost iframe): observe + real isTrusted click.
    let (eo, to) = b.call("target", json!({"action": "open_url", "url": format!("{base}/oopif")})).unwrap();
    let oid = first_token(&to);
    std::thread::sleep(Duration::from_millis(400));
    let (eo2, to2) = b.call("observe", json!({"target_id": oid, "mode": "full"})).unwrap();
    // Verify DCond::Changed does NOT fire spuriously on an idle page with an OOPIF.
    let (ech, tch) = b
        .call("act", json!({"target_id": oid, "steps": [{"op": "wait_for", "expect": "changed", "timeout_ms": 300}]}))
        .unwrap();
    r.check("wait_for changed does not false-positive on an idle page with an OOPIF", ech && tch.contains("not met within"), crate_clip(&tch));
    let (eo3, to3) = b
        .call("act", json!({"target_id": oid, "steps": [{"op": "click", "name": "CrossOriginBtn", "expect": "text:OOPIF_TRUSTED:true"}]}))
        .unwrap();
    r.check(
        "cross-origin OOPIF iframe elements are observed and receive real isTrusted clicks",
        !eo && !eo2 && !eo3 && to2.contains("CrossOriginBtn") && to3.contains("OOPIF_TRUSTED:true"),
        format!("obs={} | act={}", crate_clip(&to2), crate_clip(&to3)),
    );
    let _ = b.call("target", json!({"action": "close", "target_id": oid}));

    let master = status(&b)["pid"].as_u64().unwrap_or(0) as u32;
    b.close();
    c.close();
    kill_pid(master);
    r.finish()
}

/// Classic Win32 app through UIA, launched parked: no focus, no pointer.
#[cfg(windows)]
fn desk() -> i32 {
    let mut r = Report::new();
    let mut ti = TestInstance::new("dk");
    if std::env::var_os("CUA_TRACE_UIA").is_some() {
        ti.envs.push(("CUA_TRACE_UIA", "1".into()));
    }
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");
    let (e, t) = c.call("target", json!({"action": "launch", "app": "fx-win32", "isolate": "none"})).unwrap();
    println!("--- launch ->\n{t}");
    r.check("launch fx-win32 parked, first element list", !e && t.contains("btn \"Add\""), t.lines().next().unwrap_or(""));
    let wid = t.split_whitespace().next().unwrap_or("").to_string();
    let parked = fx_win32_window().and_then(|h| {
        let raw = h.0 as isize;
        cua_mcp::win::on_desktop("Default", move || {
            let h = windows::Win32::Foundation::HWND(raw as *mut _);
            (cua_mcp::win::frame_bounds(h).unwrap_or_default(), cua_mcp::win::is_minimized(h))
        })
        .ok()
    });
    r.check(
        "window restored off-screen, not minimized",
        parked.is_some_and(|(rc, min)| rc.left <= -10000 && !min),
        format!("{parked:?}"),
    );
    let (e, t) = c
        .call("act", json!({"target_id": wid, "steps": [
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add", "expect": "text:Count: 3"},
            {"op": "type", "name": "Name:", "text": "Ada"},
            {"op": "click", "name": "Agree to terms"},
            {"op": "select", "name": "City:", "text": "Paris"},
            {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada, Paris, agree=true"}
        ]}))
        .unwrap();
    println!("--- act ->\n{t}");
    r.check("7 background steps on a Win32 form", !e, t.lines().next().unwrap_or(""));
    let _ = stats(&c, true);
    for _ in 0..100 {
        let _ = c.call("observe", json!({"target_id": wid}));
    }
    let s = stats(&c, true);
    let p95 = s["observe"]["p95_ms"].as_f64().unwrap_or(f64::MAX);
    r.check("UIA observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {} ms, p95 {p95} ms (n=100)", s["observe"]["p50_ms"]));
    match observe_after_outside_change(&c, &wid, 50) {
        Ok((s, deltas)) => println!(
            "    UIA observe of a change made outside cua-mcp since the last look: p50 {} ms, p95 {} ms (n=50); {deltas} of 50 reported it",
            s["observe"]["p50_ms"], s["observe"]["p95_ms"]
        ),
        Err(e) => println!("    UIA observe of a change not measured: {e}"),
    }
    let (e, t) = c.call("target", json!({"action": "close", "target_id": wid})).unwrap();
    r.check("close the launched window", !e, t);
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    if std::env::var_os("CUA_TRACE_UIA").is_some() {
        let log = std::fs::read_to_string(ti.dir.join("logs").join("master.log")).unwrap_or_default();
        for l in log.lines().filter(|l| l.contains("uia ")).rev().take(6) {
            println!("  {l}");
        }
    }
    r.finish()
}

/// The fx-win32 test window, wherever it is parked.
#[cfg(windows)]
fn fx_win32_window() -> Option<windows::Win32::Foundation::HWND> {
    let find = || {
        cua_mcp::win::app_windows()
            .into_iter()
            .chain(cua_mcp::win::running_processes().into_iter().filter(|(_, n)| n == "fx-win32.exe").flat_map(|(p, _)| cua_mcp::win::windows_of(p)))
            .find(|h| cua_mcp::win::title(*h) == "FX Win32 Test")
            .map(|h| h.0 as isize)
    };
    find()
        .or_else(|| cua_mcp::win::on_desktop("Default", find).ok().flatten())
        .map(|r| windows::Win32::Foundation::HWND(r as *mut _))
}

/// The fx-win32 Name field is set `n` times from outside cua-mcp, each change then observed: the
/// engine-side `cua/stats` of those observes and how many reported a change.
#[cfg(windows)]
fn observe_after_outside_change(c: &Client, wid: &str, n: usize) -> Result<(Value, usize), String> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTEXT};
    let top_raw = fx_win32_window().ok_or("the fx-win32 window is gone")?.0 as isize;
    let field_raw = cua_mcp::win::on_desktop("Default", move || {
        let top = windows::Win32::Foundation::HWND(top_raw as *mut _);
        cua_mcp::win::children_of(top)
            .into_iter()
            .find(|h| cua_mcp::win::class(*h).eq_ignore_ascii_case("Edit"))
            .map(|h| h.0 as isize)
    })?
    .ok_or("fx-win32 has no Name field")?;
    let _ = stats(c, true);
    let mut deltas = 0;
    for i in 0..n {
        let sent_ok = cua_mcp::win::on_desktop("Default", move || {
            let field = windows::Win32::Foundation::HWND(field_raw as *mut _);
            let text: Vec<u16> = format!("Outside {i}").encode_utf16().chain(Some(0)).collect();
            let mut res = 0usize;
            unsafe { SendMessageTimeoutW(field, WM_SETTEXT, WPARAM(0), LPARAM(text.as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut res)) }.0 != 0
        })?;
        if !sent_ok {
            return Err("fx-win32 did not take the text".into());
        }
        let (_, t) = c.call("observe", json!({"target_id": wid}))?;
        if !t.contains(" unchanged since ") {
            deltas += 1;
        }
    }
    Ok((stats(c, true), deltas))
}

/// `o1 cx,cy wxh "text"` lines of a vision ocr result.
#[cfg(windows)]
fn ocr_lines(t: &str) -> Vec<(f64, f64, f64, f64, String)> {
    t.lines()
        .filter(|l| l.starts_with('o') && l.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        .filter_map(|l| {
            let mut it = l.splitn(4, ' ');
            it.next()?;
            let (cx, cy) = it.next()?.split_once(',')?;
            let (w, h) = it.next()?.split_once('x')?;
            let text = it.next()?.trim().trim_matches('"').to_string();
            Some((cx.parse().ok()?, cy.parse().ok()?, w.parse().ok()?, h.parse().ok()?, text))
        })
        .collect()
}

/// `b1 cx,cy wxh` lines of a vision boxes result.
#[cfg(windows)]
fn box_list(t: &str) -> Vec<(f64, f64, f64, f64)> {
    t.lines()
        .filter(|l| l.starts_with('b') && l.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            it.next()?;
            let (cx, cy) = it.next()?.split_once(',')?;
            let (w, h) = it.next()?.split_once('x')?;
            Some((cx.parse().ok()?, cy.parse().ok()?, w.parse().ok()?, h.parse().ok()?))
        })
        .collect()
}

#[cfg(windows)]
fn inside(b: &(f64, f64, f64, f64), x: f64, y: f64) -> bool {
    (x - b.0).abs() <= b.2 / 2.0 && (y - b.1).abs() <= b.3 / 2.0
}

/// Center of the OCR line whose text is exactly `want`.
#[cfg(windows)]
fn ocr_at(lines: &[(f64, f64, f64, f64, String)], want: &str) -> Option<(f64, f64)> {
    // OCR may read a capital at the start of a short word as small ("play" at 125 %).
    lines.iter().find(|l| l.4.eq_ignore_ascii_case(want)).map(|l| (l.0, l.1))
}

/// Edit distance over lowercase letters and digits.
#[cfg(windows)]
fn distance(a: &str, b: &str) -> usize {
    let norm = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<Vec<char>>();
    let (a, b) = (norm(a), norm(b));
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// An OCR line that reads as `want` up to a quarter of its letters.
#[cfg(windows)]
fn ocr_near(lines: &[(f64, f64, f64, f64, String)], want: &str) -> bool {
    let n = want.chars().filter(|c| c.is_alphanumeric()).count();
    lines.iter().any(|l| distance(&l.4, want) * 4 <= n)
}

#[cfg(windows)]
fn webp_ok(b64: &str) -> (bool, usize) {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap_or_default();
    (bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP", bytes.len())
}

fn first_token(t: &str) -> String {
    t.split_whitespace().next().unwrap_or("").to_string()
}

#[cfg(windows)]
fn clipboard_seq() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

/// Until the processes of `session` use under 2 % of a core for two seconds (a fresh session has
/// finished starting its shell), at most `max`; how long that took.
#[cfg(windows)]
fn wait_session_quiet(session: u32, max: Duration) -> Duration {
    let cpu = || -> u64 {
        cua_mcp::win::running_processes()
            .into_iter()
            .filter(|(pid, _)| cua_mcp::win::session_of(*pid) == Some(session))
            .filter_map(|(pid, _)| cua_mcp::win::process_usage(pid).map(|u| u.cpu_ms))
            .sum()
    };
    let t = Instant::now();
    let (mut at, mut used) = (Instant::now(), cpu());
    let mut quiet = 0;
    while t.elapsed() < max && quiet < 4 {
        std::thread::sleep(Duration::from_millis(500));
        let (now, u) = (Instant::now(), cpu());
        let load = u.saturating_sub(used) as f64 / now.duration_since(at).as_millis().max(1) as f64;
        quiet = if load < 0.02 { quiet + 1 } else { 0 };
        (at, used) = (now, u);
    }
    t.elapsed()
}

/// The real child session. scale 100: apps that need real input (hotkeys, typing only in front,
/// clicks checked against the real cursor) work there, while the user's focus, cursor and clipboard
/// stay untouched. scale 150: custom-drawn and DirectX windows at 150 % (a DPI-unaware one
/// bitmap-scaled by Windows) are read and clicked by pixels without a miss.
#[cfg(windows)]
fn child(scale: u32) -> i32 {
    let mut r = Report::new();
    if !cua_mcp::child::enabled() {
        println!("child sessions are off on this PC: run `cua-mcp child enable` first");
        return 2;
    }
    // A fixed instance name: an agent left in the child session by an earlier run finds this master.
    let mut ti = TestInstance::new("ch");
    let name = "cua-bench-child".to_string();
    for e in ti.envs.iter_mut() {
        if e.0 == "CUA_INSTANCE" {
            e.1 = name.clone();
        }
    }
    ti.envs.push(("CUA_CHILD_SCALE", scale.to_string()));
    ti.envs.push(("CUA_ISOLATE", "child".into()));
    let clip_before = clipboard_seq();
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");
    let t0 = Instant::now();
    let app = if scale == 100 { "fx-fgonly" } else { "fx-dx" };
    let (e, t) = c.call("target", json!({"action": "isolate", "app": app})).unwrap();
    println!("--- isolate {app} ->\n{t}");
    let sid = first_token(&t);
    r.check("isolate: child session up, agent in, app started", !e && sid.starts_with('s'), format!("{} in {} ms", t.lines().next().unwrap_or(""), t0.elapsed().as_millis()));
    let st = status(&c);
    r.check(
        "the agent runs in the child session with real input",
        st["agent"]["real_input"] == true && st["agent"]["session"] == st["child_session"] && !st["child_session"].is_null(),
        format!("agent {} child session {}", st["agent"], st["child_session"]),
    );
    both_isolation_modes(&c, &mut r, &sid);
    let session = st["child_session"].as_u64().map(|s| s as u32);
    let mut ids = vec![sid.clone()];
    if scale == 100 {
        let (e, t) = c.call("act", json!({"target_id": sid, "steps": [{"op": "type", "text": "hello"}, {"op": "key", "key": "Ctrl+S"}]})).unwrap();
        let (_, o) = c.call("vision", json!({"target_id": sid, "mode": "ocr"})).unwrap();
        println!("--- after type + Ctrl+S ->\n{t}\n{o}");
        r.check("real keyboard: typing while in front and the Ctrl+S hotkey", !e && o.contains("Typed: hello") && o.contains("Ctrl+S"), crate_clip(&o));
        let lines = ocr_lines(&o);
        match ocr_at(&lines, "Real click") {
            Some((x, y)) => {
                let (e, _) = c.call("act", json!({"target_id": sid, "steps": [{"op": "click", "x": x, "y": y}]})).unwrap();
                let (_, o) = c.call("vision", json!({"target_id": sid, "mode": "ocr"})).unwrap();
                r.check("real mouse: the click lands with the real cursor on the button", !e && o.contains("Click: real"), crate_clip(&o));
            }
            None => r.check("real mouse: the click lands with the real cursor on the button", false, "no \"Real click\" label"),
        }
        let (e, _) = c.call("act", json!({"target_id": sid, "steps": [{"op": "key", "key": "Ctrl+C"}]})).unwrap();
        let (_, o) = c.call("vision", json!({"target_id": sid, "mode": "ocr"})).unwrap();
        r.check("Ctrl+C copies inside the child session", !e && o.contains("Ctrl+C"), crate_clip(&o));
        // A custom-drawn window gives no change signal, so a step there waits SETTLE_FIRST for one.
        let _ = stats(&c, true);
        for _ in 0..10 {
            let _ = c.call("act", json!({"target_id": sid, "steps": [{"op": "key", "key": "Ctrl+S"}]}));
        }
        let s = stats(&c, true);
        println!("--- custom-drawn window, a key with no change it can report: act p50 {} ms, p95 {} ms (n=10)", s["act"]["p50_ms"], s["act"]["p95_ms"]);
        let name = "act with real input <= 50 ms p95 (real clicks on a change UI Automation sees)";
        let (e, t) = c.call("target", json!({"action": "isolate", "app": "fx-win32"})).unwrap();
        let wid = first_token(&t);
        if !e && wid.starts_with('s') {
            ids.push(wid.clone());
            let _ = c.call("observe", json!({"target_id": wid}));
            // Timed once the fresh session has settled: its shell starts for the first seconds.
            let waited = session.map(|s| wait_session_quiet(s, Duration::from_secs(60))).unwrap_or_default();
            println!("--- the child session settled in {} ms", waited.as_millis());
            let _ = stats(&c, true);
            let mut failed = 0;
            let mut seen: Vec<u128> = Vec::new();
            for _ in 0..100 {
                let t = Instant::now();
                failed += usize::from(!matches!(c.call("act", json!({"target_id": wid, "steps": [{"op": "click", "name": "Add"}]})), Ok((false, _))));
                seen.push(t.elapsed().as_millis());
            }
            let s = stats(&c, true);
            seen.sort_unstable();
            println!("--- slowest calls as the client saw them: {:?} ms", &seen[seen.len() - 6..]);
            r.check(
                name,
                failed == 0 && s["act"]["p95_ms"].as_f64().unwrap_or(f64::MAX) <= 50.0,
                format!("p50 {} ms, p95 {} ms (n=100, {failed} failed)", s["act"]["p50_ms"], s["act"]["p95_ms"]),
            );
        } else {
            r.check(name, false, t.lines().next().unwrap_or(""));
        }
    } else {
        let did = sid.clone();
        let (e, t) = c.call("target", json!({"action": "isolate", "app": "fx-canvas", "args": "--unaware"})).unwrap();
        let cid = first_token(&t);
        ids.push(cid.clone());
        r.check("isolate a DPI-unaware canvas app", !e && cid.starts_with('s'), t.lines().next().unwrap_or(""));
        for (id, labels, click, after) in [
            (&did, ["DX Test", "Play", "Settings", "Exit"], "Settings", "Pressed: Settings"),
            (&cid, ["Canvas Test", "Save", "Open", "Quit"], "Open", "Clicked: Open"),
        ] {
            let (e, o) = c.call("vision", json!({"target_id": id, "mode": "ocr"})).unwrap();
            println!("--- {id} ocr at {scale}% ->\n{o}");
            let lines = ocr_lines(&o);
            let missing: Vec<&str> = labels.into_iter().filter(|w| ocr_at(&lines, w).is_none()).collect();
            r.check(&format!("{id} at {scale}%: OCR reads every label"), !e && missing.is_empty(), format!("missing {missing:?}"));
            let (_, b) = c.call("vision", json!({"target_id": id, "mode": "boxes"})).unwrap();
            let boxes = box_list(&b);
            let hit = ocr_at(&lines, click).is_some_and(|(x, y)| boxes.iter().any(|bx| inside(bx, x, y) && bx.2 >= 140.0));
            r.check(&format!("{id} at {scale}%: the button box is scaled (>= 140 px wide)"), hit, crate_clip(&b));
            match ocr_at(&lines, click) {
                Some((x, y)) => {
                    let (e, _) = c.call("act", json!({"target_id": id, "steps": [{"op": "click", "x": x, "y": y}]})).unwrap();
                    let (_, o2) = c.call("vision", json!({"target_id": id, "mode": "ocr"})).unwrap();
                    r.check(&format!("{id} at {scale}%: pixel click on \"{click}\" lands"), !e && o2.contains(after), crate_clip(&o2));
                }
                None => r.check(&format!("{id} at {scale}%: pixel click on \"{click}\" lands"), false, "label not found"),
            }
        }
    }
    // At least 10 s into the run, when even slow startup apps would be up.
    std::thread::sleep(Duration::from_secs(10).saturating_sub(t0.elapsed()));
    let started = session.map(cua_mcp::child_logon::startup_apps_in).unwrap_or_default();
    r.check(
        "the user's startup apps stayed out of the child session",
        session.is_some() && started.is_empty(),
        format!("child session {session:?} after {} s, startup apps there: {started:?}", t0.elapsed().as_secs()),
    );
    // Task Scheduler starts the user's logon tasks at this sign-in too; the master ends those copies
    // and whatever they started.
    let copies = session.map(cua_mcp::logon_tasks::copies_in).unwrap_or(Ok(Vec::new()));
    let left = session.map(|s| logon_task_leftovers(s, t0.elapsed() + Duration::from_secs(5))).unwrap_or(Ok(Vec::new()));
    let ended = master_log_lines(&ti, ": ended pid ");
    r.check(
        "no copy of the user's logon tasks, or anything one started, runs in the child session",
        copies.as_ref().is_ok_and(Vec::is_empty) && left.as_ref().is_ok_and(Vec::is_empty),
        format!("task instances there: {copies:?}; their processes there: {left:?}; ended by the master: {}", ended.len()),
    );
    master_log_lines(&ti, "child session").iter().for_each(|l| println!("  {l}"));
    for id in &ids {
        let _ = c.call("target", json!({"action": "close", "target_id": id}));
    }
    let master = st["pid"].as_u64().unwrap_or(0) as u32;
    // Every run ends with the session gone, so the next one signs in afresh.
    let off = c.request("cua/child_logoff", json!({}), Duration::from_secs(30));
    r.check(
        "cua/child_logoff returns once the child session is gone",
        off.as_ref().is_ok_and(|v| v["result"]["logged_off"] == true && v["result"]["child_session"].is_null()),
        format!("{off:?}"),
    );
    c.close();
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations on the user's desktop", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    let clip_after = clipboard_seq();
    r.check("the user's clipboard is untouched", clip_after == clip_before, format!("sequence {clip_before} -> {clip_after}"));
    r.finish()
}

/// One master, both isolation modes: `isolate: "desktop"` brings the hidden desktop's agent in
/// beside the child session's, `isolate: "child"` stays with the latter, and each target is served
/// by its own agent. `child_sid` is the target the child bench already opened there.
#[cfg(windows)]
fn both_isolation_modes(c: &Client, r: &mut Report, child_sid: &str) {
    let mut opened = Vec::new();
    for mode in ["desktop", "child"] {
        let (e, t) = c.call("target", json!({"action": "isolate", "app": "fx-win32", "isolate": mode})).unwrap_or_else(|e| (true, e));
        let id = first_token(&t);
        r.check(&format!("isolate: \"{mode}\" from the same master: an s-target with its element list"), !e && id.starts_with('s') && t.contains("btn \"Add\""), t.lines().next().unwrap_or(""));
        opened.push(id);
    }
    let (did, cid) = (opened[0].clone(), opened[1].clone());
    for id in [&did, &cid] {
        let (e, t) = c.call("act", json!({"target_id": id, "steps": [{"op": "click", "name": "Add", "expect": "text:Count: 1"}]})).unwrap_or_else(|e| (true, e));
        r.check(&format!("{id}: a click through its own agent lands while the other mode's runs"), !e, t.lines().next().unwrap_or(""));
    }
    let (_, list) = c.call("target", json!({"action": "list"})).unwrap_or_else(|e| (true, e));
    let listed = |id: &str, label: &str| list.lines().any(|l| l.starts_with(&format!("{id} {label} \"")));
    r.check(
        "target list labels each isolated target with its mode",
        listed(&did, "isolated") && listed(&cid, "isolated child") && listed(child_sid, "isolated child"),
        crate_clip(&list),
    );
    let st = status(c);
    let (desk, child) = (&st["agents"]["desktop"], &st["agents"]["child"]);
    r.check(
        "cua/status: both agents at once, the hidden desktop's in this session without real input, the child's with it; agent is the child's",
        desk["real_input"] == false
            && desk["session"] == cua_mcp::win::current_session()
            && child["real_input"] == true
            && child["session"] == st["child_session"]
            && desk["pid"] != child["pid"]
            && st["agent"] == *child,
        format!("agents {} agent {} child session {}", st["agents"], st["agent"], st["child_session"]),
    );
    for id in [&did, &cid] {
        let (e, t) = c.call("target", json!({"action": "close", "target_id": id})).unwrap_or_else(|e| (true, e));
        r.check(&format!("close {id} through its own agent"), !e, t);
    }
}

/// The session-agent path without a child session: a test agent in this session (background
/// input only) serves `target isolate`; it is killed mid-run and must come back by itself.
#[cfg(windows)]
fn agentrpc() -> i32 {
    let mut r = Report::new();
    let mut ti = TestInstance::new("ag");
    ti.envs.push(("CUA_AGENT_TEST", "1".into()));
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");
    let t0 = Instant::now();
    let (e, t) = c.call("target", json!({"action": "isolate", "app": "fx-win32"})).unwrap();
    println!("--- isolate ->\n{t}");
    let sid = first_token(&t);
    r.check("isolate starts the agent and the app, first list", !e && sid.starts_with('s') && t.contains("btn \"Add\""), format!("{} in {} ms", t.lines().next().unwrap_or(""), t0.elapsed().as_millis()));
    let mut book = Book::default();
    book.absorb(&t);
    let st = status(&c);
    let agent_pid = st["agent"]["pid"].as_u64().unwrap_or(0) as u32;
    r.check("status shows the agent (test mode: no real input)", agent_pid != 0 && st["agent"]["real_input"] == false, format!("{}", st["agent"]));
    let (e, t) = c
        .call("act", json!({"target_id": sid, "steps": [
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add", "expect": "text:Count: 2"},
            {"op": "type", "name": "Name:", "text": "Ada"},
            {"op": "click", "name": "Agree to terms"},
            {"op": "select", "name": "City:", "text": "Madrid"},
            {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada, Madrid, agree=true"}
        ]}))
        .unwrap();
    println!("--- act ->\n{t}");
    r.check("6 steps through the agent", !e, t.lines().next().unwrap_or(""));
    // Steps by id run inside the agent in one round trip (run_batch); the step with an expect after them does not.
    let (add, agree) = (book.find("btn", "Add").unwrap_or(0), book.find("check", "Agree to terms").unwrap_or(0));
    let t1 = Instant::now();
    let (e, t) = c
        .call("act", json!({"target_id": sid, "steps": [
            {"op": "click", "id": add},
            {"op": "click", "id": add},
            {"op": "click", "id": agree},
            {"op": "click", "id": add, "expect": "text:Count: 5"}
        ]}))
        .unwrap();
    println!("--- act by ids ->\n{t}");
    r.check(
        "3 steps by id in one agent batch, then one with an expect",
        !e && t.starts_with("done 4/4") && t.contains("check \"Agree to terms\"\n"),
        format!("{} in {} ms", t.lines().next().unwrap_or(""), t1.elapsed().as_millis()),
    );
    let (e, t) = c.call("vision", json!({"target_id": sid, "mode": "ocr"})).unwrap();
    r.check("vision through the agent (raw frame over the pipe)", !e && t.contains("Submitted"), crate_clip(&t));
    let (_, t) = c.call("target", json!({"action": "list"})).unwrap();
    r.check("target list includes the session target", t.lines().any(|l| l.starts_with(&sid)), crate_clip(&t));
    let _ = stats(&c, true);
    for _ in 0..50 {
        let _ = c.call("observe", json!({"target_id": sid}));
    }
    let s = stats(&c, true);
    let p95 = s["observe"]["p95_ms"].as_f64().unwrap_or(f64::MAX);
    r.check("observe through the agent <= 30 ms p95", p95 <= 30.0, format!("p50 {} ms, p95 {p95} ms (n=50)", s["observe"]["p50_ms"]));
    // A 64 px crop of a 1600x1000 window: the time is the agent's capture and the frame's way over the pipe.
    let (e, _) = c.call("target", json!({"action": "resize", "target_id": sid, "size": "1600x1000"})).unwrap_or_else(|e| (true, e));
    // The first frame after the resize waits for the repaint; it names the frame size.
    let (_, warm) = c.call("vision", json!({"target_id": sid, "mode": "boxes"})).unwrap_or_default();
    let size = warm.split_once(" of ").and_then(|(_, r)| r.split_whitespace().next()).unwrap_or("?").to_string();
    // A blank-looking frame of a process younger than 5 s is retried for 1.5 s (capture_window).
    std::thread::sleep(Duration::from_secs(6).saturating_sub(t0.elapsed()));
    let frames = vision_series(&c, &[&sid], "crop", (0, 0, 64, 64), 30, true);
    r.check(&format!("a whole {size} frame through the agent"), !e && frames.n == 30 && frames.last.contains(" crop "), frames.line());
    kill_pid(agent_pid);
    std::thread::sleep(Duration::from_millis(300));
    let t1 = Instant::now();
    let (e, t) = c.call("observe", json!({"target_id": sid, "mode": "full"})).unwrap();
    let st = status(&c);
    let new_pid = st["agent"]["pid"].as_u64().unwrap_or(0) as u32;
    r.check(
        "agent killed: the next call restarts it and the target survives",
        !e && new_pid != 0 && new_pid != agent_pid && t.contains("=\"Ada\""),
        format!("new agent pid {new_pid} in {} ms; {}", t1.elapsed().as_millis(), crate_clip(&t)),
    );
    let (e, t) = c.call("target", json!({"action": "close", "target_id": sid})).unwrap();
    r.check("close the session target", !e, t);
    let master = st["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(new_pid);
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    r.finish()
}

/// A pixel-only app (custom-drawn GDI or DirectX): launch parked, read every label by OCR, find
/// the buttons as boxes, click one by pixels and read the result. Returns the target id.
#[cfg(windows)]
fn pixel_app(c: &Client, r: &mut Report, app: &str, labels: &[&str], buttons: &[&str], click: &str, after: &str) -> String {
    let (e, t) = c.call("target", json!({"action": "launch", "app": app, "isolate": "none"})).unwrap();
    let id = first_token(&t);
    r.check(&format!("{app}: launch parked"), !e && id.starts_with('w'), t.lines().next().unwrap_or(""));
    let (e, t) = c.call("vision", json!({"target_id": id, "mode": "ocr"})).unwrap();
    println!("--- {app} ocr ->\n{t}");
    let lines = ocr_lines(&t);
    let missing: Vec<&str> = labels.iter().copied().filter(|w| ocr_at(&lines, w).is_none()).collect();
    r.check(&format!("{app}: OCR reads every label of the parked window"), !e && missing.is_empty(), format!("missing {missing:?}"));
    let (e, t) = c.call("vision", json!({"target_id": id, "mode": "boxes"})).unwrap();
    println!("--- {app} boxes ->\n{t}");
    let boxes = box_list(&t);
    let hits = buttons
        .iter()
        .filter(|w| ocr_at(&lines, w).is_some_and(|(x, y)| boxes.iter().any(|b| inside(b, x, y) && b.2 >= 100.0 && b.3 >= 30.0)))
        .count();
    r.check(&format!("{app}: boxes find the drawn buttons whole"), !e && hits == buttons.len(), format!("{hits}/{}, {} boxes", buttons.len(), boxes.len()));
    match ocr_at(&lines, click) {
        Some((x, y)) => {
            let (e, t) = c.call("act", json!({"target_id": id, "steps": [{"op": "click", "x": x, "y": y}]})).unwrap();
            let (_, t2) = c.call("vision", json!({"target_id": id, "mode": "ocr"})).unwrap();
            r.check(&format!("{app}: pixel click on \"{click}\" lands (posted, cursor untouched)"), !e && t2.contains(after), format!("{} | {}", t.lines().next().unwrap_or(""), crate_clip(&t2)));
        }
        None => r.check(&format!("{app}: pixel click on \"{click}\" lands (posted, cursor untouched)"), false, "label not found"),
    }
    id
}

#[cfg(windows)]
fn window_titled(exe: &str, title: &str) -> Option<windows::Win32::Foundation::HWND> {
    let (exe_s, title_s) = (exe.to_string(), title.to_string());
    let find = move || {
        cua_mcp::win::running_processes()
            .into_iter()
            .filter(|(_, n)| n == &exe_s)
            .flat_map(|(p, _)| cua_mcp::win::windows_of(p))
            .find(|h| cua_mcp::win::title(*h) == title_s)
            .map(|h| h.0 as isize)
    };
    find()
        .or_else(|| cua_mcp::win::on_desktop("Default", find).ok().flatten())
        .map(|r| windows::Win32::Foundation::HWND(r as *mut _))
}

/// A series of `vision` calls: the master's own p50/p95 for the mode, and how many answers came
/// from the frame cache.
#[cfg(windows)]
struct Series {
    p50: f64,
    p95: f64,
    n: usize,
    cached: usize,
    /// The last answer's text.
    last: String,
}

#[cfg(windows)]
impl Series {
    fn line(&self) -> String {
        format!("p50 {} ms, p95 {} ms (n={}, {} cached)", self.p50, self.p95, self.n, self.cached)
    }
}

/// `n` rounds of `mode` over each target in region `(x, y, w, h)`; `moving` shifts the region
/// 1 px right each call, so no answer can come from the cache.
#[cfg(windows)]
fn vision_series(c: &Client, ids: &[&str], mode: &str, (x, y, w, h): (u32, u32, u32, u32), n: usize, moving: bool) -> Series {
    let _ = stats(c, true);
    let (mut cached, mut last) = (0, String::new());
    for i in 0..n as u32 {
        let x = if moving { x + 1 + i } else { x };
        for id in ids {
            let (_, t) = c.call("vision", json!({"target_id": id, "mode": mode, "region": format!("{x},{y},{w},{h}")})).unwrap_or_default();
            cached += usize::from(t.contains(", cached)"));
            last = t;
        }
    }
    let s = stats(c, true);
    let key = format!("vision.{mode}");
    let ms = |f: &str| s[&key][f].as_f64().unwrap_or(f64::MAX);
    Series { p50: ms("p50_ms"), p95: ms("p95_ms"), n: s[&key]["n"].as_u64().unwrap_or(0) as usize, cached, last }
}

/// Pixels: capture of parked windows (GDI children, GDI canvas, DirectX), CV boxes, OCR, crops,
/// pixel clicks, the web path through CDP screenshots, the WGC fallback; no GPU memory at idle.
#[cfg(windows)]
fn vision() -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let mut ti = TestInstance::new("vi");
    ti.envs.push(("CUA_CHROME_MODE", "headless".into()));
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");

    let cid = pixel_app(&c, &mut r, "fx-canvas", &["Canvas Test", "Save", "Open", "Quit", "Clicked: none"], &["Save", "Open", "Quit"], "Open", "Clicked: Open");
    let did = pixel_app(&c, &mut r, "fx-dx", &["DX Test", "Play", "Settings", "Exit", "Pressed: none"], &["Play", "Settings", "Exit"], "Settings", "Pressed: Settings");
    if let Some(h) = window_titled("fx-dx.exe", "FX DX Test") {
        println!("    fx-dx window dpi {} scale {:.2} at {:?}", cua_mcp::win::dpi_of(h), cua_mcp::win::logical_scale(h), cua_mcp::win::frame_bounds(h).unwrap_or_default());
    }
    let raw = c
        .request("tools/call", json!({"name": "vision", "arguments": {"target_id": cid, "mode": "crop", "region": "30,70,520,60"}}), Duration::from_secs(30))
        .unwrap_or(Value::Null);
    let content = raw["result"]["content"].as_array().cloned().unwrap_or_default();
    let img = content.iter().find(|p| p["type"] == "image");
    let (ok, n) = img.map(|i| webp_ok(i["data"].as_str().unwrap_or(""))).unwrap_or((false, 0));
    let mime_ok = img.is_some_and(|i| i["mimeType"] == "image/webp");
    r.check("crop is a small WebP of the region", ok && mime_ok && n < 40_000, format!("{n} bytes; {}", content.first().and_then(|p| p["text"].as_str()).unwrap_or("")));

    // A Win32 form: its child controls never paint off-screen, yet vision must see them.
    let (e, t) = c.call("target", json!({"action": "launch", "app": "fx-win32", "isolate": "none"})).unwrap();
    let wid = first_token(&t);
    r.check("fx-win32: launch parked", !e && t.contains("btn \"Add\""), t.lines().next().unwrap_or(""));
    let (e, t) = c.call("vision", json!({"target_id": wid, "mode": "ocr"})).unwrap();
    println!("--- fx-win32 ocr ->\n{t}");
    let wl = ocr_lines(&t);
    let (_, tb) = c.call("vision", json!({"target_id": wid, "mode": "boxes"})).unwrap();
    let wb = box_list(&tb);
    let want = ["Count: 0", "Add", "Name:", "Agree to terms", "City:", "Submit", "Not submitted"];
    let read = want.iter().filter(|w| ocr_near(&wl, w)).count();
    let boxed = ["Add", "Submit"].into_iter().filter(|w| ocr_at(&wl, w).is_some_and(|(x, y)| wb.iter().any(|b| inside(b, x, y)))).count();
    r.check(
        "fx-win32 (8 pt text): OCR reads >= 6/7 child labels within 25%, boxes cover the buttons",
        !e && read >= want.len() - 1 && boxed == 2,
        format!("ocr {read}/{}, boxed {boxed}/2", want.len()),
    );
    // A frame taken right after an action shows its result (GDI paints are not read from DWM's
    // lagging copy).
    let (e, _) = c.call("act", json!({"target_id": wid, "steps": [{"op": "click", "name": "Add"}]})).unwrap();
    let (_, t) = c.call("vision", json!({"target_id": wid, "mode": "ocr"})).unwrap();
    r.check("fx-win32: a frame right after a click shows its result", !e && ocr_near(&ocr_lines(&t), "Count: 1"), crate_clip(&t));

    // The web path: CDP screenshot of a headless tab.
    let (e, t) = c.call("target", json!({"action": "open_url", "url": format!("http://127.0.0.1:{port}/")})).unwrap();
    let tid = first_token(&t);
    let (e2, t2) = c.call("vision", json!({"target_id": tid, "mode": "ocr"})).unwrap();
    r.check("web tab: OCR over the CDP screenshot reads the login form", !e && !e2 && t2.contains("Sign in"), crate_clip(&t2));

    // The WGC fallback still sees custom-drawn and DirectX windows (run here, in the bench process).
    unsafe { std::env::set_var("CUA_CAPTURE", "wgc") };
    for (exe, title, label) in [("fx-canvas.exe", "FX Canvas Test", "Canvas Test"), ("fx-dx.exe", "FX DX Test", "DX Test")] {
        let got = window_titled(exe, title)
            .ok_or("no window".to_string())
            .and_then(|h| {
                let raw = h.0 as isize;
                cua_mcp::win::on_desktop("Default", move || {
                    cua_mcp::vision::capture_window(windows::Win32::Foundation::HWND(raw as *mut _))
                })
                .unwrap_or_else(Err)
            })
            .and_then(|f| {
                let full = cua_mcp::vision::Region { x: 0, y: 0, w: f.width, h: f.height };
                cua_mcp::vision::ocr::recognize(&f, full, title)
            });
        let ok = got.as_ref().is_ok_and(|l| l.iter().any(|l| l.text == label));
        r.check(&format!("WGC fallback reads {exe}"), ok, got.map(|l| l.into_iter().map(|l| l.text).collect::<Vec<_>>().join(" | ")).unwrap_or_else(|e| e));
    }
    unsafe { std::env::remove_var("CUA_CAPTURE") };

    // Latency series in this build: the same question again (boxes and ocr answer from the frame
    // cache) and a region 1 px further each call (computed anew). Crops have no answer cache.
    let whole = (0, 0, 9999, 9999);
    let boxes_cached = vision_series(&c, &[&cid, &did], "boxes", whole, 50, false);
    let boxes = vision_series(&c, &[&cid, &did], "boxes", whole, 50, true);
    let computed = boxes.cached == 0 && boxes.n == 100 && boxes.last.contains(" boxes in ");
    r.check("vision boxes, uncached (capture + CV) <= 50 ms p95", boxes.p95 <= 50.0 && computed, boxes.line());
    println!("    boxes cached: {}", boxes_cached.line());
    let ocr_cached = vision_series(&c, &[&did], "ocr", whole, 20, false);
    let ocr = vision_series(&c, &[&did], "ocr", whole, 20, true);
    r.check("vision ocr, uncached: every answer computed anew", ocr.cached == 0 && ocr.n == 20 && ocr.last.contains(" ocr ("), ocr.line());
    println!("    ocr cached: {}", ocr_cached.line());
    let crop_same = vision_series(&c, &[&did], "crop", (0, 0, 300, 150), 20, false);
    let crop = vision_series(&c, &[&did], "crop", (0, 0, 300, 150), 20, true);
    println!("    crop 300x150 same region: {}; moving region: {}", crop_same.line(), crop.line());
    // A crop wider than CROP_MAX_SIDE is scaled down before it is encoded.
    let (e, t) = c.call("target", json!({"action": "resize", "target_id": did, "size": "1700x1000"})).unwrap_or_else(|e| (true, e));
    let wide_same = vision_series(&c, &[&did], "crop", whole, 10, false);
    let wide = vision_series(&c, &[&did], "crop", whole, 10, true);
    r.check(
        "crop wider than 1280 px is scaled to 1280",
        !e && wide.last.contains(" -> 1280x"),
        format!("{}; same region: {}; {}", wide.line(), wide_same.line(), wide.last.lines().next().unwrap_or(t.as_str())),
    );

    // Idle: nothing on the GPU, small working set.
    std::thread::sleep(Duration::from_secs(10));
    let st = status(&c);
    let pid = st["pid"].as_u64().unwrap_or(0) as u32;
    let idle = (gpumem::usage(pid, "Dedicated Usage"), gpumem::usage(pid, "Shared Usage"));
    r.check(
        "idle: 0 dedicated VRAM in the master",
        idle.0 == Some(0),
        format!("dedicated {:?} B, shared {:?} B", idle.0, idle.1),
    );
    let ws = st["working_set"].as_u64().unwrap_or(u64::MAX);
    r.check("idle: master working set < 80 MB", ws < 80 << 20, format!("{:.1} MB, {} handles, {} threads", ws as f64 / 1048576.0, st["handles"], st["threads"]));

    for id in [&cid, &did, &wid, &tid] {
        let _ = c.call("target", json!({"action": "close", "target_id": id}));
    }
    c.close();
    kill_pid(pid);

    // A master that captured through WGC (its fallback for windows DWM's copy misses) gives the
    // GPU memory back too.
    let mut tw = TestInstance::new("viwgc");
    tw.envs.push(("CUA_CAPTURE", "wgc".into()));
    let cw = tw.client(Elicit::Accept).expect("client");
    let (_, t) = cw.call("target", json!({"action": "launch", "app": "fx-canvas", "isolate": "none"})).unwrap_or_default();
    let id = first_token(&t);
    // DWM composes a parked window only once its copy is asked for: the real fallback runs right
    // after PrintWindow, so ask for it here too.
    if let Some(h) = window_titled("fx-canvas.exe", "FX Canvas Test") {
        let raw = h.0 as isize;
        let _ = cua_mcp::win::on_desktop("Default", move || {
            let _ = print_window(windows::Win32::Foundation::HWND(raw as *mut _), 3);
        });
    }
    let (e, t) = cw.call("vision", json!({"target_id": id, "mode": "ocr"})).unwrap_or_else(|e| (true, e));
    std::thread::sleep(Duration::from_secs(10));
    let st = status(&cw);
    let wpid = st["pid"].as_u64().unwrap_or(0) as u32;
    let vram = gpumem::usage(wpid, "Dedicated Usage");
    r.check(
        "WGC captures (in their helper) leave 0 dedicated VRAM in the master",
        !e && t.contains("Canvas Test") && vram == Some(0),
        format!("dedicated {vram:?} B; {}", t.lines().next().unwrap_or("")),
    );
    let _ = cw.call("target", json!({"action": "close", "target_id": id}));
    cw.close();
    kill_pid(wpid);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    r.finish()
}

/// GDI capture through WM_PRINT: the window paints itself and its children into memory.
#[cfg(windows)]
fn print_window(h: windows::Win32::Foundation::HWND, flags: u32) -> Option<cua_mcp::engine::Frame> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    let (_, _, w, ht) = cua_mcp::win::client_rect_screen(h)?;
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -ht,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let old = SelectObject(mem, bmp.into());
        let ok = PrintWindow(h, mem, PRINT_WINDOW_FLAGS(flags)).as_bool();
        let n = (w * ht * 4) as usize;
        let bgra = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        if !ok {
            println!("PrintWindow(flags {flags}) failed");
        }
        Some(cua_mcp::engine::Frame { width: w as u32, height: ht as u32, bgra })
    }
}

/// Stealth probe: default agent Chrome (`t*`) keeps `Runtime.enable` lazy so Error.stack traps stay quiet,
/// strips HeadlessChrome UA/brands, keeps `navigator.webdriver` false, and enables console only on demand.
fn stealth() -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let mut ti = TestInstance::new("stl");
    ti.envs.push(("CUA_CHROME_MODE", "headless".into()));
    let c = match ti.client(Elicit::Accept) {
        Ok(c) => c,
        Err(e) => {
            r.check("client starts", false, e);
            return r.finish();
        }
    };
    let url = format!("http://127.0.0.1:{port}/stealth");
    let (e, t) = c.call("target", json!({"action": "open_url", "url": url})).unwrap_or_else(|e| (true, e));
    let tid = first_token(&t);
    let (_, txt) = c.call("observe", json!({"target_id": tid, "mode": "text"})).unwrap_or_else(|e| (true, e));
    r.check(
        "agent Chrome keeps Runtime.enable lazy (Error.stack trap does not fire)",
        !e && txt.contains("RUNTIME_TRAP=false"),
        crate_clip(&txt),
    );
    r.check(
        "navigator.webdriver is false and HeadlessChrome is stripped from UA + Client Hints",
        txt.contains("WEBDRIVER=false") && txt.contains("HEADLESS_UA=false") && txt.contains("HEADLESS_BRAND=false"),
        crate_clip(&txt),
    );
    let (ec, tc) = c
        .call("act", json!({"target_id": tid, "steps": [{"op": "click", "name": "Log", "expect": "text:YES"}]}))
        .unwrap_or_else(|e| (true, e));
    r.check("act works without eager Runtime.enable", !ec && tc.contains("done 1/1"), crate_clip(&tc));
    let (eco, con) = c.call("observe", json!({"target_id": tid, "mode": "console"})).unwrap_or_else(|e| (true, e));
    r.check(
        "observe mode=console enables Runtime.enable lazily and returns console logs",
        !eco && con.contains("MANUAL_CONSOLE_OK"),
        crate_clip(&con),
    );
    let _ = c.call("target", json!({"action": "close", "target_id": tid}));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    r.finish()
}

fn web(mode: &str) -> i32 {
    let a = web20(mode);
    let b = webx();
    if a == 0 && b == 0 { 0 } else { 1 }
}

#[cfg(unix)]
fn vision_unix() -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let mut ti = TestInstance::new("vi");
    ti.envs.push(("CUA_CHROME_MODE", "headless".into()));
    let c = match ti.client(Elicit::Accept) {
        Ok(c) => c,
        Err(e) => {
            r.check("client starts", false, e);
            return r.finish();
        }
    };
    let (e, t) = c.call("target", json!({"action": "open_url", "url": format!("http://127.0.0.1:{port}/")})).unwrap_or_else(|e| (true, e));
    let tid = first_token(&t);
    let raw = c
        .request("tools/call", json!({"name": "vision", "arguments": {"target_id": tid, "mode": "crop"}}), Duration::from_secs(30))
        .unwrap_or(Value::Null);
    let content = raw["result"]["content"].as_array().cloned().unwrap_or_default();
    let img = content.iter().find(|p| p["type"] == "image");
    let (ok, n, mime) = img
        .map(|i| {
            use base64::Engine as _;
            let m = i["mimeType"].as_str().unwrap_or("").to_string();
            let b = base64::engine::general_purpose::STANDARD
                .decode(i["data"].as_str().unwrap_or(""))
                .unwrap_or_default();
            let valid = (b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP")
                || (b.len() > 4 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF);
            (valid, b.len(), m)
        })
        .unwrap_or((false, 0, String::new()));
    r.check("web crop returns valid WebP/JPEG", !e && ok && n > 0, format!("{n} bytes {mime}"));
    let (e2, t2) = c.call("vision", json!({"target_id": tid, "mode": "ocr"})).unwrap_or_else(|e| (true, e));
    r.check("web OCR (tesseract) reads the login form", !e2 && t2.contains("Sign in"), crate_clip(&t2));
    let _ = c.call("target", json!({"action": "close", "target_id": tid}));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    r.finish()
}

#[cfg(unix)]
fn stress_unix() -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let mut ti = TestInstance::new("st");
    ti.envs.push(("CUA_CHROME_MODE", "headless".into()));
    let a = ti.client(Elicit::Accept).expect("client A");
    let b = ti.client(Elicit::Accept).expect("client B");
    let master = status(&a)["pid"].as_u64().unwrap_or(0) as u32;
    let url = format!("http://127.0.0.1:{port}/");
    let (_, t1) = a.call("target", json!({"action": "open_url", "url": url})).unwrap_or_default();
    let (_, t2) = b.call("target", json!({"action": "open_url", "url": url})).unwrap_or_default();
    let (id1, id2) = (first_token(&t1), first_token(&t2));
    let fd_count = |pid: u32| std::fs::read_dir(format!("/proc/{pid}/fd")).map(|d| d.count()).unwrap_or(0);
    let rss_kb = |pid: u32| -> u64 {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse().ok())
            .unwrap_or(0)
    };
    let (fd0, rss0) = (fd_count(master), rss_kb(master));
    let mut errors = 0usize;
    std::thread::scope(|s| {
        let h1 = s.spawn(|| {
            let mut errs = 0;
            for _ in 0..100 {
                if a.call("observe", json!({"target_id": id1})).is_err_and(|_| true) {
                    errs += 1;
                }
            }
            errs
        });
        let h2 = s.spawn(|| {
            let mut errs = 0;
            for _ in 0..100 {
                if b.call("observe", json!({"target_id": id2})).is_err_and(|_| true) {
                    errs += 1;
                }
            }
            errs
        });
        errors = h1.join().unwrap_or(1) + h2.join().unwrap_or(1);
    });
    let (fd1, rss1) = (fd_count(master), rss_kb(master));
    r.check("200 concurrent observe calls from two clients succeed", errors == 0, format!("{errors} errors"));
    r.check("no FD leak in master", fd1 <= fd0 + 16, format!("fds {fd0} -> {fd1}"));
    r.check("master RSS < 80 MB", rss1 < 80 * 1024, format!("rss {} -> {} KB", rss0, rss1));
    let _ = a.call("target", json!({"action": "close", "target_id": id1}));
    let _ = b.call("target", json!({"action": "close", "target_id": id2}));
    a.close();
    b.close();
    kill_pid(master);
    r.finish()
}

fn crate_clip(s: &str) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(140).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("core") | Some("phase0") => phase0(),
        Some("web") => web(args.get(1).map(String::as_str).unwrap_or(if cfg!(windows) { "parked" } else { "headless" })),
        Some("web20") => web20(args.get(1).map(String::as_str).unwrap_or("headless")),
        Some("webx") => webx(),
        Some("stealth") => stealth(),
        Some("site") => {
            let port = site::start();
            println!("http://127.0.0.1:{port}/");
            std::thread::sleep(Duration::from_secs(1800));
            0
        }
        #[cfg(windows)]
        Some("desktop") => {
            let a = isolate::isolate(false);
            let b = menus::menus();
            if a == 0 && b == 0 { 0 } else { 1 }
        }
        #[cfg(unix)]
        Some("desktop") => {
            println!("SKIP desktop profile: native Linux AT-SPI2 desktop bench not enabled in this build");
            0
        }
        #[cfg(windows)]
        Some("vision") => vision(),
        #[cfg(unix)]
        Some("vision") => vision_unix(),
        #[cfg(windows)]
        Some("stress") | Some("audit") => audit::audit(),
        #[cfg(unix)]
        Some("stress") | Some("audit") => stress_unix(),
        #[cfg(windows)]
        Some("desk") => desk(),
        #[cfg(windows)]
        Some("detect") => detect::detect(),
        #[cfg(windows)]
        Some("hud") => hud::hud(),
        #[cfg(windows)]
        Some("live") => live::live(),
        #[cfg(windows)]
        Some("isolate") => isolate::isolate(args.get(1).map(String::as_str) == Some("electron")),
        #[cfg(windows)]
        Some("watch") => {
            let stop = std::path::PathBuf::from(args.get(1).map(String::as_str).unwrap_or("watch.stop"));
            let secs: u64 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(1800);
            let w = watchdog::start();
            let t0 = Instant::now();
            while !stop.exists() && t0.elapsed() < Duration::from_secs(secs) {
                std::thread::sleep(Duration::from_millis(200));
            }
            let log = w.stop();
            let v = log.violations();
            println!("watched {:.0} s: {} fg changes, {} user input events, violations: {}", t0.elapsed().as_secs_f64(), log.fg.len(), log.user_events, v.len());
            for x in &v {
                println!("  {x}");
            }
            if v.is_empty() { 0 } else { 1 }
        }
        #[cfg(windows)]
        Some("agentrpc") => agentrpc(),
        #[cfg(windows)]
        Some("logontasks") => match cua_mcp::logon_tasks::list() {
            Ok(v) => {
                v.iter().for_each(|(p, d)| println!("{p}  delay {} s", d.as_secs()));
                println!("{} logon tasks", v.len());
                0
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
        #[cfg(windows)]
        Some("signins") => {
            let mins = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(30u64);
            match browser_failed_signins(Duration::from_secs(mins * 60)) {
                Ok(v) => {
                    v.iter().for_each(|l| println!("{l}"));
                    println!("{} failed sign-ins by a browser in {mins} min", v.len());
                    0
                }
                Err(e) => {
                    println!("{e}");
                    1
                }
            }
        }
        #[cfg(windows)]
        Some("e2e") => e2e::e2e(),
        #[cfg(windows)]
        Some("childgpu") => e2e::gpu_in_child(),
        #[cfg(windows)]
        Some("menus") => menus::menus(),
        #[cfg(windows)]
        Some("child") => child(args.get(1).and_then(|v| v.parse().ok()).unwrap_or(100)),
        _ => {
            eprintln!("usage: cua-bench core | web [parked|headless] | stealth | desktop | vision | stress | detect | hud | live | isolate | menus | child [100|150] | childgpu | e2e | site | watch <stopfile> [secs]");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn the_lockout_counter_vouches_only_when_no_sign_in_reset_it() {
        let at = |bad, logons| SigninCounters { bad, logons };
        assert_eq!(counter_failures(at(0, 896), at(0, 896)), Ok(Vec::new()));
        assert_eq!(counter_failures(at(2, 896), at(3, 896)).map(|v| v.len()), Ok(1), "a failed sign-in raises the counter");
        assert!(counter_failures(at(1, 896), at(0, 897)).is_err(), "a sign-in in between hides what came before it");
    }
}
