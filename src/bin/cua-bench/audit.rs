//! Phase 4 audit: 1000 calls from two clients at once (one on a tab, one on a window), the target
//! closed or crashed in the middle of an act every round, leak checks between rounds, working
//! threads, idle use and the skill engine's own time.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_mcp::client::{Client, Elicit};
use cua_mcp::web::cdp::Cdp;
use cua_mcp::win::{Usage, process_usage};
use serde_json::json;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD,
    THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::Threading::{GetCurrentThread, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

use super::{Report, TestInstance, first_token, gpumem, http, kill_pid, site, stats, status, watchdog};

const ROUNDS: usize = 4;
/// Calls per client per round; two clients, so ROUNDS * 2 * PER_ROUND = 1000.
const PER_ROUND: usize = 125;
const WARMUP: usize = 30;
/// A thread that used at least this share of one core in a sample window counts as working.
const BUSY_SHARE: f64 = 0.05;
const SAMPLE_MS: u64 = 100;
const MB: f64 = 1048576.0;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> i32;
}

/// Processes `parent` started with this exe name.
fn children_named(parent: u32, name: &str) -> Vec<u32> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                if e.th32ParentProcessID == parent && String::from_utf16_lossy(&e.szExeFile[..len]).eq_ignore_ascii_case(name) {
                    out.push(e.th32ProcessID);
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// CPU cycles each thread of these processes has used so far: ((pid, tid), cycles).
fn thread_cycles(pids: &[u32]) -> HashMap<(u32, u32), u64> {
    let mut out = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else { return out };
        let mut e = THREADENTRY32 { dwSize: std::mem::size_of::<THREADENTRY32>() as u32, ..Default::default() };
        if Thread32First(snap, &mut e).is_ok() {
            loop {
                if pids.contains(&e.th32OwnerProcessID)
                    && let Ok(h) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, e.th32ThreadID)
                {
                    let mut c = 0u64;
                    if QueryThreadCycleTime(h, &mut c) != 0 {
                        out.insert((e.th32OwnerProcessID, e.th32ThreadID), c);
                    }
                    let _ = CloseHandle(h);
                }
                if Thread32Next(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Cycles one core runs per millisecond, from a short spin on this thread.
fn cycles_per_ms() -> f64 {
    let (mut a, mut b) = (0u64, 0u64);
    let me = unsafe { GetCurrentThread() };
    unsafe { QueryThreadCycleTime(me, &mut a) };
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(100) {
        std::hint::spin_loop();
    }
    unsafe { QueryThreadCycleTime(me, &mut b) };
    (b - a) as f64 / (t.elapsed().as_secs_f64() * 1000.0)
}

#[derive(Default, Debug)]
pub(super) struct Busy {
    /// Most working threads seen in one process in one window, by pid.
    pub(super) per_process: HashMap<u32, usize>,
    /// Most working threads seen across all the processes in one window.
    pub(super) total: usize,
    pub(super) windows: usize,
    /// Windows in which some process had more than 2 working threads.
    pub(super) over: usize,
}

/// Count working threads of the processes every SAMPLE_MS until `stop`.
pub(super) fn sample_busy(pids: &Mutex<Vec<u32>>, stop: &AtomicBool) -> Busy {
    let threshold = (cycles_per_ms() * SAMPLE_MS as f64 * BUSY_SHARE) as u64;
    let mut busy = Busy::default();
    let mut prev = thread_cycles(&pids.lock().unwrap());
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(SAMPLE_MS));
        let now = thread_cycles(&pids.lock().unwrap());
        let mut per: HashMap<u32, usize> = HashMap::new();
        for (&(pid, tid), &c) in &now {
            // A thread born inside the window counts all of its cycles.
            if c.saturating_sub(prev.get(&(pid, tid)).copied().unwrap_or(0)) >= threshold {
                *per.entry(pid).or_default() += 1;
            }
        }
        busy.windows += 1;
        busy.total = busy.total.max(per.values().sum());
        if per.values().any(|&n| n > 2) {
            busy.over += 1;
        }
        for (pid, n) in per {
            let m = busy.per_process.entry(pid).or_default();
            *m = (*m).max(n);
        }
        prev = now;
    }
    busy
}

fn agent_cdp(ti: &TestInstance) -> Result<Arc<Cdp>, String> {
    let f = std::fs::read_to_string(ti.dir.join("chrome-profile").join("DevToolsActivePort")).map_err(|e| format!("DevToolsActivePort: {e}"))?;
    let (port, path) = cua_mcp::web::chrome::parse_port_file(&f).ok_or("bad DevToolsActivePort")?;
    Cdp::connect(port, &path, Duration::from_secs(3))
}

/// Close the shop tab the way a user closes it.
fn close_shop_tab(ti: &TestInstance, url: &str) -> Result<(), String> {
    let cdp = agent_cdp(ti)?;
    let t = cdp.call(None, "Target.getTargets", json!({}), Duration::from_secs(3))?;
    let id = t["targetInfos"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["type"] == "page" && x["url"].as_str().is_some_and(|u| u.starts_with(url))))
        .and_then(|x| x["targetId"].as_str())
        .ok_or("no shop tab")?
        .to_string();
    cdp.call(None, "Target.closeTarget", json!({"targetId": id}), Duration::from_secs(3)).map(|_| ())
}

/// Kill the agent's browser process (a crash, not a close).
fn kill_agent_chrome(ti: &TestInstance) -> Result<(), String> {
    let cdp = agent_cdp(ti)?;
    let info = cdp.call(None, "SystemInfo.getProcessInfo", json!({}), Duration::from_secs(3))?;
    let pid = info["processInfo"]
        .as_array()
        .and_then(|a| a.iter().find(|p| p["type"] == "browser"))
        .and_then(|p| p["id"].as_u64())
        .ok_or("no browser process")?;
    kill_pid(pid as u32);
    Ok(())
}

fn fx_win32() -> Option<(u32, windows::Win32::Foundation::HWND)> {
    let find_here = || {
        cua_mcp::win::running_processes().into_iter().find_map(|(pid, n)| {
            if n != "fx-win32.exe" {
                return None;
            }
            let h = cua_mcp::win::windows_of(pid).into_iter().find(|h| cua_mcp::win::title(*h) == "FX Win32 Test")?;
            Some((pid, h.0 as isize))
        })
    };
    let found = find_here().or_else(|| cua_mcp::win::on_desktop("Default", find_here).ok().flatten())?;
    Some((found.0, windows::Win32::Foundation::HWND(found.1 as *mut std::ffi::c_void)))
}

fn open_shop(a: &Client, url: &str) -> Result<String, String> {
    let (e, t) = a.call("target", json!({"action": "open_url", "url": url}))?;
    if e {
        return Err(format!("open_url: {t}"));
    }
    let tid = first_token(&t);
    let (e, t) = a.call("act", json!({"target_id": tid, "steps": [
        {"op": "type", "name": "Email", "text": "ada@example.com"},
        {"op": "type", "name": "Password", "text": "secret1"},
        {"op": "click", "name": "Sign in", "expect": "text:Products"}
    ]}))?;
    if e { Err(format!("sign in: {t}")) } else { Ok(tid) }
}

fn launch_win(b: &Client) -> Result<String, String> {
    let (e, t) = b.call("target", json!({"action": "launch", "app": "fx-win32", "isolate": "none"}))?;
    if e { Err(format!("launch: {t}")) } else { Ok(first_token(&t)) }
}

fn search(a: &Client, tab: &str, q: &str, shows: &str) -> Result<(bool, String), String> {
    a.call("act", json!({"target_id": tab, "steps": [
        {"op": "type", "name": "Search", "text": q},
        {"op": "key", "key": "Enter", "expect": format!("text:{shows}")}
    ]}))
}

/// The i-th call of the web client.
fn web_call(a: &Client, tab: &str, i: usize) -> Result<(bool, String), String> {
    match i % 10 {
        0 | 5 => a.call("observe", json!({"target_id": tab})),
        1 => search(a, tab, "lamp", "Desk Lamp"),
        2 => a.call("act", json!({"target_id": tab, "steps": [{"op": "select", "name": "Sort by", "text": if i % 20 < 10 { "Price: low to high" } else { "Name" }}]})),
        3 => a.call("observe", json!({"target_id": tab, "mode": "text"})),
        4 => search(a, tab, "chair", "Office Chair"),
        6 => a.call("vision", json!({"target_id": tab, "mode": "boxes"})),
        7 => a.call("target", json!({"action": "list"})),
        8 => a.call("net", json!({"action": "list", "target_id": tab})),
        _ => search(a, tab, "shelf", "Bookshelf"),
    }
}

/// The i-th call of the desktop client.
fn win_call(b: &Client, win: &str, i: usize) -> Result<(bool, String), String> {
    match i % 10 {
        0 | 5 => b.call("act", json!({"target_id": win, "steps": [{"op": "click", "name": "Add"}]})),
        1 | 6 => b.call("observe", json!({"target_id": win})),
        2 => b.call("act", json!({"target_id": win, "steps": [{"op": "type", "name": "Name:", "text": format!("Ada {i}")}]})),
        3 => b.call("act", json!({"target_id": win, "steps": [{"op": "select", "name": "City:", "text": if i % 20 < 10 { "Paris" } else { "Berlin" }}]})),
        4 => b.call("vision", json!({"target_id": win, "mode": "boxes"})),
        7 => b.call("observe", json!({"target_id": win, "mode": "text"})),
        8 => b.call("act", json!({"target_id": win, "steps": [{"op": "click", "name": "Agree to terms"}]})),
        _ if i % 50 == 9 => b.call("vision", json!({"target_id": win, "mode": "ocr"})),
        _ => b.call("target", json!({"action": "list"})),
    }
}

struct Crash {
    kind: &'static str,
    /// The act that was waiting when the target went away.
    act: Result<(bool, String), String>,
    /// How long after the close the act returned.
    after: Duration,
    /// The closed target no longer shows in the target list.
    unlisted: bool,
    reopened: Result<String, String>,
}

#[derive(Default)]
struct RoundLog {
    calls: usize,
    failed: Vec<String>,
    lat_ms: Vec<f64>,
    crash: Option<Crash>,
}

/// An act that waits for text that never comes while `close` takes the target away 300 ms in.
fn crash_mid_act(c: &Client, target: &str, close: impl FnOnce() -> Result<(), String> + Send) -> (Result<(bool, String), String>, Duration) {
    std::thread::scope(|s| {
        let closer = s.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            let r = close();
            (Instant::now(), r)
        });
        let act = c.call("act", json!({"target_id": target, "steps": [{"op": "wait_for", "text": "never shown", "timeout_ms": 5000}]}));
        let done = Instant::now();
        let (closed_at, r) = closer.join().unwrap();
        match r {
            Ok(()) => (act, done.saturating_duration_since(closed_at)),
            Err(e) => (Err(format!("could not close the target: {e}")), Duration::ZERO),
        }
    })
}

