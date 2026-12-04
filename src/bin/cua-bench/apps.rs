//! App classes beyond classic Win32: WPF (own fixture, WPF's UI Automation provider) and Electron
//! (VS Code on a throwaway profile). Each is launched parked, read, driven in the background and
//! closed, while the screen is watched for any window of it showing up there.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cua_mcp::client::{Client, Elicit};
use serde_json::json;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::{Report, TestInstance, first_token, kill_pid, stats, status, watchdog};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Compile fixtures/fx-wpf.cs next to this bench when the exe is missing or older than the source.
pub(super) fn build_wpf() -> Result<PathBuf, String> {
    let out = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("fx-wpf.exe");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join("fx-wpf.cs");
    let age = |p: &Path| p.metadata().and_then(|m| m.modified()).ok();
    if age(&out).is_some() && age(&out) >= age(&src) {
        return Ok(out);
    }
    let fw = Path::new(r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319");
    let wpf = fw.join("WPF");
    let r = |p: PathBuf| format!("/r:{}", p.display());
    let o = std::process::Command::new(fw.join("csc.exe"))
        .args([
            "/nologo".to_string(),
            "/target:winexe".to_string(),
            "/optimize+".to_string(),
            format!("/out:{}", out.display()),
            r(wpf.join("PresentationFramework.dll")),
            r(wpf.join("PresentationCore.dll")),
            r(wpf.join("WindowsBase.dll")),
            r(fw.join("System.Xaml.dll")),
            src.display().to_string(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("csc: {e}"))?;
    if o.status.success() { Ok(out) } else { Err(String::from_utf8_lossy(&o.stdout).into_owned()) }
}

/// Windows of these programs seen on screen (visible, not minimized, inside the desktop) until stopped.
pub(super) struct ScreenWatch {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<(Vec<String>, u32)>,
}

impl ScreenWatch {
    pub(super) fn start(exes: &'static [&'static str]) -> ScreenWatch {
        let stop = Arc::new(AtomicBool::new(false));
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
                std::thread::sleep(Duration::from_millis(5));
                if on {
                    on_ms += t0.elapsed().as_millis() as u32;
                }
            }
            (seen, on_ms)
        });
        ScreenWatch { stop, thread }
    }

    /// Windows seen on screen, and for about how many milliseconds any was there.
    pub(super) fn stop(self) -> (Vec<String>, u32) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().unwrap_or_default()
    }
}

/// Launch parked while watching the screen; returns (is_error, text, (windows seen on screen, ms)).
fn launch(c: &Client, app: &str, args: &str, exes: &'static [&'static str]) -> (bool, String, (Vec<String>, u32)) {
    let watch = ScreenWatch::start(exes);
    let (e, t) = c.call("target", json!({"action": "launch", "app": app, "args": args, "isolate": "none"})).unwrap_or_else(|e| (true, e));
    // Late windows (an app that restores itself after its first paint) count too.
    std::thread::sleep(Duration::from_millis(1500));
    (e, t, watch.stop())
}

pub(super) fn observe_p95(c: &Client, id: &str, n: usize) -> (f64, f64) {
    let _ = stats(c, true);
    for _ in 0..n {
        let _ = c.call("observe", json!({"target_id": id}));
    }
    let s = stats(c, true);
    (s["observe"]["p50_ms"].as_f64().unwrap_or(f64::MAX), s["observe"]["p95_ms"].as_f64().unwrap_or(f64::MAX))
}

pub(super) fn first_line(t: &str) -> String {
    t.lines().next().unwrap_or("").to_string()
}

