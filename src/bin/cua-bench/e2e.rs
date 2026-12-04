//! Phase 2's end-to-end scenario in one run under one FocusWatchdog: the shop in the agent's
//! Chrome, a Win32 form on the user's desktop, the WinUI 3 Gallery and hotkeys with typing in the
//! child session. The user's foreground and clipboard stay untouched throughout.

use std::time::{Duration, Instant};

use cua_mcp::client::{Client, Elicit};
use serde_json::json;

use super::apps::{QPROMPT, WINUI_APP, WINUI_EXE, first_line, observe_p95, pids_of};
use super::{Report, TestInstance, box_list, clipboard_seq, first_token, inside, kill_pid, ocr_at, ocr_lines, site, status, watchdog};

fn call(c: &Client, tool: &str, args: serde_json::Value) -> (bool, String) {
    c.call(tool, args).unwrap_or_else(|e| (true, e))
}

pub fn e2e() -> i32 {
    let mut r = Report::new();
    if !cua_mcp::child::enabled() {
        println!("child sessions are off on this PC: run `cua-mcp child enable` first");
        return 2;
    }
    if !pids_of(WINUI_EXE).is_empty() {
        // Its single instance would take the activation over: leave the user's window alone.
        r.check("the WinUI 3 Gallery is not open already", false, "close the WinUI 3 Gallery and run again");
        return r.finish();
    }
    let port = site::start();
    let mut ti = TestInstance::new("e2e");
    ti.envs.push(("CUA_ISOLATE", "child".into()));
    ti.envs.push(("CUA_CHROME_MODE", "parked".into()));
    let clip_before = clipboard_seq();
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");
    let t0 = Instant::now();
    let mut signins = super::SigninWatch::start();
    let mut ids = Vec::new();

    // The shop in the agent's Chrome, in the background.
    let (e, t) = call(&c, "target", json!({"action": "open_url", "url": format!("http://127.0.0.1:{port}/")}));
    let web = first_token(&t);
    signins.browser_started();
    r.check("Chrome: the shop opens in the agent's browser", !e && t.contains("Sign in"), first_line(&t));
    let (e, t) = call(
        &c,
        "act",
        json!({"target_id": web, "steps": [
            {"op": "type", "name": "Email", "text": "ada@example.com"},
            {"op": "type", "name": "Password", "text": "secret1"},
            {"op": "click", "name": "Sign in", "expect": "text:Products"},
            {"op": "type", "name": "Search", "text": "lamp"},
            {"op": "key", "key": "Enter", "expect": "text:Desk Lamp"}
        ]}),
    );
    r.check("Chrome: sign in and search in the background", !e, first_line(&t));
    let (p50, p95) = observe_p95(&c, &web, 30);
    r.check("Chrome: observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {p50} ms, p95 {p95} ms (n=30)"));
    ids.push(web);

    // A classic Win32 form, parked on the user's desktop and driven through UIA.
    let (e, t) = call(&c, "target", json!({"action": "launch", "app": "fx-win32", "isolate": "none"}));
    let win32 = first_token(&t);
    let (e2, t2) = call(
        &c,
        "act",
        json!({"target_id": win32, "steps": [
            {"op": "click", "name": "Add", "expect": "text:Count: 1"},
            {"op": "type", "name": "Name:", "text": "Ada"},
            {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada"}
        ]}),
    );
    r.check("Win32: launched parked, three steps in the background", !e && !e2, format!("{} / {}", first_line(&t), first_line(&t2)));
    let (p50, p95) = observe_p95(&c, &win32, 30);
    r.check("Win32: observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {p50} ms, p95 {p95} ms (n=30)"));
    ids.push(win32);

    // The WinUI 3 Gallery, a packaged app: in the child session Windows starts it there, not on the user's screen.
    let (e, t) = call(&c, "target", json!({"action": "isolate", "app": WINUI_APP}));
    let winui = first_token(&t);
    let elements = t.lines().filter(|l| l.starts_with('[')).count();
    r.check("WinUI 3: started in the child session, element list read", !e && elements >= 10, format!("{} ({elements} elements)", first_line(&t)));
    println!("--- WinUI copies after the start: {}", super::apps::describe_pids(WINUI_EXE));
    let (e, t) = call(&c, "act", json!({"target_id": winui, "steps": [{"op": "click", "name": "Basic input", "expect": "text:ToggleSwitch"}]}));
    r.check("WinUI 3: open a section", !e, first_line(&t));
    // Timed once the fresh session and the page transition have settled, as `child` does.
    if let Some(s) = status(&c)["child_session"].as_u64() {
        let waited = super::wait_session_quiet(s as u32, Duration::from_secs(60));
        println!("--- the child session settled in {} ms", waited.as_millis());
    }
    for _ in 0..3 {
        let (_, o) = call(&c, "observe", json!({"target_id": winui}));
        println!("--- observe -> {}", o.lines().take(3).collect::<Vec<_>>().join(" | "));
    }
    let (p50, p95) = observe_p95(&c, &winui, 30);
    r.check("WinUI 3: observe delta <= 30 ms p95", p95 <= 30.0, format!("p50 {p50} ms, p95 {p95} ms (n=30)"));
    ids.push(winui);

    // Hotkeys and typing into a window that takes input only while it is in front.
    let (e, t) = call(&c, "target", json!({"action": "isolate", "app": "fx-fgonly"}));
    let fg = first_token(&t);
    let (e2, _) = call(&c, "act", json!({"target_id": fg, "steps": [{"op": "type", "text": "hello"}, {"op": "key", "key": "Ctrl+S"}]}));
    let (_, o) = call(&c, "vision", json!({"target_id": fg, "mode": "ocr"}));
    r.check(
        "child session: typing and the Ctrl+S hotkey reach a foreground-only window",
        !e && !e2 && o.contains("Typed: hello") && o.contains("Ctrl+S"),
        o.lines().take(4).collect::<Vec<_>>().join(" | "),
    );
    ids.push(fg);

    for id in &ids {
        let (e, t) = call(&c, "target", json!({"action": "close", "target_id": id}));
        println!("--- close {id} -> error={e} {}", first_line(&t));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pids_of(WINUI_EXE).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    r.check("WinUI 3: closed, its process ended", pids_of(WINUI_EXE).is_empty(), format!("left {}", super::apps::describe_pids(WINUI_EXE)));
    let off = c.request("cua/child_logoff", json!({}), Duration::from_secs(30));
    r.check("the child session is logged off at the end", off.as_ref().is_ok_and(|v| v["result"]["logged_off"] == true), format!("{off:?}"));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    println!("--- the whole scenario took {:.1} s", t0.elapsed().as_secs_f64());
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations on the user's desktop", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    let ours = super::agent_browser_shows(&w, &ti);
    r.check("the agent's Chrome showed no window on your desktop (its password bubble included)", ours.is_empty(), ours.join("; "));
    super::check_no_failed_signins(&mut r, &signins);
    let clip_after = clipboard_seq();
    r.check("the user's clipboard is untouched", clip_after == clip_before, format!("sequence {clip_before} -> {clip_after}"));
    r.finish()
}

