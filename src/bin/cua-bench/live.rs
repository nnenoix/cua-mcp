//! The user's own browser: cua-mcp connects through the browser's DevToolsActivePort, works on the
//! user's tabs without closing them, opens and closes only its own tabs, and draws HUD marks over
//! the visible page. A separate Chrome with its own profile stands in for the user's.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cua_mcp::client::Elicit;
use cua_mcp::web::cdp::Cdp;
use serde_json::json;

use super::{Report, TestInstance, kill_pid, site, status, watchdog};

/// The stand-in user browser: off-screen, started without a window, its tab opened inactive.
struct UserChrome {
    pid: u32,
    dir: PathBuf,
    cdp: std::sync::Arc<Cdp>,
    win_id: i64,
}

impl UserChrome {
    fn start(url: &str) -> Result<(UserChrome, String), String> {
        let exe = cua_mcp::web::chrome::find_chrome(&cua_mcp::config::Config::default()).ok_or("no Chrome")?;
        let dir = std::env::temp_dir().join(format!("cua-bench-userchrome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // A fresh profile would cost the user a failed Windows sign-in.
        cua_mcp::web::chrome::prepare_profile(&dir)?;
        let child = std::process::Command::new(&exe)
            .args([
                format!("--user-data-dir={}", dir.display()),
                "--remote-debugging-port=0".into(),
                "--no-first-run".into(),
                "--no-default-browser-check".into(),
                "--no-startup-window".into(),
                "--do-not-de-elevate".into(),
                "--disable-features=CalculateNativeWinOcclusion,Translate".into(),
                "--disable-renderer-backgrounding".into(),
                "--disable-backgrounding-occluded-windows".into(),
            ])
            .spawn()
            .map_err(|e| e.to_string())?;
        let pid = child.id();
        let (port, path) = wait_port(&dir.join("DevToolsActivePort"))?;
        let cdp = Cdp::connect(port, &path, Duration::from_secs(20))?;
        let r = cdp.call(
            None,
            "Target.createTarget",
            json!({"url": url, "newWindow": true, "background": true, "left": -12000, "top": -12000, "width": 1280, "height": 900}),
            Duration::from_secs(20),
        )?;
        let tid = r["targetId"].as_str().unwrap_or("").to_string();
        let win_id = cdp
            .call(None, "Browser.getWindowForTarget", json!({"targetId": &tid}), Duration::from_secs(5))
            .ok()
            .and_then(|v| v["windowId"].as_i64())
            .unwrap_or(0);
        let me = UserChrome { pid, dir, cdp, win_id };
        Ok((me, tid))
    }

    fn set_minimized(&self, minimized: bool) {
        if self.win_id == 0 {
            return;
        }
        let state = if minimized { "minimized" } else { "normal" };
        let _ = self.cdp.call(
            None,
            "Browser.setWindowBounds",
            json!({"windowId": self.win_id, "bounds": {"windowState": state}}),
            Duration::from_secs(5),
        );
    }

    fn alive(&self) -> bool {
        cua_mcp::win::running_processes().iter().any(|(p, _)| *p == self.pid)
    }
}

impl Drop for UserChrome {
    fn drop(&mut self) {
        // Its whole process tree: the browser was started by this bench.
        let _ = std::process::Command::new("taskkill").args(["/PID", &self.pid.to_string(), "/T", "/F"]).output();
        super::remove_dir_patiently(&self.dir);
    }
}

fn wait_port(file: &Path) -> Result<(u16, String), String> {
    let t0 = Instant::now();
    loop {
        if let Some(v) = std::fs::read_to_string(file).ok().as_deref().and_then(cua_mcp::web::chrome::parse_port_file) {
            return Ok(v);
        }
        if t0.elapsed() > Duration::from_secs(20) {
            return Err("the stand-in browser did not open DevTools".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn id_of(list: &str, kind: &str, title_part: &str) -> Option<String> {
    list.lines().find(|l| l.contains(kind) && l.contains(title_part)).and_then(|l| l.split_whitespace().next()).map(str::to_string)
}

pub fn live() -> i32 {
    let mut r = Report::new();
    let signins = super::SigninWatch::start();
    let port = site::start();
    let url = format!("http://127.0.0.1:{port}/");
    let watch = watchdog::start();
    let (user, _tab) = match UserChrome::start(&url) {
        Ok(v) => v,
        Err(e) => {
            r.check("stand-in user browser starts", false, e);
            return r.finish();
        }
    };
    std::thread::sleep(Duration::from_millis(800));
    let mut ti = TestInstance::new("live");
    ti.envs.push(("CUA_USER_CHROME_DIR", user.dir.to_string_lossy().into_owned()));
    ti.envs.push(("CUA_HUD_OFFSCREEN", "1".into()));
    let c = ti.client(Elicit::Accept).expect("client");

    let (_, t) = c.call("target", json!({"action": "list"})).unwrap_or_default();
    r.check("target list tells that the user's browser can be connected", t.contains("target action=user"), super::crate_clip(&t));
    let t0 = Instant::now();
    let (e, t) = c.call("target", json!({"action": "user"})).unwrap_or((true, String::new()));
    let uid = id_of(&t, "your tab", "Shop").unwrap_or_default();
    r.check(
        "target user connects and lists the user's tab",
        !e && uid.starts_with('u'),
        format!("{} ms: {}", t0.elapsed().as_millis(), super::crate_clip(&t)),
    );
    let (e, t) = c.call("observe", json!({"target_id": uid})).unwrap_or((true, String::new()));
    r.check("observe the user's tab", !e && t.contains("Sign in"), super::crate_clip(&t));
    let (e, t) = c
        .call("act", json!({"target_id": uid, "steps": [
            {"op": "type", "name": "Email", "text": "ada@example.com"},
            {"op": "type", "name": "Password", "text": "secret1"},
            {"op": "click", "name": "Sign in", "expect": "text:Products"}
        ]}))
        .unwrap_or((true, String::new()));
    r.check("act in the user's tab (in the background)", !e, t.lines().next().unwrap_or(""));
    let hud = status(&c)["hud"].clone();
    let p = (hud["last"]["point"][0].as_i64().unwrap_or(0) as i32, hud["last"]["point"][1].as_i64().unwrap_or(0) as i32);
    let page = cua_mcp::win::windows_of(user.pid)
        .into_iter()
        .chain(cua_mcp::win::running_processes().into_iter().filter(|(_, n)| n == "chrome.exe").flat_map(|(q, _)| cua_mcp::win::windows_of(q)))
        .filter(|h| cua_mcp::win::class(*h) == "Chrome_WidgetWin_1")
        .flat_map(cua_mcp::win::children_of)
        .filter(|h| cua_mcp::win::class(*h) == "Chrome_RenderWidgetHostHWND")
        .filter_map(cua_mcp::win::client_rect_screen)
        .find(|(x, y, w, h)| (*x..x + w).contains(&p.0) && (*y..y + h).contains(&p.1));
    r.check("the HUD mark lands on the page area of the user's window", hud["last"]["click"] == true && page.is_some(), format!("point {p:?}, page {page:?}"));
    let (e, t) = c.call("vision", json!({"target_id": uid, "mode": "ocr"})).unwrap_or((true, String::new()));
    r.check("vision of the user's tab in front", !e && t.contains("Products"), super::crate_clip(&t));
    let (e, t) = c.call("net", json!({"target_id": uid, "action": "list"})).unwrap_or((true, String::new()));
    r.check("net list on the user's tab", !e, super::crate_clip(&t));
    let (e, t) = c.call("target", json!({"action": "close", "target_id": uid})).unwrap_or((true, String::new()));
    r.check("the user's own tab cannot be closed", e && t.contains("your own tabs"), t);
    let (e, t) = c.call("target", json!({"action": "open_url", "url": url, "browser": "user"})).unwrap_or((true, String::new()));
    let nid = t.split_whitespace().next().unwrap_or("").to_string();
    r.check("open_url browser=user opens a tab there", !e && nid.starts_with('u') && nid != uid, t.lines().next().unwrap_or(""));
    let (e, t) = c.call("target", json!({"action": "close", "target_id": nid})).unwrap_or((true, String::new()));
    r.check("a tab cua-mcp opened can be closed", !e, t);

    // 1. Background tab inside the user's EXISTING Chrome window: Window A writes an HttpOnly cookie
    //    + IndexedDB token; open_url browser=user opens an inactive tab in the same window (zero new
    //    windows, zero focus steal), shares both HttpOnly cookie and IndexedDB natively, and captures
    //    live pixels directly via `fromSurface: true` without switching tabs.
    let idb_login = format!("http://127.0.0.1:{port}/idb-login");
    let idb_secret = format!("http://127.0.0.1:{port}/idb-secret");
    let (ei1, ti1) = c
        .call("act", json!({"target_id": uid, "steps": [{"op": "navigate", "text": idb_login, "expect": "text:IDB_SAVED"}]}))
        .unwrap_or((true, String::new()));
    let win_a_id = user
        .cdp
        .call(None, "Target.getTargets", json!({}), Duration::from_secs(5))
        .ok()
        .and_then(|v| {
            v["targetInfos"]
                .as_array()?
                .iter()
                .find(|t| t["url"].as_str().is_some_and(|u| u.contains("/idb-login")))
                .and_then(|t| t["targetId"].as_str().map(str::to_string))
        })
        .and_then(|tid| user.cdp.call(None, "Browser.getWindowForTarget", json!({"targetId": tid}), Duration::from_secs(5)).ok())
        .and_then(|w| w["windowId"].as_i64());
    let (ei2, ti2) = c.call("target", json!({"action": "open_url", "url": idb_secret, "browser": "user"})).unwrap_or((true, String::new()));
    let bid = ti2.split_whitespace().next().unwrap_or("").to_string();
    let _ = c.call("act", json!({"target_id": bid, "steps": [{"op": "wait_for", "expect": "text:SECRET_TOKEN_42"}]}));
    let bg_win_id = user
        .cdp
        .call(None, "Target.getTargets", json!({}), Duration::from_secs(5))
        .ok()
        .and_then(|v| {
            v["targetInfos"]
                .as_array()?
                .iter()
                .find(|t| t["url"].as_str().is_some_and(|u| u.contains("/idb-secret")))
                .and_then(|t| t["targetId"].as_str().map(str::to_string))
        })
        .and_then(|tid| user.cdp.call(None, "Browser.getWindowForTarget", json!({"targetId": tid}), Duration::from_secs(5)).ok())
        .and_then(|w| w["windowId"].as_i64());
    r.check(
        "open_url browser=user opens a background tab in the SAME Chrome window (no second window)",
        win_a_id.is_some() && bg_win_id == win_a_id,
        format!("win_a={win_a_id:?}, bg_win={bg_win_id:?}"),
    );
    let (ei3, ti3) = c.call("vision", json!({"target_id": bid, "mode": "ocr"})).unwrap_or((true, String::new()));
    r.check(
        "background tab in user Chrome shares live IndexedDB + HttpOnly cookie and captures via fromSurface without switching tabs",
        !ei1 && !ei2 && !ei3 && ti3.contains("INDEXEDDB VERIFIED") && (ti3.contains("SECRET_TOKEN_42") || ti3.contains("SECRET TOKEN 42")) && !ti3.contains("rendered via hidden agent browser"),
        format!("nav={ei1} ({}) open={ei2} ocr={}", ti1.lines().next().unwrap_or(""), super::crate_clip(&ti3)),
    );
    let _ = c.call("target", json!({"action": "close", "target_id": bid}));

    // 2. User-owned tab inside minimized Window A: vision detects the minimized window immediately
    //    and mirrors HttpOnly cookie + localStorage into an ephemeral incognito context on cua-web-<pid>.
    user.set_minimized(true);
    std::thread::sleep(Duration::from_millis(200));
    let admin_login = format!("http://127.0.0.1:{port}/admin-login");
    let (ea1, ta1) = c
        .call("act", json!({"target_id": uid, "steps": [
            {"op": "navigate", "text": admin_login, "expect": "text:Admin Sign In Complete"},
            {"op": "click", "name": "Open Admin", "expect": "text:ADMIN VERIFIED"}
        ]}))
        .unwrap_or((true, String::new()));
    let (ev, tv) = c.call("vision", json!({"target_id": uid, "mode": "ocr"})).unwrap_or((true, String::new()));
    r.check(
        "vision on a minimized user-owned tab captures live pixels directly without focus steal",
        !ea1 && !ev && tv.contains("ADMIN VERIFIED") && tv.contains("SUPERADMIN"),
        format!("act={ea1} ({}) | ocr={}", ta1.lines().next().unwrap_or(""), super::crate_clip(&tv)),
    );
    let master = status(&c)["pid"].as_u64().unwrap_or(0) as u32;
    c.close();
    kill_pid(master);
    std::thread::sleep(Duration::from_millis(500));
    r.check("the user's browser outlives the master", user.alive(), format!("pid {}", user.pid));
    drop(user);
    let w = watch.stop();
    let v = w.violations();
    r.check(
        "FocusWatchdog: 0 violations",
        v.is_empty(),
        if v.is_empty() { format!("{} fg changes, all user-caused", w.fg.len()) } else { v.join("; ") },
    );
    super::check_no_failed_signins(&mut r, &signins);
    r.finish()
}