fn wpf(r: &mut Report, c: &Client) {
    match build_wpf() {
        Ok(p) => r.check("fx-wpf builds with the .NET Framework compiler", true, p.display().to_string()),
        Err(e) => {
            r.check("fx-wpf builds with the .NET Framework compiler", false, e);
            return;
        }
    }
    let (e, t, (shown, _)) = launch(c, "fx-wpf", "", &["fx-wpf.exe"]);
    println!("--- launch fx-wpf ->\n{t}");
    r.check("WPF: launched parked, first element list", !e && t.contains("btn \"Add\""), first_line(&t));
    r.check("WPF: no window on screen during launch", shown.is_empty(), shown.join("; "));
    let id = first_token(&t);
    let (e, t) = c
        .call("act", json!({"target_id": id, "steps": [
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add", "expect": "text:Count: 3"},
            {"op": "type", "name": "Name:", "text": "Ada"},
            {"op": "click", "name": "Agree to terms"},
            {"op": "select", "name": "City:", "text": "Paris"},
            {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada, Paris, agree=true"}
        ]}))
        .unwrap_or_else(|e| (true, e));
    println!("--- act ->\n{t}");
    r.check("WPF: 7 background steps on a form", !e, first_line(&t));
    let (p50, p95) = observe_p95(c, &id, 50);
    r.check("WPF: observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {p50} ms, p95 {p95} ms (n=50)"));
    let (e, t) = c.call("target", json!({"action": "close", "target_id": id})).unwrap_or_else(|e| (true, e));
    r.check("WPF: closed", !e, t);

    // An app that puts its window on the screen itself: the launch guard takes it back off at once.
    let (e, t, (shown, ms)) = launch(c, "fx-wpf", "--at 300,300", &["fx-wpf.exe"]);
    println!("--- launch fx-wpf --at 300,300 ->\n{t}");
    r.check(
        "WPF placing itself on screen: moved off-screen within 500 ms, agent told",
        !e && ms <= 500 && t.contains("note: it put a window on the screen"),
        format!("on screen ~{ms} ms ({}); {}", shown.join("; "), t.lines().find(|l| l.starts_with("note:")).unwrap_or("no note")),
    );
    let id = first_token(&t);
    let _ = c.call("target", json!({"action": "close", "target_id": id}));

    let (e, t, (shown, _)) = launch(c, "fx-win32", "", &["fx-win32.exe"]);
    r.check("classic Win32: launched parked with no window on screen", !e && shown.is_empty(), format!("{}; {}", first_line(&t), shown.join("; ")));
    let id = first_token(&t);
    let _ = c.call("target", json!({"action": "close", "target_id": id}));
}