fn listed(c: &Client, id: &str) -> bool {
    let (_, t) = c.call("target", json!({"action": "list"})).unwrap_or_default();
    t.lines().any(|l| l.trim_start().starts_with(&format!("{id} ")))
}

/// The i-th call of a client on its target.
type Call = dyn Fn(&Client, &str, usize) -> Result<(bool, String), String>;

/// One round of one client: PER_ROUND calls, with its target taken away halfway through.
fn round(c: &Client, target: &mut String, base: usize, call: &Call, crash: &dyn Fn(&str) -> Crash) -> RoundLog {
    let mut log = RoundLog::default();
    for k in 0..PER_ROUND {
        if k == PER_ROUND / 2 {
            let x = crash(target);
            if let Ok(t) = &x.reopened {
                *target = t.clone();
            }
            log.crash = Some(x);
            continue;
        }
        let t0 = Instant::now();
        let r = call(c, target, base + k);
        log.lat_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        log.calls += 1;
        match r {
            Ok((false, _)) => {}
            Ok((true, t)) => log.failed.push(format!("#{} {}", base + k, t.lines().next().unwrap_or(""))),
            Err(e) => log.failed.push(format!("#{} {e}", base + k)),
        }
    }
    log
}

fn usage_line(u: &Usage) -> String {
    format!(
        "ws {:.1} MB, private {:.1} MB, {} handles, {} GDI, {} USER",
        u.working_set as f64 / MB,
        u.private_bytes as f64 / MB,
        u.handles,
        u.gdi_objects,
        u.user_objects
    )
}

