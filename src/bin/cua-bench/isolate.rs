//! `target isolate` on the hidden desktop: apps run, are read and driven where the user never sees
//! them, take no focus from the user, and leave with the master.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cua_mcp::client::Elicit;
use serde_json::json;

use super::apps::{ScreenWatch, build_wpf};
use super::{Report, TestInstance, first_token, kill_pid, stats, status, watchdog};

fn pids_of(exe: &str) -> HashSet<u32> {
    cua_mcp::win::running_processes().into_iter().filter(|(_, n)| n.eq_ignore_ascii_case(exe)).map(|(p, _)| p).collect()
}

fn first_line(t: &str) -> String {
    t.lines().next().unwrap_or("").to_string()
}

pub fn isolate(with_electron: bool) -> i32 {
    let mut r = Report::new();
    let ti = TestInstance::new("iso");
    let watch = watchdog::start();
    let c = match ti.client(Elicit::Accept) {
        Ok(c) => c,
        Err(e) => {
            r.check("client starts", false, e);
            return r.finish();
        }
    };
    let code_before = pids_of("Code.exe");

    // Classic Win32 on the hidden desktop.
    let screen = ScreenWatch::start(&["fx-win32.exe"]);
    let t0 = Instant::now();
    let (e, t) = c.call("target", json!({"action": "isolate", "app": "fx-win32"})).unwrap_or_else(|e| (true, e));
    let (shown, _) = screen.stop();
    println!("--- isolate fx-win32 ({} ms, agent start included) ->\n{t}", t0.elapsed().as_millis());
    let sid = first_token(&t);
    r.check("isolate fx-win32: an s-target with its element list", !e && sid.starts_with('s') && t.contains("btn \"Add\""), first_line(&t));
    let elsewhere = pids_of("fx-win32.exe").iter().all(|p| cua_mcp::win::windows_of(*p).is_empty());
    r.check(
        "it runs on a desktop the user does not see (no window of it here)",
        !pids_of("fx-win32.exe").is_empty() && elsewhere && shown.is_empty(),
        format!("processes {:?}, windows here: {}", pids_of("fx-win32.exe"), if elsewhere { "none" } else { "some" }),
    );
    let (e, t) = c
        .call("act", json!({"target_id": sid, "steps": [
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add"},
            {"op": "click", "name": "Add", "expect": "text:Count: 3"},
            {"op": "type", "name": "Name:", "text": "Ada"},
            {"op": "click", "name": "Agree to terms"},
            {"op": "select", "name": "City:", "text": "Paris"},
            {"op": "click", "name": "Submit", "expect": "text:Submitted: Ada, Paris, agree=true"}
        ]}))
        .unwrap_or_else(|e| (true, e));
    r.check("7 steps on the hidden desktop", !e, first_line(&t));
    let _ = stats(&c, true);
    for _ in 0..50 {
        let _ = c.call("observe", json!({"target_id": sid}));
    }
    let s = stats(&c, true);
    let p95 = s["observe"]["p95_ms"].as_f64().unwrap_or(f64::MAX);
    r.check("observe over the agent pipe <= 30 ms p95", p95 <= 30.0, format!("p50 {} ms, p95 {p95} ms (n=50)", s["observe"]["p50_ms"]));
    let (e, t) = c.call("vision", json!({"target_id": sid, "mode": "ocr"})).unwrap_or_else(|e| (true, e));
    r.check("vision reads the window there", !e && t.contains("Count: 3"), super::crate_clip(&t));

    // Plain `target launch` without `isolate` now isolates by default: zero screen flashes.
    let screen_def = ScreenWatch::start(&["fx-win32.exe"]);
    let (e_def, t_def) = c.call("target", json!({"action": "launch", "app": "fx-win32"})).unwrap_or_else(|e| (true, e));
    let (shown_def, _) = screen_def.stop();
    let def_id = first_token(&t_def);
    r.check(
        "default target launch routes to hidden isolation with 0 windows on user screen",
        !e_def && def_id.starts_with('s') && t_def.contains("btn \"Add\"") && shown_def.is_empty(),
        format!("{}; shown {:?}", first_line(&t_def), shown_def),
    );
    let _ = c.call("target", json!({"action": "close", "target_id": def_id}));

    // An app that puts its window on the screen itself: there, the screen is nobody's.
    if build_wpf().is_ok() {
        let screen = ScreenWatch::start(&["fx-wpf.exe"]);
        let (e, t) = c.call("target", json!({"action": "isolate", "app": "fx-wpf", "args": "--at 300,300"})).unwrap_or_else(|e| (true, e));
        let (shown, ms) = screen.stop();
        let wid = first_token(&t);
        let (e2, t2) = c.call("act", json!({"target_id": wid, "steps": [{"op": "click", "name": "Add", "expect": "text:Count: 1"}]})).unwrap_or_else(|e| (true, e));
        r.check(
            "WPF placing itself on screen: nothing reaches the user's screen, it still works",
            !e && !e2 && shown.is_empty(),
            format!("{}; on screen {ms} ms {shown:?}; {}", first_line(&t), first_line(&t2)),
        );
    }

    let st = status(&c);
    r.check(
        "cua/status: the hidden desktop's agent, no child session's",
        st["agents"]["desktop"]["real_input"] == false && st["agents"]["child"].is_null() && st["agent"] == st["agents"]["desktop"],
        format!("agents {} agent {}", st["agents"], st["agent"]),
    );

    // A packaged app: Windows would start it on the user's desktop, so the hidden desktop refuses it
    // (asked for by name: without it, a PC with child sessions on sends it to the child session).
    let gallery_before = pids_of("WinUIGallery.exe");
    let (e, t) = c
        .call("target", json!({"action": "isolate", "app": "Microsoft.WinUI3ControlsGallery_8wekyb3d8bbwe!App", "isolate": "desktop"}))
        .unwrap_or_else(|e| (true, e));
    std::thread::sleep(Duration::from_millis(500));
    r.check(
        "a packaged app (app id) is refused there and nothing is started",
        e && t.contains("target launch") && pids_of("WinUIGallery.exe") == gallery_before,
        first_line(&t),
    );

    // Electron: VS Code on a throwaway profile; it activates itself, but only there.
    if with_electron {
        if let Some(code) = std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join(r"Programs\Microsoft VS Code\Code.exe")).filter(|p| p.exists()) {
            let data = ti.dir.join("vscode-data");
            let _ = std::fs::create_dir_all(data.join("User"));
            let _ = std::fs::create_dir_all(ti.dir.join("vscode-ws"));
            let _ = std::fs::write(
                data.join("User").join("settings.json"),
                r#"{"telemetry.telemetryLevel": "off", "update.mode": "none", "workbench.startupEditor": "none",
                    "workbench.tips.enabled": false, "extensions.autoCheckUpdates": false, "security.workspace.trust.enabled": false,
                    "window.restoreWindows": "none", "chat.disableAIFeatures": true}"#,
            );
            let args = format!(
                "--user-data-dir={} --extensions-dir={} --disable-extensions --skip-welcome --skip-release-notes --disable-workspace-trust --new-window {}",
                data.display(),
                ti.dir.join("vscode-ext").display(),
                ti.dir.join("vscode-ws").display()
            );
            let screen = ScreenWatch::start(&["Code.exe"]);
            let t0 = Instant::now();
            let (e, t) = c.call("target", json!({"action": "isolate", "app": code.to_string_lossy(), "args": args})).unwrap_or_else(|e| (true, e));
            let took = t0.elapsed().as_secs_f64();
            std::thread::sleep(Duration::from_millis(1500));
            let (shown, _) = screen.stop();
            let vid = first_token(&t);
            let n = t.lines().filter(|l| l.starts_with('[')).count();
            println!("--- isolate VS Code ({took:.1} s, {n} elements) ->\n{}", t.lines().take(30).collect::<Vec<_>>().join("\n"));
            r.check("VS Code isolated: nothing on the user's screen", !e && shown.is_empty(), format!("{}; {shown:?}", first_line(&t)));
            r.check("VS Code isolated: the first list already shows its UI (>= 20 elements)", n >= 20, format!("{n} elements in {took:.1} s"));
            let search = t
                .lines()
                .filter(|l| l.starts_with('['))
                .find_map(|l| l.split('"').nth(1).filter(|n| n.starts_with("Search (")).map(str::to_string));
            let opened = match search {
                Some(name) => c
                    .call("act", json!({"target_id": vid, "steps": [{"op": "click", "name": name, "expect": "text:Replace"}]}))
                    .map(|(e, t)| (!e, first_line(&t)))
                    .unwrap_or_else(|e| (false, e)),
                None => (false, "no \"Search (...)\" element".to_string()),
            };
            r.check("VS Code isolated: open the Search view", opened.0, opened.1);
        } else {
            r.check("VS Code is installed", false, "no %LOCALAPPDATA%\\Programs\\Microsoft VS Code\\Code.exe");
        }
    }

    // The master goes away: its agent leaves and takes the apps it started.
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    let deadline = Instant::now() + Duration::from_secs(10);
    let left = || {
        let mut v: Vec<u32> = pids_of("fx-win32.exe").into_iter().chain(pids_of("fx-wpf.exe")).collect();
        v.extend(pids_of("Code.exe").difference(&code_before));
        v
    };
    while !left().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    r.check("apps on the hidden desktop end with the master", left().is_empty(), format!("left: {:?}", left()));
    let w = watch.stop();
    let v = w.violations();
    r.check("FocusWatchdog: 0 violations", v.is_empty(), if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") });
    let log = std::fs::read_to_string(ti.dir.join("logs").join("agent.log")).unwrap_or_default();
    for l in log.lines().filter(|l| l.contains("web content")) {
        println!("agent log: {l}");
    }
    r.finish()
}