fn electron(r: &mut Report, c: &Client, dir: &Path) {
    let Some(code) = std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join(r"Programs\Microsoft VS Code\Code.exe")).filter(|p| p.exists()) else {
        r.check("Electron: VS Code is installed", false, "no %LOCALAPPDATA%\\Programs\\Microsoft VS Code\\Code.exe");
        return;
    };
    // A throwaway profile: the user's VS Code settings, extensions and window state stay untouched.
    let data = dir.join("vscode-data");
    let ext = dir.join("vscode-ext");
    let ws = dir.join("vscode-ws");
    let _ = std::fs::create_dir_all(data.join("User"));
    let _ = std::fs::create_dir_all(&ext);
    let _ = std::fs::create_dir_all(&ws);
    let _ = std::fs::write(ws.join("notes.txt"), "hello from cua-mcp\n");
    let _ = std::fs::write(
        data.join("User").join("settings.json"),
        r#"{"telemetry.telemetryLevel": "off", "update.mode": "none", "workbench.startupEditor": "none",
            "workbench.tips.enabled": false, "extensions.autoCheckUpdates": false, "extensions.autoUpdate": false,
            "workbench.enableExperiments": false, "security.workspace.trust.enabled": false, "window.restoreWindows": "none",
            "chat.disableAIFeatures": true}"#,
    );
    let args = format!(
        "--user-data-dir={} --extensions-dir={} --disable-extensions --skip-welcome --skip-release-notes --disable-workspace-trust --new-window {}",
        data.display(),
        ext.display(),
        ws.display()
    );
    let t0 = Instant::now();
    let (e, t, (shown, ms)) = launch(c, &code.to_string_lossy(), &args, &["Code.exe"]);
    println!("--- launch VS Code ({:.1} s) ->\n{}", t0.elapsed().as_secs_f64(), t.lines().take(40).collect::<Vec<_>>().join("\n"));
    let id = first_token(&t);
    let elements = t.lines().filter(|l| l.starts_with('[')).count();
    r.check("Electron: VS Code launched parked, the first list shows its UI (>= 20 elements)", !e && elements >= 20, format!("{} ({elements} elements)", first_line(&t)));
    // VS Code places and activates its window itself: the launch guard takes it back off the screen.
    r.check(
        "Electron: any window it put on screen is off within 500 ms, agent told",
        shown.is_empty() || (ms <= 500 && t.contains("note:")),
        format!("on screen ~{ms} ms ({}); {}", shown.join("; "), t.lines().find(|l| l.starts_with("note:")).unwrap_or("no note")),
    );
    // The activity bar's Search entry, as VS Code names it.
    let search = t
        .lines()
        .filter(|l| l.starts_with('['))
        .find_map(|l| l.split('"').nth(1).filter(|n| n.starts_with("Search (")).map(str::to_string));
    match search {
        Some(name) => {
            let (e, t) = c
                .call("act", json!({"target_id": id, "steps": [{"op": "click", "name": name, "expect": "text:Replace"}]}))
                .unwrap_or_else(|e| (true, e));
            println!("--- act ->\n{}", t.lines().take(20).collect::<Vec<_>>().join("\n"));
            r.check("Electron: open the Search view in the background", !e, first_line(&t));
        }
        None => r.check("Electron: open the Search view in the background", false, "no \"Search (...)\" element in the first list"),
    }
    let (p50, p95) = observe_p95(c, &id, 30);
    r.check("Electron: observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {p50} ms, p95 {p95} ms (n=30)"));
    let (e, t) = c.call("target", json!({"action": "close", "target_id": id})).unwrap_or_else(|e| (true, e));
    r.check("Electron: closed", !e, t);
    // VS Code's helper processes leave with its main process; give them a moment, then report any left.
    std::thread::sleep(Duration::from_secs(3));
    let left: Vec<u32> = cua_mcp::win::running_processes()
        .into_iter()
        .filter(|(p, n)| n.eq_ignore_ascii_case("Code.exe") && cua_mcp::win::windows_of(*p).iter().any(|h| cua_mcp::win::title(*h).contains("vscode-ws")))
        .map(|(p, _)| p)
        .collect();
    r.check("Electron: no window of the throwaway VS Code left", left.is_empty(), format!("{left:?}"));
}

/// The WinUI 3 Gallery from the Store: a packaged WinUI 3 (Windows App SDK) app, started by its
/// AppUserModelID.
pub(super) const WINUI_APP: &str = "Microsoft.WinUI3ControlsGallery_8wekyb3d8bbwe!App";
pub(super) const WINUI_EXE: &str = "WinUIGallery.exe";

pub(super) fn pids_of(exe: &str) -> Vec<u32> {
    cua_mcp::win::running_processes().into_iter().filter(|(_, n)| n.eq_ignore_ascii_case(exe)).map(|(p, _)| p).collect()
}