fn p95(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() as f64 * 0.95).ceil() as usize).clamp(1, v.len()) - 1]
}

/// Calls sent at once by `at_once`.
const AT_ONCE: usize = 4;

struct PoolRun {
    /// Calls that failed or returned an error.
    failed: Vec<String>,
    /// The master's `workers` from `cua/status` after the calls (its peak counts from the reset before them).
    after: serde_json::Value,
    /// Most calls seen waiting for a slot while they ran.
    most_queued: u64,
}

/// AT_ONCE `vision boxes` calls on the tab from one client at once, the pool watched meanwhile
/// through `cua/status` (answered on the reader thread, so it never waits for a slot).
fn at_once(a: &Client, tab: &str) -> PoolRun {
    let _ = stats(a, true);
    let done = AtomicBool::new(false);
    let (results, most_queued) = std::thread::scope(|s| {
        let watcher = s.spawn(|| {
            let mut most = 0;
            while !done.load(Ordering::SeqCst) {
                most = most.max(status(a)["workers"]["queued"].as_u64().unwrap_or(0));
                std::thread::sleep(Duration::from_millis(20));
            }
            most
        });
        let calls: Vec<_> = (0..AT_ONCE).map(|_| s.spawn(|| a.call("vision", json!({"target_id": tab, "mode": "boxes"})))).collect();
        let results: Vec<_> = calls.into_iter().map(|h| h.join().unwrap()).collect();
        done.store(true, Ordering::SeqCst);
        (results, watcher.join().unwrap())
    });
    let failed = results
        .into_iter()
        .filter_map(|r| match r {
            Ok((false, _)) => None,
            Ok((true, t)) => Some(t.lines().next().unwrap_or("").to_string()),
            Err(e) => Some(e),
        })
        .collect();
    PoolRun { failed, after: status(a)["workers"].clone(), most_queued }
}