/// OpenGL and Qt Quick in the child session. On the hidden desktop their frames never reach DWM
/// and capture blank; the child session's desktop is a shown one (to its RDP connection only).
pub fn gpu_in_child() -> i32 {
    let mut r = Report::new();
    if !cua_mcp::child::enabled() {
        println!("child sessions are off on this PC: run `cua-mcp child enable` first");
        return 2;
    }
    let mut ti = TestInstance::new("cgpu");
    ti.envs.push(("CUA_ISOLATE", "child".into()));
    let clip_before = clipboard_seq();
    let watch = watchdog::start();
    let c = ti.client(Elicit::Accept).expect("client");
    let mut ids = Vec::new();

    let gl_log = ti.dir.join("fx-gl.log");
    let (e, t) = call(&c, "target", json!({"action": "isolate", "app": "fx-gl", "args": format!("--log \"{}\"", gl_log.display())}));
    let gl = first_token(&t);
    r.check("OpenGL: fx-gl starts in the child session", !e && gl.starts_with('s'), first_line(&t));
    let (e, o) = call(&c, "vision", json!({"target_id": gl, "mode": "ocr"}));
    println!("--- fx-gl ocr ->\n{o}");
    println!("--- fx-gl's own log ->\n{}", std::fs::read_to_string(&gl_log).unwrap_or_default().lines().take(8).collect::<Vec<_>>().join("\n"));
    let lines = ocr_lines(&o);
    let missing: Vec<&str> = ["GL Test", "Start", "Options", "Quit"].into_iter().filter(|w| ocr_at(&lines, w).is_none()).collect();
    r.check("OpenGL: OCR reads every label of the GL window", !e && missing.is_empty(), format!("missing {missing:?}"));
    let (e, b) = call(&c, "vision", json!({"target_id": gl, "mode": "boxes"}));
    let boxes = box_list(&b);
    let hits = ["Start", "Options", "Quit"]
        .into_iter()
        .filter(|w| ocr_at(&lines, w).is_some_and(|(x, y)| boxes.iter().any(|bx| inside(bx, x, y) && bx.2 >= 100.0 && bx.3 >= 30.0)))
        .count();
    r.check("OpenGL: boxes find the drawn buttons whole", !e && hits == 3, format!("{hits}/3, {} boxes", boxes.len()));
    match ocr_at(&lines, "Options") {
        Some((x, y)) => {
            let (e, _) = call(&c, "act", json!({"target_id": gl, "steps": [{"op": "click", "x": x, "y": y}]}));
            let (_, o2) = call(&c, "vision", json!({"target_id": gl, "mode": "ocr"}));
            r.check("OpenGL: a pixel click on \"Options\" lands", !e && o2.contains("Clicked: Options"), o2.lines().take(6).collect::<Vec<_>>().join(" | "));
        }
        None => r.check("OpenGL: a pixel click on \"Options\" lands", false, "label not found"),
    }
    ids.push(gl);

    if std::path::Path::new(QPROMPT).exists() {
        let (e, t) = call(&c, "target", json!({"action": "isolate", "app": QPROMPT}));
        let qq = first_token(&t);
        let (e2, o) = call(&c, "vision", json!({"target_id": qq, "mode": "ocr"}));
        println!("--- QPrompt ocr ->\n{o}");
        let n = ocr_lines(&o).len();
        r.check("Qt Quick: QPrompt's window captures with text in it", !e && !e2 && n >= 3, format!("{n} OCR lines; {}", first_line(&t)));
        ids.push(qq);
    } else {
        println!("--- QPrompt is not installed: Qt Quick skipped");
    }

    for id in &ids {
        let _ = call(&c, "target", json!({"action": "close", "target_id": id}));
    }
    let off = c.request("cua/child_logoff", json!({}), Duration::from_secs(30));
    r.check("the child session is logged off at the end", off.as_ref().is_ok_and(|v| v["result"]["logged_off"] == true), format!("{off:?}"));
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations on the user's desktop", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    let clip_after = clipboard_seq();
    r.check("the user's clipboard is untouched", clip_after == clip_before, format!("sequence {clip_before} -> {clip_after}"));
    r.finish()
}