/// Each running copy of `exe` with its session, its parent and its age: what a failure needs.
pub(super) fn describe_pids(exe: &str) -> String {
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

fn winui(r: &mut Report, c: &Client) {
    if !pids_of(WINUI_EXE).is_empty() {
        // Starting it again would hand the user's own window over; leave it alone.
        r.check("WinUI 3: the Gallery is not open already", false, "close the WinUI 3 Gallery and run again");
        return;
    }
    let t0 = Instant::now();
    let (e, t, (shown, ms)) = launch(c, WINUI_APP, "", &[WINUI_EXE]);
    let lines: Vec<&str> = t.lines().collect();
    println!("--- launch {WINUI_APP} ({:.1} s) ->\n{}", t0.elapsed().as_secs_f64(), lines.iter().take(60).copied().collect::<Vec<_>>().join("\n"));
    let id = first_token(&t);
    let elements = lines.iter().filter(|l| l.starts_with('[')).count();
    r.check("WinUI 3: started by app id, element list read", !e && elements >= 10, format!("{} ({elements} elements)", first_line(&t)));
    r.check(
        "WinUI 3: off the screen within 500 ms, agent told",
        !e && ms <= 500 && t.contains("note:"),
        format!("on screen ~{ms} ms ({}); {}", shown.join("; "), lines.iter().find(|l| l.starts_with("note:")).unwrap_or(&"no note")),
    );
    let (e, t) = c
        .call("act", json!({"target_id": id, "steps": [{"op": "click", "name": "Basic input", "expect": "text:ToggleSwitch"}]}))
        .unwrap_or_else(|e| (true, e));
    println!("--- act ->\n{}", t.lines().take(60).collect::<Vec<_>>().join("\n"));
    r.check("WinUI 3: open a section in the background", !e, first_line(&t));
    if let Some(pid) = pids_of(WINUI_EXE).first() {
        println!("--- UI events in 2 s after the click: {:?}", event_histogram(*pid, Duration::from_secs(2)));
    }
    let (p50, p95) = observe_p95(c, &id, 30);
    r.check("WinUI 3: observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {p50} ms, p95 {p95} ms (n=30)"));
    let (e, t) = c.call("target", json!({"action": "close", "target_id": id})).unwrap_or_else(|e| (true, e));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pids_of(WINUI_EXE).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    r.check("WinUI 3: closed, its process ended", !e && pids_of(WINUI_EXE).is_empty(), format!("{}; left {}", first_line(&t), describe_pids(WINUI_EXE)));
}

static EVENTS: std::sync::Mutex<Vec<(u32, i32)>> = std::sync::Mutex::new(Vec::new());

unsafe extern "system" fn count_event(_: windows::Win32::UI::Accessibility::HWINEVENTHOOK, event: u32, _: windows::Win32::Foundation::HWND, id_object: i32, _: i32, _: u32, _: u32) {
    EVENTS.lock().unwrap().push((event, id_object));
}

/// The UI events a process raises in `time`, most frequent first, as "event/object x count":
/// what keeps its windows from ever being unchanged.
pub(super) fn event_histogram(pid: u32, time: Duration) -> Vec<String> {
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_END, MSG, PM_REMOVE, PeekMessageW, WINEVENT_OUTOFCONTEXT};
    EVENTS.lock().unwrap().clear();
    std::thread::spawn(move || unsafe {
        let hook = SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_END, None, Some(count_event), pid, 0, WINEVENT_OUTOFCONTEXT);
        let end = Instant::now() + time;
        let mut msg = MSG::default();
        while Instant::now() < end {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = UnhookWinEvent(hook);
    })
    .join()
    .ok();
    let mut counts: std::collections::HashMap<(u32, i32), u32> = std::collections::HashMap::new();
    for k in EVENTS.lock().unwrap().iter() {
        *counts.entry(*k).or_default() += 1;
    }
    let mut v: Vec<_> = counts.into_iter().collect();
    v.sort_by_key(|k| std::cmp::Reverse(k.1));
    v.into_iter().map(|((e, o), n)| format!("{e:#06x}/{o} x{n}")).collect()
}

/// How long each foreground spell of `exe` lasted, in ms, until another window had it.
pub(super) const QPROMPT: &str = r"C:\Program Files\qprompt 2.0.1\bin\QPrompt.exe";
const BRAW_PLAYER: &str = r"C:\Program Files (x86)\Blackmagic Design\Blackmagic RAW\Blackmagic RAW Player\BlackmagicRAWPlayer.exe";

/// Elements in an observe or launch listing.
fn element_count(t: &str) -> usize {
    t.lines().filter(|l| l.starts_with('[')).count()
}