/// "skill x: 4/4 steps ok on t3 in 812ms (engine 41ms)" -> (812, 41, "t3")
fn skill_times(t: &str) -> Option<(u64, u64, String)> {
    let num = |after: &str| -> Option<u64> { t.split(after).nth(1)?.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok() };
    let on = t.split(" on ").nth(1)?.split_whitespace().next()?.to_string();
    Some((num(" in ")?, num("engine ")?, on))
}

pub fn audit() -> i32 {
    let mut r = Report::new();
    let port = site::start();
    let url = format!("http://127.0.0.1:{port}/");
    let ti = TestInstance::new("au");
    let watch = watchdog::start();
    let (a, b) = match (ti.client(Elicit::Accept), ti.client(Elicit::Accept)) {
        (Ok(a), Ok(b)) => (a, b),
        (x, y) => {
            r.check("two clients start", false, format!("{:?} {:?}", x.err(), y.err()));
            return r.finish();
        }
    };
    let master = status(&a)["pid"].as_u64().unwrap_or(0) as u32;
    let proxies = children_named(std::process::id(), "cua-mcp.exe");
    let mut pids = vec![master];
    pids.extend(&proxies);
    println!("master {master}, proxies {proxies:?}");

    let (mut tab, mut win) = match (open_shop(&a, &url), launch_win(&b)) {
        (Ok(t), Ok(w)) => (t, w),
        (x, y) => {
            r.check("open the shop and launch fx-win32", false, format!("{:?} {:?}", x.err(), y.err()));
            return r.finish();
        }
    };
    for i in 0..WARMUP {
        let _ = web_call(&a, &tab, i);
        let _ = win_call(&b, &win, i);
    }
    std::thread::sleep(Duration::from_secs(1));
    let mut series: Vec<HashMap<u32, Usage>> = vec![pids.iter().filter_map(|&p| process_usage(p).map(|u| (p, u))).collect()];

    // Rounds: both clients at once, each target taken away halfway through every round.
    let web_crash = |tab: &str, round: usize| -> Crash {
        let kind = if round % 2 == 1 { "tab closed" } else { "browser killed" };
        let (act, after) = crash_mid_act(&a, tab, || if round % 2 == 1 { close_shop_tab(&ti, &url) } else { kill_agent_chrome(&ti) });
        let unlisted = !listed(&a, tab);
        Crash { kind, act, after, unlisted, reopened: open_shop(&a, &url) }
    };
    let win_crash = |win: &str, round: usize| -> Crash {
        let kind = if round % 2 == 1 { "process killed" } else { "window closed" };
        let close = || -> Result<(), String> {
            let (pid, h) = fx_win32().ok_or("fx-win32 not found")?;
            if round % 2 == 1 {
                kill_pid(pid);
                Ok(())
            } else {
                let raw = h.0 as isize;
                let post = move || unsafe {
                    PostMessageW(
                        Some(windows::Win32::Foundation::HWND(raw as *mut std::ffi::c_void)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    )
                    .map_err(|e| e.to_string())
                };
                post().or_else(|_| cua_mcp::win::on_desktop("Default", post)?)
            }
        };
        let (act, after) = crash_mid_act(&b, win, close);
        // The closed window may take a moment to leave the system list.
        std::thread::sleep(Duration::from_millis(200));
        let unlisted = !listed(&b, win);
        Crash { kind, act, after, unlisted, reopened: launch_win(&b) }
    };
    let pid_list = Mutex::new(pids.clone());
    let stop = AtomicBool::new(false);
    let mut logs: Vec<RoundLog> = Vec::new();
    let mut security: Vec<(String, bool, String)> = Vec::new();
    let t_rounds = Instant::now();
    let busy = std::thread::scope(|s| {
        let sampler = s.spawn(|| sample_busy(&pid_list, &stop));
        for n in 1..=ROUNDS {
            let base = WARMUP + (n - 1) * PER_ROUND;
            let (la, lb) = std::thread::scope(|s2| {
                let tab = &mut tab;
                let win = &mut win;
                let ha = s2.spawn(|| round(&a, tab, base, &web_call, &|t| web_crash(t, n)));
                let hb = s2.spawn(|| round(&b, win, base, &win_call, &|w| win_crash(w, n)));
                if n == 2 {
                    // Auth and net policy hold under load.
                    let (code, _, _) = http(ti.port, "POST", &[("Content-Type", "application/json")], r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
                    security.push(("HTTP without a token is refused under load".into(), code == 403 || code == 401, format!("HTTP {code}")));
                    let (code, _, _) = http(ti.port, "POST", &[("Content-Type", "application/json"), ("Origin", "https://evil.example")], "{}");
                    security.push(("HTTP from a foreign Origin is refused under load".into(), code == 403, format!("HTTP {code}")));
                }
                (ha.join().unwrap(), hb.join().unwrap())
            });
            std::thread::sleep(Duration::from_secs(1));
            series.push(pids.iter().filter_map(|&p| process_usage(p).map(|u| (p, u))).collect());
            println!(
                "round {n}: web {} calls, {} failed; desktop {} calls, {} failed; master {}",
                la.calls,
                la.failed.len(),
                lb.calls,
                lb.failed.len(),
                series.last().and_then(|m| m.get(&master)).map(usage_line).unwrap_or_default()
            );
            logs.push(la);
            logs.push(lb);
        }
        stop.store(true, Ordering::SeqCst);
        sampler.join().unwrap()
    });
    let stress_s = t_rounds.elapsed().as_secs_f64();
    for (name, ok, detail) in security {
        r.check(&name, ok, detail);
    }
    let (e, t) = a.call("net", json!({"action": "fetch", "target_id": tab, "url": "https://example.com/"})).unwrap_or((true, String::new()));
    r.check("net fetch outside the allowlist is refused", e && t.contains("allow"), t.lines().next().unwrap_or("").to_string());

    // Success rate and latency.
    let calls: usize = logs.iter().map(|l| l.calls).sum();
    let failed: Vec<&String> = logs.iter().flat_map(|l| l.failed.iter()).collect();
    let rate = 100.0 * (calls - failed.len()) as f64 / calls.max(1) as f64;
    r.check(
        ">= 95% of 1000 calls from two clients succeed",
        calls >= 990 && rate >= 95.0,
        format!("{} of {calls} ok ({rate:.1}%) in {stress_s:.0} s{}", calls - failed.len(), failed.iter().take(4).map(|f| format!("; {f}")).collect::<String>()),
    );
    let mut web_lat: Vec<f64> = logs.iter().step_by(2).flat_map(|l| l.lat_ms.iter().copied()).collect();
    let mut win_lat: Vec<f64> = logs.iter().skip(1).step_by(2).flat_map(|l| l.lat_ms.iter().copied()).collect();
    println!("  call p95: web {:.1} ms, desktop {:.1} ms (both clients at once)", p95(&mut web_lat), p95(&mut win_lat));

    // Targets taken away mid-act.
    let crashes: Vec<&Crash> = logs.iter().filter_map(|l| l.crash.as_ref()).collect();
    for c in &crashes {
        println!(
            "  {}: act {} after {} ms; unlisted {}; reopened {}",
            c.kind,
            match &c.act {
                Ok((e, t)) => format!("{} \"{}\"", if *e { "error" } else { "ok" }, t.lines().last().unwrap_or("")),
                Err(e) => format!("failed: {e}"),
            },
            c.after.as_millis(),
            c.unlisted,
            c.reopened.as_ref().map(String::as_str).unwrap_or_else(|e| e)
        );
    }
    let ended = crashes.iter().filter(|c| matches!(c.act, Ok((true, _)))).count();
    let slowest = crashes.iter().map(|c| c.after).max().unwrap_or_default();
    r.check(
        "an act on a target closed or crashed under it ends with an error, not a hang",
        ended == crashes.len() && crashes.len() == ROUNDS * 2 && slowest <= Duration::from_secs(2),
        format!("{ended}/{} ended with an error, at most {} ms after the close", crashes.len(), slowest.as_millis()),
    );
    r.check(
        "closed targets leave the target list",
        crashes.iter().all(|c| c.unlisted),
        crashes.iter().map(|c| format!("{} {}", c.kind, c.unlisted)).collect::<Vec<_>>().join(", "),
    );
    r.check(
        "after each close the target reopens and work goes on",
        crashes.iter().all(|c| c.reopened.is_ok()),
        crashes.iter().filter_map(|c| c.reopened.as_ref().err()).cloned().collect::<Vec<_>>().join("; "),
    );
    r.check("the master survived every close and crash", process_usage(master).is_some() && status(&a)["pid"].as_u64() == Some(master as u64), format!("pid {master}"));

    // Worker pool: calls sent at once wait for one of two slots.
    let pool = at_once(&a, &tab);
    let peak = pool.after["peak"].as_u64();
    r.check(
        &format!("{AT_ONCE} vision calls at once all succeed, <= 2 running at a time"),
        pool.failed.is_empty() && peak.is_some_and(|p| (1..=2).contains(&p)),
        format!(
            "peak {} of limit {}, most waiting {}; {} failed{}",
            pool.after["peak"],
            pool.after["limit"],
            pool.most_queued,
            pool.failed.len(),
            pool.failed.iter().take(2).map(|f| format!("; {f}")).collect::<String>()
        ),
    );

    // Leaks: what two more rounds (500 calls, 4 closes) add after the first two.
    for (pid, label) in pids.iter().map(|&p| (p, if p == master { "master".to_string() } else { format!("proxy {p}") })) {
        println!("  {label}: {}", series.iter().filter_map(|m| m.get(&pid)).map(|u| format!("[{}]", usage_line(u))).collect::<Vec<_>>().join(" "));
    }
    let at = |i: usize, p: u32| series.get(i).and_then(|m| m.get(&p)).copied().unwrap_or_default();
    let grew = |p: u32| {
        let (x, y) = (at(2, p), at(ROUNDS, p));
        (
            y.handles as i64 - x.handles as i64,
            y.gdi_objects as i64 - x.gdi_objects as i64,
            y.user_objects as i64 - x.user_objects as i64,
            (y.private_bytes as i64 - x.private_bytes as i64) as f64 / MB,
        )
    };
    let (h, g, u, m) = grew(master);
    r.check(
        "master: no handle, GDI, USER or memory growth over the last 500 calls",
        h <= 10 && g <= 2 && u <= 2 && m <= 3.0,
        format!("handles {h:+}, GDI {g:+}, USER {u:+}, private {m:+.1} MB"),
    );
    let proxy_growth: Vec<_> = proxies.iter().map(|&p| grew(p)).collect();
    r.check(
        "stdio proxies: no handle or memory growth",
        proxy_growth.iter().all(|&(h, _, _, m)| h <= 5 && m <= 1.0),
        proxy_growth.iter().map(|(h, _, _, m)| format!("handles {h:+}, private {m:+.1} MB")).collect::<Vec<_>>().join("; "),
    );

    // Working threads.
    let worst = busy.per_process.iter().map(|(p, n)| (*n, *p)).max().unwrap_or_default();
    r.check(
        "<= 2 working threads per cua-mcp process",
        worst.0 <= 2,
        format!(
            "most at once: {} in pid {} ({} of {} windows over 2); per process {:?}",
            worst.0, worst.1, busy.over, busy.windows, busy.per_process
        ),
    );
    r.check("<= 8 working threads over all cua-mcp processes", busy.total <= 8, format!("most at once: {}", busy.total));

    // Idle: no calls, targets still open, D3D released.
    std::thread::sleep(Duration::from_secs(8));
    let before: Vec<(u32, Usage)> = pids.iter().filter_map(|&p| process_usage(p).map(|u| (p, u))).collect();
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(10));
    let wall = t0.elapsed().as_millis() as f64;
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let mut idle_cpu = Vec::new();
    for (p, u0) in &before {
        if let Some(u1) = process_usage(*p) {
            idle_cpu.push((*p, 100.0 * (u1.cpu_ms - u0.cpu_ms) as f64 / wall));
        }
    }
    let master_cpu = idle_cpu.iter().find(|(p, _)| *p == master).map(|x| x.1).unwrap_or(f64::MAX);
    r.check(
        "idle: master CPU < 3% of one core",
        master_cpu < 3.0,
        format!(
            "master {master_cpu:.2}% of a core ({:.3}% of the machine); proxies {}",
            master_cpu / cores,
            idle_cpu.iter().filter(|(p, _)| *p != master).map(|(_, c)| format!("{c:.2}%")).collect::<Vec<_>>().join(", ")
        ),
    );
    let mu = process_usage(master).unwrap_or_default();
    r.check("idle: master working set < 80 MB", mu.working_set < 80 << 20, usage_line(&mu));
    let vram = gpumem::usage(master, "Dedicated Usage");
    r.check("idle: 0 dedicated VRAM in the master", vram == Some(0), format!("dedicated {vram:?} B"));
    let threads: usize = pids.iter().map(|&p| thread_cycles(&[p]).len()).sum();
    println!("  idle threads: {threads} over {} cua-mcp processes (waiting threads included)", pids.len());

    // Skill engine time: a desktop route replayed 10 times, a web route 5 times on fresh tabs.
    let mut engine_ms: Vec<f64> = Vec::new();
    let mut skill_notes = Vec::new();
    let _ = b.call("skill", json!({"action": "record", "target_id": win}));
    let rec = b.call("act", json!({"target_id": win, "steps": [
        {"op": "type", "name": "Name:", "text": "Ada"},
        {"op": "select", "name": "City:", "text": "Paris"},
        {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada"}
    ]}));
    let saved = b.call("skill", json!({"action": "save", "name": "audit-form"}));
    skill_notes.push(format!("desktop record {:?} save {:?}", rec.as_ref().map(|x| x.0), saved.as_ref().map(|x| x.0)));
    for _ in 0..10 {
        if let Ok((false, t)) = b.call("skill", json!({"action": "run", "name": "audit-form", "target_id": win}))
            && let Some((_, e, _)) = skill_times(&t)
        {
            engine_ms.push(e as f64);
        }
    }
    let desktop_runs = engine_ms.len();
    let _ = a.call("target", json!({"action": "close", "target_id": tab}));
    if let Ok(t) = a.call("target", json!({"action": "open_url", "url": url})).map(|x| first_token(&x.1)) {
        let _ = a.call("skill", json!({"action": "record", "target_id": t}));
        let _ = a.call("act", json!({"target_id": t, "steps": [
            {"op": "type", "name": "Email", "text": "ada@example.com"},
            {"op": "type", "name": "Password", "text": "secret1"},
            {"op": "click", "name": "Sign in", "expect": "text:Products"}
        ]}));
        let _ = a.call("skill", json!({"action": "save", "name": "audit-login"}));
        let _ = a.call("target", json!({"action": "close", "target_id": t}));
        for _ in 0..5 {
            if let Ok((false, t)) = a.call("skill", json!({"action": "run", "name": "audit-login"}))
                && let Some((total, e, on)) = skill_times(&t)
            {
                engine_ms.push(e as f64);
                skill_notes.push(format!("web run {total} ms, engine {e} ms"));
                let _ = a.call("target", json!({"action": "close", "target_id": on}));
            }
        }
    }
    let web_runs = engine_ms.len() - desktop_runs;
    let skill_p95 = p95(&mut engine_ms.clone());
    r.check(
        "skill replay: engine's own time <= 500 ms p95",
        desktop_runs == 10 && web_runs == 5 && skill_p95 <= 500.0,
        format!("{desktop_runs} desktop + {web_runs} web runs, engine p95 {skill_p95:.0} ms, max {:.0} ms; {}", engine_ms.iter().copied().fold(0.0, f64::max), skill_notes.join("; ")),
    );

    let _ = b.call("target", json!({"action": "close", "target_id": win}));
    a.close();
    b.close();
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    r.finish()
}