/// Qt on the hidden desktop: a Qt Quick app (QPrompt, Kirigami) and a Qt Widgets one (Blackmagic RAW Player).
fn qt(r: &mut Report, c: &Client) {
    for (label, exe, first, click) in [("Qt Quick (QPrompt)", QPROMPT, "btn \"Start prompter\"", "Open drawer"), ("Qt Widgets (Blackmagic RAW Player)", BRAW_PLAYER, "menu \"File\"", "File")] {
        if !Path::new(exe).exists() {
            r.check(&format!("{label}: installed"), false, exe);
            continue;
        }
        let (e, t) = c.call("target", json!({"action": "isolate", "app": exe})).unwrap_or_else(|e| (true, e));
        println!("--- isolate {label} ->\n{t}");
        r.check(&format!("{label}: isolated, its controls in the first list"), !e && t.contains(first), format!("{} ({} elements)", first_line(&t), element_count(&t)));
        let id = first_token(&t);
        let (e, a) = c.call("act", json!({"target_id": id, "steps": [{"op": "click", "name": click, "expect": "changed"}]})).unwrap_or_else(|e| (true, e));
        let (_, o) = c.call("observe", json!({"target_id": id, "mode": "full"})).unwrap_or_else(|e| (true, e));
        println!("--- after click \"{click}\" ->\n{a}\n{o}");
        r.check(&format!("{label}: a background click on \"{click}\" changes the UI"), !e, format!("{} -> {} elements", element_count(&t), element_count(&o)));
        let _ = c.call("act", json!({"target_id": id, "steps": [{"op": "key", "key": "Escape"}]}));
        let _ = c.call("target", json!({"action": "close", "target_id": id}));
    }
}

fn foreground_spells(w: &watchdog::WatchLog, exe: &str) -> Vec<u128> {
    w.fg.iter()
        .enumerate()
        .filter(|(_, c)| c.process.eq_ignore_ascii_case(exe))
        .map(|(i, c)| w.fg.get(i + 1).map_or(u128::MAX, |n| n.at_ms - c.at_ms))
        .collect()
}

/// `which`: "wpf" (default), "electron" or "winui". VS Code and the WinUI 3 Gallery run only when
/// asked: they activate themselves on start, so on the user's desktop they can take the foreground.
pub fn apps(which: &str) -> i32 {
    let mut r = Report::new();
    let ti = TestInstance::new("apps");
    let watch = watchdog::start();
    let c = match ti.client(Elicit::Accept) {
        Ok(c) => c,
        Err(e) => {
            r.check("client starts", false, e);
            return r.finish();
        }
    };
    match which {
        "electron" => electron(&mut r, &c, &ti.dir),
        "winui" => winui(&mut r, &c),
        "qt" => qt(&mut r, &c),
        _ => wpf(&mut r, &c),
    }
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    // These activate themselves on start (Windows hands a packaged app the foreground; Chromium
    // takes it): the launch guard gives it back, and how long they held it is what counts here.
    let taker = match which {
        "winui" => Some(("WinUI 3", WINUI_EXE)),
        "electron" => Some(("Electron", "Code.exe")),
        _ => None,
    };
    if let Some((label, exe)) = taker {
        for f in &w.fg {
            println!("fg {} ms -> {} \"{}\" user_caused={} undo={}", f.at_ms, f.process, f.title, f.user_caused, f.undo);
        }
        let log = std::fs::read_to_string(ti.dir.join("logs").join("master.log")).unwrap_or_default();
        for l in log.lines().filter(|l| l.contains("guard:")) {
            println!("log {l}");
        }
        let now = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        println!("foreground at the end: {} \"{}\"", cua_mcp::win::exe_name(&cua_mcp::win::process_path(cua_mcp::win::pid_of(now))), cua_mcp::win::title(now));
        let spells = foreground_spells(&w, exe);
        r.check(&format!("{label}: any foreground it took was back with the user within 500 ms"), spells.iter().all(|ms| *ms <= 500), format!("spells {spells:?} ms"));
        let others: Vec<String> = v.into_iter().filter(|x| !x.contains(exe)).collect();
        r.check("FocusWatchdog: no other violations", others.is_empty(), others.join("; "));
    } else {
        r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    }
    r.finish()
}
