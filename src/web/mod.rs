//! Web driver: browser tabs through CDP, without OS focus or the real mouse.

pub mod app_cdp;
pub mod bridge;
pub(crate) mod bodies;
mod captcha;
pub mod cdp;
#[cfg_attr(unix, path = "chrome_unix.rs")]
pub mod chrome;
mod input;
mod page;
pub mod keys;
mod nav;
mod observe;
mod parse;
mod upload;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use self::cdp::{Cdp, PageState};
use self::chrome::Chrome;
use self::nav::validate_nav_url;
pub(crate) use self::nav::local_file;
pub(crate) use self::upload::parse_upload_paths;
use crate::config::{ChromeMode, Config};
use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, SessionSnapshot, TargetInfo};
use crate::model::{RawSnapshot, Rect};

const AGENT_JS: &str = include_str!("agent.js");
const T_CALL: Duration = Duration::from_secs(15);
/// Limit for each call that prepares a tab (domains, frame tree, isolated world).
const T_SETUP: Duration = Duration::from_secs(5);
/// How long the other steps of the same operation fail at once after a tab did not answer its setup.
const STALL_COOLDOWN: Duration = Duration::from_secs(2);
const NAV_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the user has to click Allow when cua-mcp connects to their Chrome.
const USER_ALLOW_WAIT: Duration = Duration::from_secs(60);
/// Cooldown before retrying a failed/denied user-Chrome CDP handshake.
const USER_CDP_COOLDOWN: Duration = Duration::from_secs(15);

struct Browser {
    /// None for the user's own browser: not ours to stop.
    chrome: Option<Chrome>,
    cdp: Arc<Cdp>,
    keepalive: Option<String>,
}

/// A tab's viewport: CSS size and device pixels per CSS pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    dpr: f64,
    vw: f64,
    vh: f64,
}

impl View {
    /// The `{dpr, vw, vh}` the page agent reports (`__cua.view()`, also inside `__cua.box()`).
    fn from_page(v: &Value) -> Option<View> {
        let dpr = v["dpr"].as_f64().filter(|d| d.is_finite() && *d > 0.0)?;
        Some(View { dpr, vw: v["vw"].as_f64()?, vh: v["vh"].as_f64()? })
    }

    /// A screenshot (device) pixel as a CSS pixel of the viewport.
    fn css(&self, x: f64, y: f64) -> (f64, f64) {
        (x / self.dpr, y / self.dpr)
    }
}

#[derive(Clone, PartialEq, Eq)]
enum WebMode {
    Agent,
    LiveCdp,
    LiveBridge(u32),
    AppCdp { port: u16, ws_path: String },
}

pub struct WebDriver {
    cfg: Config,
    /// Agent browser, user's Chrome over DevToolsActivePort, or user's Chrome over MV3 bridge.
    mode: WebMode,
    browser: Mutex<Option<Browser>>,
    sessions: Mutex<HashMap<String, String>>,
    /// Per-target lock serializing `attach` and MV3 `detach_idle_sessions` for the same tab.
    target_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Last activity timestamp per attached target (used for MV3 bridge idle auto-detach).
    last_use: Mutex<HashMap<String, Instant>>,
    /// Signals the MV3 bridge idle-detach thread to exit on drop.
    reaper_stop: Arc<AtomicBool>,
    /// Tabs opened in the user's browser by cua-mcp: the only ones it may close.
    opened: Mutex<HashSet<String>>,
    /// Ephemeral incognito mirror targets active during `render_session` (hidden from `list()`).
    mirrors: Mutex<HashSet<String>>,
    /// Preserved network & console history for tabs idle-detached by `detach_idle_sessions`.
    archived: Mutex<HashMap<String, cdp::ArchivedPage>>,
    /// Per-target concise feedback from the last `perform` call (e.g. scroll position telemetry).
    action_notes: Mutex<HashMap<String, String>>,
    /// Tabs that did not answer their setup calls, and when.
    stalled: Mutex<HashMap<String, Instant>>,
}

fn dialog_error(d: &cdp::Dialog) -> String {
    format!("a page dialog is open ({}: {}); click its OK or Cancel element first", d.kind, d.message)
}

/// A call made to prepare a page. An open alert blocks the page until it is answered; that is not a stall.
fn setup_call(cdp: &Cdp, sid: &str, ps: &PageState, method: &str, params: Value, limit: Duration) -> Result<Value, String> {
    let dialog = || ps.data.lock().unwrap_or_else(|e| e.into_inner()).dialog.clone();
    match cdp.call_unless(Some(sid), method, params, limit, || dialog().is_some() || crate::workers::is_cancelled())? {
        Some(r) => Ok(r),
        None => Err(dialog().map_or("request cancelled".into(), |d| dialog_error(&d))),
    }
}

fn eval_value(mut reply: Value) -> Value {
    // Move even large snapshots out of Runtime.evaluate, retaining null for JS undefined.
    reply.get_mut("result").and_then(|r| r.get_mut("value")).map(Value::take).unwrap_or(Value::Null)
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

pub(super) fn parse_fetch_headers(headers: &str) -> Result<Value, String> {
    if headers.trim().is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_str(headers).map_err(|e| format!("headers must be a JSON object string: {e}"))?;
    if !v.is_object() {
        return Err("headers must be a JSON object string".into());
    }
    Ok(v)
}

pub(super) fn format_net_fetch_result(method: &str, v: &Value) -> Result<(String, String), String> {
    if let Some(err) = v.get("err").or_else(|| v.get("__cua_err")).and_then(Value::as_str) {
        return Err(err.to_string());
    }
    let status = v["status"].as_u64().ok_or("fetch failed without an HTTP status")?;
    if (300..400).contains(&status) {
        return Err(format!("fetch redirected with HTTP {status} (redirect following is disabled to enforce net_allowlist)"));
    }
    let final_url = v["url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .ok_or("fetch returned an opaque or URL-less response")?
        .to_string();
    crate::net::record_global_http_status(&final_url, status.min(u16::MAX as u64) as u16, None);
    let shown = format!(
        "{} {} -> {} {}\n{}{}",
        method,
        final_url,
        status,
        v["type"].as_str().unwrap_or(""),
        v["body"].as_str().unwrap_or(""),
        if v["len"].as_u64().unwrap_or(0) > 20_000 { "\n(body clipped at 20000 chars)" } else { "" }
    );
    Ok((final_url, shown))
}

/// Error text from the page agent that names an element by key; the engine maps keys to ids.
pub fn key_ref(key: &str) -> String {
    format!("{{{{key:{key}}}}}")
}

/// Compare browser-reported origins without userinfo or explicit default ports.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host_port = match scheme.as_str() {
        "http" => host_port.strip_suffix(":80"),
        "https" => host_port.strip_suffix(":443"),
        _ => None,
    }.unwrap_or(host_port);
    if host_port.is_empty() { return None; }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

impl WebDriver {
    pub fn new(cfg: Config) -> Arc<WebDriver> {
        WebDriver::with(cfg, WebMode::Agent)
    }

    fn with(cfg: Config, mode: WebMode) -> Arc<WebDriver> {
        let stop = Arc::new(AtomicBool::new(false));
        let d = Arc::new(WebDriver {
            cfg: cfg.clone(),
            mode: mode.clone(),
            browser: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            target_locks: Mutex::new(HashMap::new()),
            last_use: Mutex::new(HashMap::new()),
            reaper_stop: stop.clone(),
            opened: Mutex::new(HashSet::new()),
            mirrors: Mutex::new(HashSet::new()),
            archived: Mutex::new(HashMap::new()),
            action_notes: Mutex::new(HashMap::new()),
            stalled: Mutex::new(HashMap::new()),
        });
        if matches!(mode, WebMode::LiveBridge(_)) && cfg.bridge_detach_secs > 0 {
            let weak = Arc::downgrade(&d);
            let ttl = Duration::from_secs(cfg.bridge_detach_secs);
            let _ = std::thread::Builder::new().name("bridge-reaper".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(2));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Some(drv) = weak.upgrade() else { break };
                    drv.detach_idle_sessions(ttl);
                }
            });
        }
        d
    }

    fn release_target(&self, handle: &str, closed_on: Option<&Cdp>) {
        self.opened.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let tlock = self.target_lock(handle);
        let _tg = tlock.lock().unwrap_or_else(|e| e.into_inner());
        self.archived.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        self.last_use.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        self.stalled.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        let sid = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(handle);
        if let Some(cdp) = closed_on {
            // A successful close need not be followed by a separate detach event.
            if let Some(sid) = &sid { cdp.forget_session(sid); }
            cdp.take_detached(handle);
        } else {
            let cdp = self.browser.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|b| b.cdp.clone());
            if let Some(cdp) = cdp {
                if let Some(sid) = sid.filter(|s| cdp.page(s).is_some()) {
                    let _ = cdp.call(None, "Target.detachFromTarget", json!({"sessionId": sid}), T_CALL);
                    cdp.forget_session(&sid);
                }
                cdp.take_detached(handle);
            }
        }
        // Only the map and this call may hold the lock. A waiting attach must keep the same mutex.
        let mut locks = self.target_locks.lock().unwrap_or_else(|e| e.into_inner());
        if Arc::strong_count(&tlock) == 2 {
            locks.remove(handle);
        }
    }

    fn keep_history(&self, tid: &str, snap: cdp::ArchivedPage) {
        cdp::keep_page(&mut self.archived.lock().unwrap_or_else(|e| e.into_inner()), tid, snap);
    }

    fn target_lock(&self, tid: &str) -> Arc<Mutex<()>> {
        let mut g = self.target_locks.lock().unwrap();
        g.entry(tid.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    /// Detach idle MV3 `chrome.debugger` sessions so Chrome's debugger infobar disappears
    /// automatically when Chrome runs without `--silent-debugger-extension-api`.
    fn detach_idle_sessions(&self, ttl: Duration) {
        let stale: Vec<String> = {
            let lu = self.last_use.lock().unwrap();
            lu.iter().filter(|(_, t)| t.elapsed() >= ttl).map(|(k, _)| k.clone()).collect()
        };
        if stale.is_empty() {
            return;
        }
        let cdp = self.browser.lock().unwrap().as_ref().filter(|b| b.cdp.alive()).map(|b| b.cdp.clone());
        let Some(cdp) = cdp else { return };
        for tid in stale {
            let tlock = self.target_lock(&tid);
            let _tg = tlock.lock().unwrap();
            let should_detach = self.last_use.lock().unwrap().get(&tid).is_some_and(|t| t.elapsed() >= ttl);
            if !should_detach {
                continue;
            }
            // Never detach while an API request or SSE stream is actively receiving data, or Chrome
            // drops the in-flight DevTools network buffer before `net get` can read it.
            let max_net_grace = ttl.saturating_mul(3);
            let idle = self.last_use.lock().unwrap().get(&tid).map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
            let busy_net = idle < max_net_grace
                && self
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&tid)
                    .cloned()
                    .and_then(|sid| cdp.page(&sid))
                    .is_some_and(|ps| {
                        let d = ps.data.lock().unwrap();
                        let recent_net = d.last_net_activity.is_some_and(|t| t.elapsed() < ttl);
                        let active_stream = d.inflight.values().any(|t| t.elapsed() < Duration::from_secs(180));
                        recent_net || active_stream
                    });
            if busy_net {
                continue;
            }
            let sid = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
            self.last_use.lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
            if let Some(sid) = sid {
                if let Some(ps) = cdp.page(&sid) {
                    let (ctx, snap) = {
                        let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
                        (d.context, d.archive())
                    };
                    self.keep_history(&tid, snap);
                    if let Some(ctx) = ctx {
                        let _ = cdp.call(
                            Some(&sid),
                            "Runtime.evaluate",
                            json!({"expression": "window.__cua && __cua.hudOff()", "contextId": ctx, "returnByValue": true}),
                            Duration::from_millis(300),
                        );
                    }
                }
                let _ = cdp.call(Some(&sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": false}), Duration::from_millis(300));
                let _ = cdp.call(None, "Target.detachFromTarget", json!({"sessionId": sid}), Duration::from_secs(1));
                cdp.forget_session(&sid);
                crate::log!("web: auto-detached idle bridge tab {tid}");
            }
        }
        let active_sessions: HashSet<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        self.target_locks
            .lock()
            .unwrap()
            .retain(|k, lock| active_sessions.contains(k) || Arc::strong_count(lock) > 1);
    }

    fn is_live(&self) -> bool {
        !matches!(self.mode, WebMode::Agent)
    }

    /// Start the browser now (used by the engine's lazy factory).
    pub fn start(cfg: Config) -> Result<Arc<WebDriver>, String> {
        let d = WebDriver::new(cfg);
        d.cdp()?;
        Ok(d)
    }

    /// Connect to the browser the user runs: prefers the zero-prompt MV3 bridge (`cua-mcp extension
    /// install`, tunneling full CDP via `chrome.debugger` with 0 Allow dialogs and 0 open TCP ports)
    /// whenever connected, falling back to Chrome's built-in `DevToolsActivePort` CDP.
    pub fn user_or_bridge(cfg: Config) -> Result<Arc<dyn Driver>, String> {
        let user = Arc::new(UserBrowserDriver::new(cfg));
        user.prepare_user()?;
        Ok(user)
    }

    /// Connect to the browser the user runs through its own remote debugging switch
    /// (`chrome://inspect/#remote-debugging` or `--user-data-dir` + `--remote-debugging-port`).
    pub fn user(cfg: Config) -> Result<Arc<WebDriver>, String> {
        let d = WebDriver::with(cfg, WebMode::LiveCdp);
        d.cdp()?;
        Ok(d)
    }

    /// Connect to the user's browser by tunneling full CDP through the connected MV3 extension.
    pub fn user_bridge(cfg: Config) -> Result<Arc<WebDriver>, String> {
        let link = bridge::current().ok_or("MV3 bridge disconnected")?;
        let d = WebDriver::with(cfg, WebMode::LiveBridge(link.link_id()));
        d.cdp()?;
        Ok(d)
    }

    /// Connect to a local loopback Electron/CEF app exposing CDP on `127.0.0.1:<port>`.
    pub fn app_cdp(cfg: Config, port: u16, ws_path: String) -> Result<Arc<WebDriver>, String> {
        let d = WebDriver::with(cfg, WebMode::AppCdp { port, ws_path });
        d.cdp()?;
        Ok(d)
    }

    fn kind(&self) -> Kind {
        match self.mode {
            WebMode::Agent => Kind::Tab,
            WebMode::LiveCdp | WebMode::LiveBridge(_) => Kind::User,
            WebMode::AppCdp { .. } => Kind::AppCdp,
        }
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.browser.lock().unwrap().as_ref().is_some_and(|b| b.cdp.alive())
    }

    fn close_opened_targets(&self) {
        if !self.is_live() {
            return;
        }
        let opened: Vec<String> = self.opened.lock().unwrap().drain().collect();
        let attached: Vec<(String, String)> = self.sessions.lock().unwrap().drain().collect();
        self.last_use.lock().unwrap().clear();
        let cdp = self.browser.lock().unwrap().as_ref().filter(|b| b.cdp.alive()).map(|b| b.cdp.clone());
        if let Some(cdp) = cdp {
            for (tid, sid) in attached {
                if !opened.contains(&tid) {
                    if let Some(ctx) = cdp.page(&sid).and_then(|ps| ps.data.lock().unwrap().context) {
                        let _ = cdp.call(
                            Some(&sid),
                            "Runtime.evaluate",
                            json!({"expression": "window.__cua && __cua.hudOff()", "contextId": ctx, "returnByValue": true}),
                            Duration::from_millis(500),
                        );
                    }
                    let _ = cdp.call(Some(&sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": false}), Duration::from_millis(300));
                    let _ = cdp.call(None, "Target.detachFromTarget", json!({"sessionId": sid}), Duration::from_secs(1));
                    cdp.forget_session(&sid);
                }
            }
            for tid in opened {
                let _ = cdp.call(None, "Target.closeTarget", json!({"targetId": tid}), Duration::from_secs(2));
            }
            if matches!(self.mode, WebMode::LiveBridge(_)) {
                let _ = cdp.call(None, "Cua.cleanupAgentTabs", json!({}), Duration::from_secs(2));
            }
        }
    }

    fn cdp(&self) -> Result<Arc<Cdp>, String> {
        let mut g = self.browser.lock().unwrap();
        let reconnecting = if let Some(b) = g.as_ref() {
            if b.cdp.alive() {
                return Ok(b.cdp.clone());
            }
            crate::log!("web: browser connection lost; restarting");
            true
        } else {
            false
        };
        let lost = g.take();
        let sessions = std::mem::take(&mut *self.sessions.lock().unwrap());
        if let Some(old) = lost.filter(|_| matches!(self.mode, WebMode::LiveBridge(_))) {
            // The tabs outlive the extension worker, and so do their console and network logs.
            for (tid, sid) in sessions {
                if let Some(ps) = old.cdp.page(&sid) {
                    self.keep_history(&tid, ps.data.lock().unwrap_or_else(|e| e.into_inner()).archive());
                }
            }
            // Last, as the old reader may still move a page there.
            for (tid, page) in old.cdp.take_all_detached() {
                self.keep_history(&tid, page);
            }
        }
        match self.mode {
            WebMode::LiveBridge(id) => {
                let link = bridge::link_by_id(id).filter(|l| l.supports_cdp()).ok_or("MV3 CDP bridge is not connected")?;
                let cdp = Cdp::from_bridge(link)?;
                let _ = cdp.send_pipelined(None, "Browser.setDownloadBehavior", json!({"behavior": "default", "eventsEnabled": true}));
                crate::log!("web: connected to the user's browser via MV3 CDP bridge");
                *g = Some(Browser { chrome: None, cdp: cdp.clone(), keepalive: None });
                return Ok(cdp);
            }
            WebMode::LiveCdp => {
                let (port, path) = chrome::user_endpoint(&self.cfg)?;
                let cdp = Cdp::connect(port, &path, USER_ALLOW_WAIT).map_err(|e| {
                    format!("{e}: is that browser still running, and did you allow cua-mcp when it asked? ({})", chrome::USER_HOWTO)
                })?;
                let _ = cdp.send_pipelined(None, "Browser.setDownloadBehavior", json!({"behavior": "default", "eventsEnabled": true}));
                crate::log!("web: connected to the user's browser on port {port}");
                *g = Some(Browser { chrome: None, cdp: cdp.clone(), keepalive: None });
                return Ok(cdp);
            }
            WebMode::AppCdp { port, ref ws_path } => {
                let path = if reconnecting {
                    app_cdp::probe_loopback(port, "app").map(|ep| ep.ws_path).unwrap_or_else(|_| ws_path.clone())
                } else {
                    ws_path.clone()
                };
                let cdp = match Cdp::connect(port, &path, Duration::from_secs(5)) {
                    Ok(c) => c,
                    Err(first_err) if !reconnecting => {
                        let fresh = app_cdp::probe_loopback(port, "app")
                            .map(|ep| ep.ws_path)
                            .map_err(|_| format!("connect CDP app 127.0.0.1:{port}: {first_err}"))?;
                        Cdp::connect(port, &fresh, Duration::from_secs(5))
                            .map_err(|e| format!("connect CDP app 127.0.0.1:{port}: {e}"))?
                    }
                    Err(e) => return Err(format!("connect CDP app 127.0.0.1:{port}: {e}")),
                };
                crate::log!("web: connected to local CDP app on 127.0.0.1:{port}");
                *g = Some(Browser { chrome: None, cdp: cdp.clone(), keepalive: None });
                return Ok(cdp);
            }
            WebMode::Agent => {}
        }
        let chrome = chrome::launch(&self.cfg)?;
        let cdp = Cdp::connect(chrome.port, &chrome.ws_path, Duration::from_secs(20))?;
        let dl_dir = crate::config::data_dir().join("downloads");
        let _ = std::fs::create_dir_all(&dl_dir);
        let dl_str = dl_dir.to_string_lossy().into_owned();
        cdp.set_download_dir(dl_str.clone());
        let _ = cdp.send_pipelined(
            None,
            "Browser.setDownloadBehavior",
            json!({"behavior": "allow", "downloadPath": dl_str, "eventsEnabled": true}),
        );
        let keepalive = match chrome.mode {
            // Started without a window: open the one that keeps the browser alive, inactive.
            ChromeMode::Parked => cdp
                .call(
                    None,
                    "Target.createTarget",
                    json!({"url": "about:blank", "newWindow": true, "background": true,
                           "left": crate::win::PARK_X, "top": crate::win::PARK_Y, "width": 1280, "height": 900}),
                    T_CALL,
                )
                .ok()
                .and_then(|r| r["targetId"].as_str().map(str::to_string)),
            ChromeMode::Headless => cdp
                .call(None, "Target.getTargets", json!({}), T_CALL)
                .ok()
                .and_then(|r| r["targetInfos"].as_array().and_then(|a| a.iter().find(|t| t["type"] == "page").and_then(|t| t["targetId"].as_str()).map(str::to_string))),
        };
        if chrome.mode == ChromeMode::Parked {
            park_browser_windows(chrome.pid);
        }
        *g = Some(Browser { chrome: Some(chrome), cdp: cdp.clone(), keepalive });
        Ok(cdp)
    }

    fn keepalive(&self) -> Option<String> {
        self.browser.lock().unwrap().as_ref().and_then(|b| b.keepalive.clone())
    }

    fn chrome_pid(&self) -> Option<(u32, ChromeMode)> {
        self.browser.lock().unwrap().as_ref().and_then(|b| b.chrome.as_ref().map(|c| (c.pid, c.mode)))
    }

    /// Where an element (or a viewport pixel) of a visible tab of the user's browser is on screen.
    fn live_mark(&self, handle: &str, key: Option<&str>, pixel: Option<(f64, f64)>, click: bool) -> Option<crate::hud::Mark> {
        let arg = key.map(js_str).unwrap_or_else(|| "null".into());
        let b = self.eval(handle, &format!("__cua.box({arg})"), false, Duration::from_secs(2)).ok()?;
        if b["vis"].as_str() != Some("visible") {
            return None;
        }
        let view = View::from_page(&b).filter(|v| v.vw > 0.0)?;
        let (top, (vx, vy, pw, ph)) = viewport_on_screen(b["title"].as_str().unwrap_or(""))?;
        let k = pw as f64 / view.vw;
        let at = |x: f64, y: f64| (vx + (x * k).round() as i32, vy + (y * k).round() as i32);
        let rect = key.and_then(|_| {
            let (x, y) = at(b["x"].as_f64()?, b["y"].as_f64()?);
            Some((x, y, (b["w"].as_f64()? * k).round() as i32, (b["h"].as_f64()? * k).round() as i32))
        });
        let point = match pixel {
            Some((x, y)) => {
                let (x, y) = view.css(x, y);
                Some(at(x, y))
            }
            None => rect.map(|(x, y, w, h)| (x + w / 2, y + h / 2)),
        };
        // Parts of the page scrolled out of view are not drawn over the browser's own UI.
        let inside = |(x, y): (i32, i32)| x >= vx && y >= vy && x < vx + pw && y < vy + ph;
        let point = point.filter(|p| inside(*p));
        let rect = rect.filter(|(x, y, w, h)| inside((x + w / 2, y + h / 2)));
        (point.is_some() || rect.is_some()).then_some(crate::hud::Mark {
            point,
            rect,
            click: click && point.is_some(),
            target: Some(top),
        })
    }

    fn attach(&self, target: &str) -> Result<(Arc<Cdp>, String, Arc<PageState>), String> {
        let cdp = self.cdp()?;
        let tlock = self.target_lock(target);
        let _tg = tlock.lock().unwrap();
        if self.stalled.lock().unwrap().get(target).is_some_and(|t| t.elapsed() < STALL_COOLDOWN) {
            return Err(format!("page is not responding: no answer in {}ms", T_SETUP.as_millis()));
        }
        self.last_use.lock().unwrap().insert(target.to_string(), Instant::now());
        if let Some(sid) = self.sessions.lock().unwrap().get(target).cloned()
            && let Some(ps) = cdp.page(&sid)
                && !ps.data.lock().unwrap().closed {
                    return Ok((cdp, sid, ps));
                }
        let r = cdp
            .call(None, "Target.attachToTarget", json!({"targetId": target, "flatten": true}), T_CALL)
            .map_err(|e| if e.contains("No target with given id") { cdp::TAB_CLOSED.to_string() } else { e })
            .inspect_err(|e| self.note_stall(target, e))?;
        let sid = r["sessionId"].as_str().ok_or("attach: no session")?.to_string();
        // Before the page exists: one detached right away leaves an empty archive there.
        let saved = self.archived.lock().unwrap_or_else(|e| e.into_inner()).remove(target);
        let saved = cdp.take_detached(target).or(saved);
        let ps = cdp.add_page(&sid, target);
        let had_history = saved.is_some();
        if let Some(saved) = saved {
            ps.data.lock().unwrap_or_else(|e| e.into_inner()).restore(saved);
        }
        // Until setup succeeds, no entry in sessions owns this debugger attachment.
        let rollback = |e: &String| {
            self.note_stall(target, e);
            let _ = cdp.send_pipelined(None, "Target.detachFromTarget", json!({"sessionId": sid}));
            cdp.forget_session(&sid);
            self.last_use.lock().unwrap().remove(target);
            if had_history {
                let history = ps.data.lock().unwrap_or_else(|e| e.into_inner()).archive();
                self.archived.lock().unwrap_or_else(|e| e.into_inner()).insert(target.into(), history);
            }
        };
        cdp.call(Some(&sid), "Page.enable", json!({}), T_SETUP).inspect_err(rollback)?;
        // Keep Runtime.enable lazy by default on both agent (t*) and user (u*) tabs to avoid the V8
        // console/Error.stack CDP anti-bot detection; Runtime.enable activates on observe mode=console.
        let _ = cdp.send_pipelined(Some(&sid), "Network.enable", json!({"maxTotalBufferSize": 25_000_000, "maxResourceBufferSize": 10_000_000}));
        let _ = cdp.send_pipelined(Some(&sid), "Page.setInterceptFileChooserDialog", json!({"enabled": true}));
        // Suppress native desktop FedCmAccountSelectionView dialogs on background tabs (avoids
        // Chromium 158 browser-process null-widget crash when FedCM triggers in an inactive tab).
        let _ = cdp.send_pipelined(Some(&sid), "FedCm.enable", json!({"disableRejectionDelay": false}));
        let _ = cdp.send_pipelined(Some(&sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": true}));
        let _ = cdp.send_pipelined(Some(&sid), "Page.setWebLifecycleState", json!({"state": "active"}));
        if self.mode == WebMode::Agent
            && self.cfg.chrome_mode == ChromeMode::Headless
            && let Ok(ver) = cdp.call(None, "Browser.getVersion", json!({}), Duration::from_secs(2))
            && let Some(ua) = ver["userAgent"].as_str()
            && ua.contains("HeadlessChrome")
        {
            let clean_ua = ua.replace("HeadlessChrome", "Chrome");
            let full_ver = ua
                .split("HeadlessChrome/")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .unwrap_or("136.0.0.0");
            let major = full_ver.split('.').next().unwrap_or("136");
            let _ = cdp.send_pipelined(
                Some(&sid),
                "Emulation.setUserAgentOverride",
                json!({
                    "userAgent": clean_ua,
                    "userAgentMetadata": {
                        "brands": [
                            {"brand": "Chromium", "version": major},
                            {"brand": "Google Chrome", "version": major},
                            {"brand": "Not.A/Brand", "version": "99"}
                        ],
                        "fullVersionList": [
                            {"brand": "Chromium", "version": full_ver},
                            {"brand": "Google Chrome", "version": full_ver},
                            {"brand": "Not.A/Brand", "version": "99.0.0.0"}
                        ],
                        "fullVersion": full_ver,
                        "platform": if cfg!(windows) { "Windows" } else if cfg!(target_os = "macos") { "macOS" } else { "Linux" },
                        "platformVersion": if cfg!(windows) { "15.0.0" } else if cfg!(target_os = "macos") { "14.0.0" } else { "6.6.0" },
                        "architecture": if cfg!(target_arch = "aarch64") { "arm" } else { "x86" },
                        "model": "",
                        "mobile": false,
                        "bitness": "64",
                        "wow64": false
                    }
                }),
            );
        }
        let _ = cdp.send_pipelined(
            Some(&sid),
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
        );
        let ft = setup_call(&cdp, &sid, &ps, "Page.getFrameTree", json!({}), T_SETUP).inspect_err(rollback)?;
        {
            let mut d = ps.data.lock().unwrap();
            // A navigation event that got here first is newer than this answer.
            if d.main_frame.is_empty() {
                d.main_frame = ft["frameTree"]["frame"]["id"].as_str().unwrap_or("").to_string();
                d.url = ft["frameTree"]["frame"]["url"].as_str().unwrap_or("").to_string();
            }
            d.runtime_enabled = false;
        }
        if had_history {
            self.sync_fetch_interception(&cdp, &sid, &ps, T_SETUP).inspect_err(rollback)?;
            let metrics = ps.data.lock().unwrap().metrics.clone();
            if let Some(m) = metrics {
                let touch = json!({"enabled": m["mobile"]});
                let _ = cdp.send_pipelined(Some(&sid), "Emulation.setDeviceMetricsOverride", m);
                let _ = cdp.send_pipelined(Some(&sid), "Emulation.setTouchEmulationEnabled", touch);
            }
        }
        self.sessions.lock().unwrap().insert(target.to_string(), sid.clone());
        Ok((cdp, sid, ps))
    }

    fn note_stall(&self, target: &str, e: &str) {
        if nav::timed_out(e) {
            self.stalled.lock().unwrap().insert(target.to_string(), Instant::now());
        }
    }

    /// Give up a debugger session whose page does not answer; the next operation attaches afresh.
    fn drop_stalled(&self, cdp: &Cdp, sid: &str, ps: &PageState) {
        let target = ps.data.lock().unwrap_or_else(|e| e.into_inner()).target_id.clone();
        let tlock = self.target_lock(&target);
        let _tg = tlock.lock().unwrap_or_else(|e| e.into_inner());
        // Another caller may have given this session up already and attached anew.
        if self.sessions.lock().unwrap().get(&target).is_none_or(|s| s != sid) { return; }
        self.stalled.lock().unwrap().insert(target.clone(), Instant::now());
        // Readers take the history of a tab without a session, so it has to be there first.
        self.keep_history(&target, ps.data.lock().unwrap_or_else(|e| e.into_inner()).archive());
        self.sessions.lock().unwrap().remove(&target);
        let _ = cdp.send_pipelined(None, "Target.detachFromTarget", json!({"sessionId": sid}));
        cdp.forget_session(sid);
    }

    /// The isolated world with the agent installed; recreated after navigations. `limit` bounds
    /// each setup call: a full `T_SETUP` without an answer also drops the session.
    fn context(&self, cdp: &Cdp, sid: &str, ps: &PageState, limit: Duration) -> Result<i64, String> {
        for _ in 0..2 {
            let (frame, epoch) = {
                let d = ps.data.lock().unwrap();
                if d.closed { return Err(cdp::TAB_CLOSED.into()); }
                if let Some(c) = d.context { return Ok(c); }
                (d.main_frame.clone(), d.contexts_epoch)
            };
            let installed = self.install_context(cdp, sid, ps, frame, limit);
            if limit >= T_SETUP && installed.as_ref().is_err_and(|e| nav::timed_out(e)) {
                self.drop_stalled(cdp, sid, ps);
                return installed;
            }
            let mut d = ps.data.lock().unwrap();
            if d.closed { return Err(cdp::TAB_CLOSED.into()); }
            // Navigation can invalidate the world while Runtime.evaluate is still in flight.
            if d.contexts_epoch != epoch { continue; }
            let ctx = installed?;
            d.context = Some(ctx);
            return Ok(ctx);
        }
        Err("page navigated during agent installation".into())
    }

    fn install_context(&self, cdp: &Cdp, sid: &str, ps: &PageState, frame: String, limit: Duration) -> Result<i64, String> {
        let call = |method: &str, params: Value| setup_call(cdp, sid, ps, method, params, limit);
        let frame = if frame.is_empty() {
            let ft = call("Page.getFrameTree", json!({}))?;
            ft["frameTree"]["frame"]["id"].as_str().unwrap_or("").to_string()
        } else {
            frame
        };
        let r = call("Page.createIsolatedWorld", json!({"frameId": frame, "worldName": "", "grantUniveralAccess": true}))?;
        let ctx = r["executionContextId"].as_i64().ok_or("no isolated world")?;
        let r = call("Runtime.evaluate", json!({"expression": AGENT_JS, "contextId": ctx, "returnByValue": true}))?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(format!("page agent failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
        }
        if self.is_live() && self.cfg.page_overlay && self.cfg.hud && !self.cfg.stealth {
            let _ = cdp.call(
                Some(sid),
                "Runtime.evaluate",
                json!({"expression": "__cua.hudInit()", "contextId": ctx, "returnByValue": true}),
                Duration::from_secs(2),
            );
        }
        Ok(ctx)
    }

    fn eval(&self, target: &str, expr: &str, await_promise: bool, timeout: Duration) -> Result<Value, String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let deadline = Instant::now() + timeout + Duration::from_secs(2);
        let mut last_err = String::new();
        for _ in 0..4 {
            if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
                return Err(dialog_error(&d));
            }
            let ctx = self.context(&cdp, &sid, &ps, T_SETUP)?;
            let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
            match cdp.call(Some(&sid), "Runtime.evaluate", json!({"expression": expr, "contextId": ctx, "returnByValue": true, "awaitPromise": await_promise}), left) {
                Ok(r) => {
                    if let Some(ex) = r.get("exceptionDetails") {
                        let desc = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("error").to_string();
                        if desc.contains("__cua") || desc.contains("context") {
                            ps.data.lock().unwrap().context = None;
                            last_err = desc;
                            continue;
                        }
                        return Err(format!("page script error: {}", crate::model::clip(&desc, 200)));
                    }
                    return Ok(eval_value(r));
                }
                Err(e) if nav::timed_out(&e) => return Err(e),
                Err(e) if (e.contains("context") || e.contains("navigated")) && !ps.data.lock().unwrap().closed => {
                    ps.data.lock().unwrap().context = None;
                    // A navigation is replacing the document: wait for it to load.
                    let loads = ps.data.lock().unwrap().loads;
                    ps.wait_until(Instant::now() + Duration::from_secs(10).min(deadline.saturating_duration_since(Instant::now())), |d| {
                        d.loads > loads || !d.loading || d.closed
                    });
                    last_err = e;
                }
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Err(format!("page is not responding: {last_err}"))
    }

    /// Read at each use: browser zoom or a move to another monitor changes the dpr at any time.
    fn view(&self, target: &str) -> Result<View, String> {
        let v = self.eval(target, "__cua.view()", false, T_CALL)?;
        View::from_page(&v).ok_or_else(|| format!("the page reported no usable viewport: {v}"))
    }

    fn subframe_backend_node(&self, cdp: &Cdp, parent_sid: &str, frame_id: &str) -> Option<i64> {
        let owner = cdp.call(Some(parent_sid), "DOM.getFrameOwner", json!({"frameId": frame_id}), Duration::from_secs(2)).ok()?;
        owner["backendNodeId"].as_i64()
    }

    fn scroll_subframe_into_view(&self, cdp: &Cdp, parent_sid: &str, frame_id: &str) {
        if let Some(backend_id) = self.subframe_backend_node(cdp, parent_sid, frame_id) {
            let _ = cdp.call(Some(parent_sid), "DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": backend_id}), Duration::from_secs(2));
        }
    }

    /// Viewport-relative `(x, y, w, h)` CSS content box of a cross-origin OOPIF iframe on its parent page.
    /// Prefers `DOM.getBoxModel` (`model.content`) so iframe border/padding does not offset click coords.
    fn subframe_box(&self, cdp: &Cdp, parent_sid: &str, frame_id: &str) -> Option<(f64, f64, f64, f64)> {
        let backend_id = self.subframe_backend_node(cdp, parent_sid, frame_id)?;
        let quad_rect = |q: &[Value]| -> Option<(f64, f64, f64, f64)> {
            if q.len() < 8 {
                return None;
            }
            let x0 = q[0].as_f64()?;
            let y0 = q[1].as_f64()?;
            let x1 = q[2].as_f64()?;
            let y3 = q[7].as_f64()?;
            Some((x0, y0, (x1 - x0).max(0.0), (y3 - y0).max(0.0)))
        };
        if let Ok(b) = cdp.call(Some(parent_sid), "DOM.getBoxModel", json!({"backendNodeId": backend_id}), Duration::from_secs(2))
            && let Some(content) = b["model"]["content"].as_array()
            && let Some(rect) = quad_rect(content)
        {
            return Some(rect);
        }
        let q = cdp.call(Some(parent_sid), "DOM.getContentQuads", json!({"backendNodeId": backend_id}), Duration::from_secs(2)).ok()?;
        let quad = q["quads"].as_array()?.first()?.as_array()?;
        quad_rect(quad)
    }

    /// Discover same-site cross-origin child frames (e.g. `accounts.hcaptcha.com` -> `newassets.hcaptcha.com`)
    /// that Chromium keeps in the parent renderer process (no `Target.attachedToTarget` OOPIF event,
    /// yet blocked from `iframe.contentDocument` by SOP) via `Page.getFrameTree`.
    fn sync_inproc_subframes(&self, cdp: &Cdp, parent_sid: &str, ps: &PageState) {
        let epoch = ps.data.lock().unwrap_or_else(|e| e.into_inner()).frames_epoch;
        let Ok(ft) = cdp.call(Some(parent_sid), "Page.getFrameTree", json!({}), Duration::from_secs(2)) else {
            return;
        };
        let root_url = ft["frameTree"]["frame"]["url"].as_str().unwrap_or("");
        let main_origin = origin_of(root_url);
        let mut found: Vec<(String, String)> = Vec::new();
        fn walk_tree(node: &Value, main_origin: Option<&str>, out: &mut Vec<(String, String)>) {
            let Some(children) = node["childFrames"].as_array() else { return };
            for ch in children {
                let fid = ch["frame"]["id"].as_str().unwrap_or("");
                let url = ch["frame"]["url"].as_str().unwrap_or("");
                if !fid.is_empty()
                    && (url.starts_with("http://") || url.starts_with("https://"))
                    && let Some(orig) = origin_of(url)
                    && main_origin.is_none_or(|mo| mo != orig)
                {
                    out.push((fid.to_string(), url.to_string()));
                }
                walk_tree(ch, main_origin, out);
            }
        }
        walk_tree(&ft["frameTree"], main_origin.as_deref(), &mut found);
        let live_ids: HashSet<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
        let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
        if d.frames_epoch != epoch { return; }
        d.frames_dirty = false;
        d.subframes.retain(|fid, sf| !sf.in_process || live_ids.contains(fid.as_str()));
        for (fid, url) in found {
            match d.subframes.get_mut(&fid) {
                Some(sf) if sf.in_process => {
                    if sf.url != url {
                        sf.url = url;
                        sf.invalidate_context();
                        sf.skip_until = None;
                    }
                }
                Some(_) => {}
                None => {
                    d.subframes.insert(
                        fid.clone(),
                        cdp::SubFrame {
                            session_id: parent_sid.to_string(),
                            target_id: fid,
                            url,
                            context: None,
                            context_epoch: cdp::SubFrame::next_context_epoch(),
                            initialized: true,
                            in_process: true,
                            skip_until: None,
                        },
                    );
                }
            }
        }
    }

    fn subframe_context(&self, cdp: &Cdp, ps: &PageState, frame_id: &str) -> Result<(String, i64), String> {
        for _ in 0..2 {
            let (child_sid, epoch, initialized) = {
                let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
                if d.closed { return Err(cdp::TAB_CLOSED.into()); }
                let sf = d.subframes.get(frame_id).ok_or("iframe is gone")?;
                if let Some(ctx) = sf.context { return Ok((sf.session_id.clone(), ctx)); }
                (sf.session_id.clone(), sf.context_epoch, sf.initialized)
            };
            let installed = self.install_subframe_context(cdp, ps, frame_id, &child_sid, initialized);
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            if d.closed { return Err(cdp::TAB_CLOSED.into()); }
            let sf = d.subframes.get_mut(frame_id).ok_or("iframe is gone")?;
            if sf.context_epoch != epoch { continue; }
            let ctx = installed?;
            sf.context = Some(ctx);
            return Ok((child_sid, ctx));
        }
        Err("iframe navigated during agent installation".into())
    }

    fn install_subframe_context(&self, cdp: &Cdp, ps: &PageState, frame_id: &str, child_sid: &str, initialized: bool) -> Result<i64, String> {
        if !initialized {
            let _ = cdp.send_pipelined(Some(child_sid), "Page.enable", json!({}));
            let _ = cdp.send_pipelined(Some(child_sid), "Page.setInterceptFileChooserDialog", json!({"enabled": true}));
            if ps.data.lock().unwrap_or_else(|e| e.into_inner()).runtime_enabled {
                let _ = cdp.send_pipelined(Some(child_sid), "Runtime.enable", json!({}));
            }
            let _ = cdp.send_pipelined(Some(child_sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": true}));
            if let Some(sf) = ps.data.lock().unwrap_or_else(|e| e.into_inner()).subframes.get_mut(frame_id)
                && sf.session_id == child_sid
            {
                sf.initialized = true;
            }
        }
        let r = cdp.call(
            Some(child_sid),
            "Page.createIsolatedWorld",
            json!({"frameId": frame_id, "worldName": "", "grantUniveralAccess": true}),
            Duration::from_secs(5),
        )?;
        let ctx = r["executionContextId"].as_i64().ok_or("no iframe isolated world")?;
        let r = cdp.call(Some(child_sid), "Runtime.evaluate", json!({"expression": AGENT_JS, "contextId": ctx, "returnByValue": true}), Duration::from_secs(5))?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(format!("iframe agent failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
        }
        Ok(ctx)
    }

    fn eval_subframe(&self, target: &str, frame_id: &str, expr: &str, await_promise: bool, timeout: Duration) -> Result<Value, String> {
        let (cdp, _, ps) = self.attach(target)?;
        for _ in 0..2 {
            if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
                return Err(dialog_error(&d));
            }
            let (child_sid, ctx) = self.subframe_context(&cdp, &ps, frame_id)?;
            match cdp.call(
                Some(&child_sid),
                "Runtime.evaluate",
                json!({"expression": expr, "contextId": ctx, "returnByValue": true, "awaitPromise": await_promise}),
                timeout,
            ) {
                Ok(r) => {
                    if let Some(ex) = r.get("exceptionDetails") {
                        let desc = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("error").to_string();
                        if desc.contains("__cua") || desc.contains("context") {
                            if let Some(sf) = ps.data.lock().unwrap().subframes.get_mut(frame_id)
                                && sf.session_id == child_sid
                            {
                                sf.context = None;
                            }
                            continue;
                        }
                        return Err(format!("iframe script error: {}", crate::model::clip(&desc, 200)));
                    }
                    return Ok(eval_value(r));
                }
                Err(e) if nav::timed_out(&e) => return Err(e),
                Err(e) if e.contains("context") || e.contains("navigated") => {
                    if let Some(sf) = ps.data.lock().unwrap().subframes.get_mut(frame_id)
                        && sf.session_id == child_sid
                    {
                        sf.context = None;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err("iframe is not responding".into())
    }

    fn clear_context(&self, ps: &PageState, frame_id: Option<&str>, sid: &str) {
        let mut d = ps.data.lock().unwrap();
        match frame_id {
            Some(fid) => {
                if let Some(sf) = d.subframes.get_mut(fid)
                    && sf.session_id == sid
                {
                    sf.context = None;
                }
            }
            None => d.context = None,
        }
    }

    fn hud_at(&self, target: &str, x: f64, y: f64, click: bool, label: &str, rect: Option<Rect>) {
        if !self.is_live() || !self.cfg.page_overlay || !self.cfg.hud || self.cfg.stealth {
            return;
        }
        let r = rect.unwrap_or_default();
        let expr = format!(
            "__cua.hudMove({x:.1}, {y:.1}, {}, {}, {:.1}, {:.1}, {:.1}, {:.1})",
            if click { "true" } else { "false" },
            js_str(label),
            r.x,
            r.y,
            r.w,
            r.h
        );
        let _ = self.eval(target, &expr, false, Duration::from_secs(1));
    }

    fn hud_key(&self, target: &str, key: &str, click: bool, label: &str) {
        if !self.is_live() || !self.cfg.page_overlay || !self.cfg.hud || self.cfg.stealth {
            return;
        }
        if let Some((frame_id, inner)) = parse_frame_key(key) {
            if let Ok((cdp, parent_sid, _)) = self.attach(target)
                && let Some((ox, oy, _, _)) = self.subframe_box(&cdp, &parent_sid, frame_id)
                && let Ok(b) = self.eval_subframe(target, frame_id, &format!("__cua.box({})", js_str(inner)), false, Duration::from_secs(1))
                && let (Some(x), Some(y), Some(w), Some(h)) = (b["x"].as_f64(), b["y"].as_f64(), b["w"].as_f64(), b["h"].as_f64())
                && w > 0.0
                && h > 0.0
            {
                self.hud_at(target, ox + x + w / 2.0, oy + y + h / 2.0, click, label, Some(Rect { x: ox + x, y: oy + y, w, h }));
            }
            return;
        }
        let expr = format!("__cua.hudKey({}, {}, {})", js_str(key), if click { "true" } else { "false" }, js_str(label));
        let _ = self.eval(target, &expr, false, Duration::from_secs(1));
    }

    fn page_state(&self, target: &str) -> Result<Arc<PageState>, String> {
        Ok(self.attach(target)?.2)
    }

    fn sync_fetch_interception(&self, cdp: &Cdp, sid: &str, ps: &PageState, limit: Duration) -> Result<(), String> {
        let (active, patterns, was_enabled) = {
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            let active = !d.fetch_blocks.is_empty() || !d.fetch_mocks.is_empty();
            let patterns = if !active {
                Vec::new()
            } else if d.fetch_mocks.is_empty()
                && d.fetch_blocks.iter().all(|b| b.url_pattern.is_none() && b.resource_type.as_deref().is_some_and(|t| cdp::FETCH_FILTERS.contains(&t)))
            {
                d.fetch_blocks
                    .iter()
                    .filter_map(|b| b.resource_type.as_deref().map(|rt| json!({"urlPattern": "*", "resourceType": rt})))
                    .collect()
            } else {
                vec![json!({"urlPattern": "*"})]
            };
            (active, patterns, d.fetch_enabled)
        };
        if active {
            cdp.call(Some(sid), "Fetch.enable", json!({"patterns": patterns}), limit)?;
            ps.data.lock().unwrap_or_else(|e| e.into_inner()).fetch_enabled = true;
        } else if was_enabled {
            let _ = cdp.call(Some(sid), "Fetch.disable", json!({}), limit);
            ps.data.lock().unwrap_or_else(|e| e.into_inner()).fetch_enabled = false;
        }
        Ok(())
    }

    /// Change the interception rules of a page. A change the browser refuses is taken back, or it would fail
    /// every later one and every new session of the tab.
    fn change_fetch_rules(&self, cdp: &Cdp, sid: &str, ps: &PageState, change: impl FnOnce(&mut cdp::PageData)) -> Result<(), String> {
        let before = {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            let before = (d.fetch_blocks.clone(), d.fetch_mocks.clone());
            change(&mut d);
            before
        };
        self.sync_fetch_interception(cdp, sid, ps, T_CALL).inspect_err(|_| {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            (d.fetch_blocks, d.fetch_mocks) = before;
        })
    }
}

/// Top-level window and screen rectangle (physical px) of the page area of the browser window
/// that shows a tab with this title in front: (top_hwnd, (x, y, width, height)).
#[cfg(windows)]
fn viewport_on_screen(title: &str) -> Option<(isize, (i32, i32, i32, i32))> {
    if title.trim().is_empty() {
        return None;
    }
    let browsers = ["chrome.exe", "msedge.exe"];
    let pids: Vec<u32> = crate::win::running_processes().into_iter().filter(|(_, n)| browsers.contains(&n.as_str())).map(|(p, _)| p).collect();
    pids.into_iter().flat_map(crate::win::windows_of).find_map(|top| {
        let ok = crate::win::class(top) == "Chrome_WidgetWin_1"
            && unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(top) }.as_bool()
            && !crate::win::is_minimized(top)
            && !crate::win::is_cloaked(top)
            && crate::win::title(top).starts_with(title);
        if !ok {
            return None;
        }
        crate::win::children_of(top)
            .into_iter()
            .filter(|c| crate::win::class(*c) == "Chrome_RenderWidgetHostHWND")
            .filter(|c| unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(*c) }.as_bool())
            .find_map(crate::win::client_rect_screen)
            .filter(|r| r.2 > 0 && r.3 > 0)
            .map(|r| (top.0 as isize, r))
    })
}

#[cfg(not(windows))]
fn viewport_on_screen(_title: &str) -> Option<(isize, (i32, i32, i32, i32))> {
    None
}

/// Park every top-level window of the agent browser: off-screen, behind everything, no taskbar button.
#[cfg(windows)]
fn park_browser_windows(pid: u32) {
    for h in crate::win::windows_of(pid) {
        if crate::win::class(h).starts_with("Chrome_WidgetWin") {
            crate::win::park_offscreen(h);
        }
    }
}

#[cfg(not(windows))]
fn park_browser_windows(_pid: u32) {}

fn parse_frame_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("f:")?.split_once(':')
}

impl Drop for WebDriver {
    fn drop(&mut self) {
        self.reaper_stop.store(true, Ordering::Relaxed);
        self.close_opened_targets();
    }
}

impl Driver for WebDriver {
    fn alive(&self, handle: &str) -> bool {
        let cdp = match self.browser.lock().unwrap().as_ref() {
            Some(b) if b.cdp.alive() => b.cdp.clone(),
            _ => return false,
        };
        cdp.call(None, "Target.getTargetInfo", json!({"targetId": handle}), T_CALL).is_ok()
    }

    fn forget(&self, handle: &str) {
        self.release_target(handle, None);
    }

    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        WebDriver::list(self, filter)
    }

    fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
        self.open_url_in_group(url, None)
    }

    fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
        WebDriver::open_url_in_group(self, url, group)
    }

    fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
        WebDriver::assign_tab_group(self, handle, group, move_tab)
    }

    fn close_tab_group(&self, group: &str) {
        WebDriver::close_tab_group(self, group)
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        WebDriver::close(self, handle)
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        WebDriver::snapshot(self, handle, all)
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        WebDriver::text(self, handle)
    }

    fn text_at(&self, handle: &str, at: &Pointer) -> Result<String, String> {
        WebDriver::text_at(self, handle, at)
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        WebDriver::perform(self, handle, action)
    }

    fn take_action_note(&self, handle: &str) -> Option<String> {
        self.action_notes.lock().unwrap_or_else(|e| e.into_inner()).remove(handle)
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        WebDriver::wait(self, handle, cond, timeout)
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        WebDriver::settle(self, handle, timeout)
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        WebDriver::fingerprint(self, handle)
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        WebDriver::capture(self, handle)
    }

    fn capture_region(&self, handle: &str, region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        WebDriver::capture_region(self, handle, region)
    }

    fn capture_crop_encoded(
        &self,
        handle: &str,
        region: Option<crate::vision::Region>,
        max_side: u32,
    ) -> Option<Result<crate::engine::EncodedCrop, String>> {
        Some(WebDriver::capture_crop_encoded(self, handle, region, max_side))
    }

    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        match parse_frame_key(key) {
            Some((fid, ik)) => self.eval_subframe(handle, fid, &format!("__cua.loc({})", js_str(ik)), false, T_CALL).ok()?.as_str().map(str::to_string),
            None => self.eval(handle, &format!("__cua.loc({})", js_str(key)), false, T_CALL).ok()?.as_str().map(str::to_string),
        }
    }

    /// Only visible user-owned tabs on the user's monitor get desktop HUD marks; agent-opened background tabs use the in-page Shadow DOM cursor overlay.
    fn mark(&self, handle: &str, action: &DAction) -> Option<crate::hud::Mark> {
        if !self.is_live() || self.opened.lock().unwrap().contains(handle) {
            return None;
        }
        match action {
            DAction::Click { at, .. }
            | DAction::Hover { at, .. }
            | DAction::MouseDown { at, .. }
            | DAction::MouseUp { at, .. }
            | DAction::Drag { to: at, .. } => {
                let click = matches!(action, DAction::Click { .. } | DAction::MouseDown { .. } | DAction::Drag { .. });
                match at {
                    Pointer::Key(k) => self.live_mark(handle, Some(k), None, click),
                    Pointer::Pixel(x, y) => self.live_mark(handle, None, Some((*x, *y)), click),
                }
            }
            DAction::Type { into: Some(k), .. } | DAction::ScrollTo { key: k } | DAction::Select { key: k, .. } => {
                self.live_mark(handle, Some(k), None, false)
            }
            _ => None,
        }
    }

    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        WebDriver::find(self, handle, locator)
    }

    fn net_list(&self, handle: &str, filter: Option<&str>) -> Result<String, String> {
        let format_entries = |entries: &std::collections::VecDeque<cdp::NetEntry>| -> String {
            let f = filter.map(str::to_lowercase);
            let rows: Vec<&cdp::NetEntry> = entries
                .iter()
                .filter(|e| f.as_ref().is_none_or(|f| e.url.to_lowercase().contains(f) || e.kind.to_lowercase().contains(f)))
                .collect();
            let start = rows.len().saturating_sub(40);
            let mut out = format!("{} requests (showing {}):\n", rows.len(), rows.len() - start);
            for e in &rows[start..] {
                let status = match (&e.failed, e.status) {
                    (Some(f), _) => format!("FAIL {f}"),
                    (None, 0) => "…".to_string(),
                    (None, s) => s.to_string(),
                };
                out.push_str(&format!(
                    "#{} {} {} {} {} {}\n",
                    e.n,
                    e.method,
                    status,
                    e.kind.to_lowercase(),
                    crate::model::clip(&e.url, 140),
                    if e.size > 0 { format!("{}B", e.size) } else { String::new() }
                ));
            }
            out
        };
        // If an MV3 bridge tab was idle-detached, serve its preserved history without re-attaching chrome.debugger.
        if !self.sessions.lock().unwrap_or_else(|e| e.into_inner()).contains_key(handle)
            && let Some(arch) = self.archived.lock().unwrap_or_else(|e| e.into_inner()).get(handle)
        {
            return Ok(format_entries(&arch.net));
        }
        let ps = self.page_state(handle)?;
        let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
        Ok(format_entries(&d.net))
    }

    fn net_body(&self, handle: &str, n: u64) -> Result<(crate::web::cdp::NetEntry, String), String> {
        self.captured_body(handle, n)
    }

    fn net_grep(&self, handle: &str, query: &str, tab: Option<&str>, cfg: &Config) -> Result<String, String> {
        self.grep(handle, query, tab, cfg)
    }

    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<(String, String), String> {
        let hdrs = parse_fetch_headers(headers)?;
        let body_val = if body.is_empty() || method == "GET" || method == "HEAD" { Value::Null } else { Value::from(body) };
        let init = json!({"method": method, "headers": hdrs, "credentials": "include", "redirect": "manual", "body": body_val});
        let expr = format!(
            "(async () => {{ const r = await fetch({}, {}); if (r.type === 'opaqueredirect' || (r.status >= 300 && r.status < 400)) {{ const loc = r.headers.get('location') || ''; return {{err: 'fetch redirected' + (loc ? ' to ' + loc : '') + ' (redirect following is disabled to enforce net_allowlist)'}}; }} if (r.type === 'opaque' || !r.url) {{ return {{err: 'fetch returned an opaque or URL-less response'}}; }} const t = await r.text(); return {{status: r.status, url: r.url, type: r.headers.get('content-type') || '', body: t.slice(0, t.codePointAt(19999) > 0xffff ? 19999 : 20000), len: t.length}}; }})()",
            js_str(url),
            init
        );
        let v = self.eval(handle, &expr, true, Duration::from_secs(60))?;
        format_net_fetch_result(method, &v)
    }

    fn net_block(&self, handle: &str, url: Option<&str>, filter: Option<&str>) -> Result<String, String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        let clear = filter.is_some_and(|f| matches!(f.to_ascii_lowercase().as_str(), "clear" | "off" | "none"))
            || url.is_some_and(|u| matches!(u.to_ascii_lowercase().as_str(), "clear" | "off" | "none"));
        if clear {
            self.change_fetch_rules(&cdp, &sid, &ps, |d| d.fetch_blocks.clear())?;
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(format!(
                "block rules cleared (blocked {} requests so far; {} mock rules active)",
                d.fetch_blocked_count,
                d.fetch_mocks.len()
            ));
        }
        if url.is_none() && filter.is_none() || filter.is_some_and(|f| f.eq_ignore_ascii_case("list")) {
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            if d.fetch_blocks.is_empty() {
                return Ok(format!("0 block rules active (blocked {} requests)", d.fetch_blocked_count));
            }
            let mut out = format!("{} block rules active (blocked {} requests):\n", d.fetch_blocks.len(), d.fetch_blocked_count);
            for (i, b) in d.fetch_blocks.iter().enumerate() {
                out.push_str(&format!(
                    "#{} type={} url={}\n",
                    i + 1,
                    b.resource_type.as_deref().unwrap_or("*"),
                    b.url_pattern.as_deref().unwrap_or("*")
                ));
            }
            return Ok(out);
        }
        let mut rules = Vec::new();
        if let Some(f) = filter {
            for tok in f.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                rules.push(if tok.contains(['*', '/', '.']) {
                    cdp::BlockRule { url_pattern: Some(tok.to_string()), resource_type: None }
                } else {
                    cdp::BlockRule { url_pattern: url.map(str::to_string), resource_type: Some(cdp::resource_type(tok)?.to_string()) }
                });
            }
        } else if let Some(u) = url {
            rules.push(cdp::BlockRule { url_pattern: Some(u.to_string()), resource_type: None });
        }
        let mut added = 0usize;
        self.change_fetch_rules(&cdp, &sid, &ps, |d| {
            for rule in rules {
                if !d.fetch_blocks.contains(&rule) {
                    d.fetch_blocks.push(rule);
                    added += 1;
                }
            }
        })?;
        let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
        Ok(format!(
            "block rules updated (+{added}, {} active; blocked {} requests)",
            d.fetch_blocks.len(),
            d.fetch_blocked_count
        ))
    }

    fn net_mock(&self, handle: &str, spec: &crate::engine::NetMockSpec<'_>) -> Result<String, String> {
        use base64::Engine as _;
        let (url, method, status, headers, body, filter) = (spec.url, spec.method, spec.status, spec.headers, spec.body, spec.filter);
        let (cdp, sid, ps) = self.attach(handle)?;
        let clear = filter.is_some_and(|f| matches!(f.to_ascii_lowercase().as_str(), "clear" | "off" | "none"))
            || url.is_some_and(|u| matches!(u.to_ascii_lowercase().as_str(), "clear" | "off" | "none"));
        if clear {
            self.change_fetch_rules(&cdp, &sid, &ps, |d| d.fetch_mocks.clear())?;
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(format!(
                "mock rules cleared (mocked {} requests so far; {} block rules active)",
                d.fetch_mocked_count,
                d.fetch_blocks.len()
            ));
        }
        if url.is_none() || filter.is_some_and(|f| f.eq_ignore_ascii_case("list")) {
            let d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            if d.fetch_mocks.is_empty() {
                return Ok(format!("0 mock rules active (mocked {} requests)", d.fetch_mocked_count));
            }
            let mut out = format!("{} mock rules active (mocked {} requests):\n", d.fetch_mocks.len(), d.fetch_mocked_count);
            for (i, m) in d.fetch_mocks.iter().enumerate() {
                out.push_str(&format!(
                    "#{} {} {} -> {} ({}B)\n",
                    i + 1,
                    m.method.as_deref().unwrap_or("*"),
                    m.url_pattern,
                    m.status,
                    m.body_len
                ));
            }
            return Ok(out);
        }
        let pattern = url.ok_or("net mock needs url pattern (or filter=\"clear\"/\"list\")")?.to_string();
        let code = status.unwrap_or(200);
        let raw_body = body.unwrap_or("");
        let mut hdr_vec: Vec<(String, String)> = Vec::new();
        if let Some(h) = headers {
            let parsed = parse_fetch_headers(h)?;
            if let Some(obj) = parsed.as_object() {
                for (k, v) in obj {
                    let value = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                    if tungstenite::http::HeaderName::from_bytes(k.as_bytes()).is_err() || value.contains(['\r', '\n', '\0']) {
                        return Err(format!("mock header '{}' is not a valid HTTP header", k.escape_debug()));
                    }
                    hdr_vec.push((k.clone(), value));
                }
            }
        }
        if !hdr_vec.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            let trimmed = raw_body.trim_start();
            let ct = if trimmed.starts_with('{') || trimmed.starts_with('[') {
                "application/json; charset=utf-8"
            } else {
                "text/plain; charset=utf-8"
            };
            hdr_vec.push(("Content-Type".into(), ct.into()));
        }
        let body_b64 = base64::engine::general_purpose::STANDARD.encode(raw_body.as_bytes());
        let rule = cdp::MockRule {
            url_pattern: pattern.clone(),
            method: method.map(str::to_ascii_uppercase),
            status: code,
            headers: hdr_vec,
            body_b64,
            body_len: raw_body.len(),
        };
        let mut total = 0;
        self.change_fetch_rules(&cdp, &sid, &ps, |d| {
            d.fetch_mocks.retain(|m| !(m.url_pattern == rule.url_pattern && m.method == rule.method));
            d.fetch_mocks.push(rule);
            total = d.fetch_mocks.len();
        })?;
        Ok(format!(
            "mock registered: {} {} -> {} ({}B; {} mock rules active)",
            method.unwrap_or("*").to_ascii_uppercase(),
            pattern,
            code,
            raw_body.len(),
            total
        ))
    }

    fn net_cookies(
        &self,
        handle: &str,
        url: Option<&str>,
        filter: Option<&str>,
        headers: Option<&str>,
        body: Option<&str>,
        allow_browser_clear: bool,
    ) -> Result<String, String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        let tab_url = ps.data.lock().unwrap_or_else(|e| e.into_inner()).url.clone();
        let target_url = url.filter(|u| *u != "*").unwrap_or(tab_url.as_str());
        let op = filter.unwrap_or("list").trim().to_ascii_lowercase();
        match op.as_str() {
            "set" => {
                let items: Vec<Value> = if let Some(b) = body {
                    let v: Value = serde_json::from_str(b).map_err(|e| format!("cookies set body must be JSON: {e}"))?;
                    match v {
                        Value::Array(a) => a,
                        Value::Object(_) => vec![v],
                        _ => return Err("cookies set body must be a JSON cookie object or array".into()),
                    }
                } else if let Some(h) = headers {
                    let v: Value = serde_json::from_str(h).map_err(|e| format!("cookies set headers must be JSON object: {e}"))?;
                    let obj = v.as_object().ok_or("cookies set headers must be a JSON object of {name: value}")?;
                    obj.iter()
                        .map(|(k, v)| json!({"name": k, "value": v.as_str().unwrap_or(&v.to_string())}))
                        .collect()
                } else {
                    return Err("cookies set needs body JSON ({name,value,...}) or headers JSON ({name:value})".into());
                };
                let mut set_ok = 0usize;
                for mut item in items {
                    let obj = item.as_object_mut().ok_or("each cookie entry must be a JSON object")?;
                    if !obj.contains_key("name") || !obj.contains_key("value") {
                        return Err("cookie entry needs name and value".into());
                    }
                    if !obj.contains_key("url") && !obj.contains_key("domain") {
                        if target_url.is_empty() {
                            return Err("cookie entry needs url or domain".into());
                        }
                        obj.insert("url".into(), Value::from(target_url));
                    }
                    let r = cdp.call(Some(&sid), "Network.setCookie", item, T_CALL)?;
                    if r["success"].as_bool() == Some(true) {
                        set_ok += 1;
                    }
                }
                Ok(format!("set {set_ok} cookie(s)"))
            }
            "delete" | "del" | "remove" => {
                let mut params = if let Some(b) = body {
                    if b.starts_with('{') {
                        serde_json::from_str::<Value>(b).map_err(|e| format!("cookies delete body JSON: {e}"))?
                    } else {
                        json!({"name": b})
                    }
                } else {
                    return Err("cookies delete needs body (cookie name or JSON {name, url?, domain?, path?})".into());
                };
                let obj = params.as_object_mut().ok_or("cookies delete needs name")?;
                if !obj.contains_key("name") {
                    return Err("cookies delete needs cookie name".into());
                }
                if !obj.contains_key("url") && !obj.contains_key("domain") && !target_url.is_empty() {
                    obj.insert("url".into(), Value::from(target_url));
                }
                cdp.call(Some(&sid), "Network.deleteCookies", params, T_CALL)?;
                Ok("cookie deleted".into())
            }
            "clear" => {
                if url == Some("*") && allow_browser_clear {
                    cdp.call(Some(&sid), "Network.clearBrowserCookies", json!({}), T_CALL)?;
                    return Ok("cleared all browser cookies (agent profile)".into());
                }
                if target_url.is_empty() {
                    return Err("no active URL to clear cookies for".into());
                }
                let res = cdp.call(Some(&sid), "Network.getCookies", json!({"urls": [target_url]}), T_CALL)?;
                let mut count = 0usize;
                for c in res["cookies"].as_array().into_iter().flatten() {
                    if let Some(name) = c["name"].as_str() {
                        let mut del = json!({"name": name, "url": target_url});
                        if let Some(dom) = c["domain"].as_str() {
                            del["domain"] = Value::from(dom);
                        }
                        if let Some(path) = c["path"].as_str() {
                            del["path"] = Value::from(path);
                        }
                        let _ = cdp.call(Some(&sid), "Network.deleteCookies", del, T_CALL);
                        count += 1;
                    }
                }
                Ok(format!("cleared {count} cookie(s) for {}", crate::model::clip(target_url, 100)))
            }
            _ => {
                let query = if op == "list" || op == "*" { None } else { Some(op.as_str()) };
                let params = if url == Some("*") || (filter == Some("*") && url.is_none()) || target_url.is_empty() {
                    json!({})
                } else {
                    json!({"urls": [target_url]})
                };
                let res = cdp.call(Some(&sid), "Network.getCookies", params, T_CALL)?;
                let all: Vec<&Value> = res["cookies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| {
                        query.is_none_or(|q| {
                            let n = c["name"].as_str().unwrap_or("").to_ascii_lowercase();
                            let d = c["domain"].as_str().unwrap_or("").to_ascii_lowercase();
                            n.contains(q) || d.contains(q)
                        })
                    })
                    .collect();
                if all.is_empty() {
                    return Ok("0 cookies".into());
                }
                let cap = 60;
                let mut out = format!("{} cookies{}:\n", all.len(), if all.len() > cap { format!(" (showing first {cap})") } else { String::new() });
                for c in all.iter().take(cap) {
                    let name = c["name"].as_str().unwrap_or("");
                    let val = crate::model::clip(c["value"].as_str().unwrap_or(""), 80);
                    let dom = c["domain"].as_str().unwrap_or("");
                    let path = c["path"].as_str().unwrap_or("/");
                    let mut flags = Vec::new();
                    if c["httpOnly"].as_bool() == Some(true) { flags.push("HttpOnly"); }
                    if c["secure"].as_bool() == Some(true) { flags.push("Secure"); }
                    if let Some(ss) = c["sameSite"].as_str() { flags.push(ss); }
                    let fstr = if flags.is_empty() { String::new() } else { format!(" [{}]", flags.join(",")) };
                    out.push_str(&format!("{name}={val}; domain={dom}; path={path}{fstr}\n"));
                }
                Ok(out)
            }
        }
    }

    fn page_host(&self, handle: &str) -> Option<String> {
        let ps = self.page_state(handle).ok()?;
        let url = ps.data.lock().unwrap().url.clone();
        crate::net::host_of(&url)
    }

    fn page_scope(&self, handle: &str) -> Option<String> {
        if self.kind() == Kind::Tab {
            return self.page_host(handle);
        }
        let ps = self.page_state(handle).ok()?;
        let url = ps.data.lock().unwrap().url.clone();
        crate::net::page_scope(&url)
    }

    fn parse(&self, handle: &str, query: &str) -> Result<crate::engine::ParseView, String> {
        self.parse_frames(handle, query)
    }

    fn parse_scroll(&self, handle: &str, at: Option<&Pointer>, up: bool) -> Result<bool, String> {
        self.scroll_parse_view(handle, at, up)
    }

    fn styles(&self, handle: &str, find: Option<&str>) -> Result<Option<String>, String> {
        let (frame, query) = match find.and_then(|s| s.strip_prefix("key=")).and_then(parse_frame_key) {
            Some((frame, key)) => (Some(frame), json!(format!("key={key}"))),
            None => (None, json!(find)),
        };
        let expr = format!("__cua.styles({query})");
        let v = match frame {
            Some(fid) => self.eval_subframe(handle, fid, &expr, false, T_CALL)?,
            None => self.eval(handle, &expr, false, T_CALL)?,
        };
        Ok(v.as_str().map(str::to_owned))
    }

    fn eval_page(&self, handle: &str, code: &str, host: Option<&str>, timeout: Duration) -> Result<String, String> {
        self.run_page_script(handle, code, host, timeout)
    }

    fn layout(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        let v = self.eval(handle, "__cua.layout()", false, T_CALL)?;
        Ok(Some(crate::model::format_web_layout(id, &v)))
    }

    fn errors_since(&self, handle: &str, since: u64) -> (u64, Vec<String>) {
        if !self.sessions.lock().unwrap_or_else(|e| e.into_inner()).contains_key(handle)
            && let Some(arch) = self.archived.lock().unwrap_or_else(|e| e.into_inner()).get(handle)
        {
            return arch.errors_since(since);
        }
        self.page_state(handle)
            .ok()
            .map(|ps| ps.data.lock().unwrap_or_else(|e| e.into_inner()).errors_since(since))
            .unwrap_or((since, Vec::new()))
    }

    fn console(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        if !self.sessions.lock().unwrap_or_else(|e| e.into_inner()).contains_key(handle)
            && let Some(arch) = self.archived.lock().unwrap_or_else(|e| e.into_inner()).get(handle)
        {
            return Ok(Some(format!("{id} console:\n{}", arch.format_console())));
        }
        let (cdp, sid, ps) = self.attach(handle)?;
        let (need_enable, child_sids) = {
            let mut d = ps.data.lock().unwrap_or_else(|e| e.into_inner());
            let children: Vec<String> = d.subframes.values().filter(|sf| !sf.in_process).map(|sf| sf.session_id.clone()).collect();
            if d.runtime_enabled {
                (false, Vec::new())
            } else {
                d.runtime_enabled = true;
                (true, children)
            }
        };
        if need_enable {
            let _ = cdp.call(Some(&sid), "Runtime.enable", json!({}), Duration::from_secs(2));
            for csid in child_sids {
                let _ = cdp.call(Some(&csid), "Runtime.enable", json!({}), Duration::from_secs(1));
            }
        }
        let text = ps.data.lock().unwrap_or_else(|e| e.into_inner()).format_console();
        Ok(Some(format!("{id} console:\n{text}")))
    }

    fn has_file_chooser(&self, handle: &str) -> bool {
        self.page_state(handle).ok().is_some_and(|ps| ps.data.lock().unwrap().file_chooser.is_some())
    }

    fn input_kind(&self, handle: &str, key: Option<&str>) -> crate::engine::InputKind {
        WebDriver::input_kind(self, handle, key)
    }

    fn is_captcha_target(&self, handle: &str, at: &Pointer) -> bool {
        WebDriver::is_captcha_target(self, handle, at)
    }

    fn settle_captcha(&self, handle: &str, timeout: Duration) {
        WebDriver::settle_captcha(self, handle, timeout)
    }

    fn captcha_challenge_region(&self, handle: &str, had_captcha_action: bool) -> Option<crate::vision::Region> {
        WebDriver::captcha_challenge_region(self, handle, had_captcha_action)
    }

    fn shutdown(&self) {
        self.close_opened_targets();
        self.reaper_stop.store(true, Ordering::Relaxed);
        if self.mode == WebMode::Agent {
            // Drop owned agent Chrome (+ private Xvfb on Linux) explicitly before `std::process::exit(0)`.
            let _ = self.browser.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    fn export_session(&self, handle: &str) -> Result<SessionSnapshot, String> {
        let (cdp, sid, _) = self.attach(handle)?;
        let storage = self.eval(handle, "__cua.exportStorage()", false, T_CALL)?;
        let url = storage["url"].as_str().ok_or("tab has no url")?.to_string();
        let cookies_val = cdp.call(Some(&sid), "Network.getCookies", json!({"urls": [&url]}), T_CALL)?;
        let mut combined = storage;
        if let Some(m) = combined.as_object_mut() {
            m.insert("cookies".into(), cookies_val["cookies"].clone());
        }
        bridge::parse_session_snapshot(&combined)
    }

    fn render_session(&self, permit: crate::engine::MirrorPermit<'_>, session: &SessionSnapshot) -> Result<Frame, String> {
        if self.is_live() {
            return Err("render_session runs only on the hidden agent browser".into());
        }
        let target_host = crate::net::host_of(&session.url).ok_or("session url has no valid host")?;
        if !permit.allows(&session.url, &session.origin) {
            return Err(format!("session mirror permission does not cover {target_host}"));
        }
        let cdp = self.cdp()?;
        // Ephemeral incognito BrowserContext: synced user cookies/storage never touch the
        // persistent agent profile on disk, never collide across concurrent renders, and are
        // disposed immediately after capture.
        let ctx_res = cdp.call(None, "Target.createBrowserContext", json!({"disposeOnDetach": true}), T_CALL)?;
        let ctx_id = ctx_res["browserContextId"].as_str().ok_or("createBrowserContext: no id")?.to_string();

        struct EphemeralGuard<'a> {
            driver: &'a WebDriver,
            cdp: Arc<Cdp>,
            ctx_id: String,
            tid: Option<String>,
        }
        impl Drop for EphemeralGuard<'_> {
            fn drop(&mut self) {
                if let Some(tid) = self.tid.take() {
                    self.driver.mirrors.lock().unwrap().remove(&tid);
                    let _ = self.cdp.call(None, "Target.closeTarget", json!({"targetId": tid}), Duration::from_secs(5));
                    self.driver.release_target(&tid, Some(&self.cdp));
                }
                let _ = self.cdp.call(None, "Target.disposeBrowserContext", json!({"browserContextId": self.ctx_id}), Duration::from_secs(5));
            }
        }
        let mut guard = EphemeralGuard { driver: self, cdp: cdp.clone(), ctx_id: ctx_id.clone(), tid: None };

        let side = |n: u32, default: u32| if n == 0 { default } else { n.clamp(200, 4096) };
        let (vw, vh) = (side(session.vw, 1280), side(session.vh, 800));
        let dpr = if session.dpr.is_finite() && session.dpr >= 0.5 && session.dpr <= 4.0 { session.dpr } else { 1.0 };

        let mut p = json!({
            "url": "about:blank",
            "browserContextId": ctx_id,
            "newWindow": true,
            "background": true,
        });
        if let Some((_, ChromeMode::Parked)) = self.chrome_pid() {
            p["left"] = Value::from(crate::win::PARK_X);
            p["top"] = Value::from(crate::win::PARK_Y);
            p["width"] = Value::from(vw);
            p["height"] = Value::from(vh);
        }
        let r = cdp.call(None, "Target.createTarget", p, T_CALL)?;
        let tid = r["targetId"].as_str().ok_or("createTarget mirror: no id")?.to_string();
        self.mirrors.lock().unwrap().insert(tid.clone());
        guard.tid = Some(tid.clone());
        if let Some((pid, ChromeMode::Parked)) = self.chrome_pid() {
            park_browser_windows(pid);
        }

        let (cdp, sid, _) = self.attach(&tid)?;
        cdp.call(
            Some(&sid),
            "Emulation.setDeviceMetricsOverride",
            json!({"width": vw, "height": vh, "deviceScaleFactor": dpr, "mobile": false}),
            T_CALL,
        )?;
        if !session.ua.is_empty() {
            let _ = cdp.call(Some(&sid), "Emulation.setUserAgentOverride", json!({"userAgent": session.ua}), T_CALL);
        }
        for c in &session.cookies {
            let mut param = json!({
                "name": c.name,
                "value": c.value,
                "url": session.url,
                "path": c.path,
                "secure": c.secure,
                "httpOnly": c.http_only,
            });
            // Keep host-only cookies host-only, and never widen a parent-domain SSO cookie beyond
            // `session_sync_allowlist`: if the parent domain is not itself allowlisted, pin the
            // cookie host-only to `target_host` inside this ephemeral context.
            let dom_clean = c.domain.trim_start_matches('.');
            let domain_allowed = !dom_clean.is_empty() && self.cfg.session_sync_allowed(dom_clean);
            let send_domain = !c.domain.is_empty()
                && domain_allowed
                && (c.domain.starts_with('.') || target_host != c.domain);
            if send_domain {
                param["domain"] = Value::from(c.domain.clone());
            }
            if let Some(exp) = c.expires {
                param["expires"] = Value::from(exp);
            }
            let same_site = match c.same_site.to_ascii_lowercase().as_str() {
                "strict" => Some("Strict"),
                "lax" => Some("Lax"),
                "no_restriction" | "none" => Some("None"),
                _ => None,
            };
            if let Some(ss) = same_site {
                param["sameSite"] = Value::from(ss);
            }
            let _ = cdp.call(Some(&sid), "Network.setCookie", param, T_CALL);
        }
        if !session.origin.is_empty() {
            let script = format!(
                "(() => {{ if (location.origin !== {}) return; try {{ localStorage.clear(); sessionStorage.clear(); for (const [k,v] of {}) localStorage.setItem(k,v); for (const [k,v] of {}) sessionStorage.setItem(k,v); }} catch(e) {{}} }})()",
                js_str(&session.origin),
                serde_json::to_string(&session.local).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&session.session).unwrap_or_else(|_| "[]".into()),
            );
            let _ = cdp.call(Some(&sid), "Page.addScriptToEvaluateOnNewDocument", json!({"source": script}), T_CALL);
        }
        self.navigate(&tid, &session.url)?;
        self.settle(&tid, Duration::from_millis(1200));
        if session.sx != 0.0 || session.sy != 0.0 {
            let scroll = format!(
                "(() => {{ window.scrollTo({{left: {0}, top: {1}, behavior: 'instant'}}); return Math.abs(scrollX - {0}) < 2 && Math.abs(scrollY - {1}) < 2; }})()",
                session.sx, session.sy
            );
            // A page that loads as it scrolls is too short for the first jump.
            for _ in 0..3 {
                let there = self.eval(&tid, &scroll, false, Duration::from_secs(3))?.as_bool() == Some(true);
                self.settle(&tid, Duration::from_millis(400));
                if there { break; }
            }
        }
        if self.page_host(&tid).as_deref() != Some(&target_host) {
            return Err("refused to capture a mirror redirected to another host".into());
        }
        self.capture(&tid)
    }

    fn drop_mirror(&self, _source_id: &str) {}

    fn clipboard_get(&self) -> Result<String, String> {
        Err("clipboard_get requires a tab handle; handled via page selection".into())
    }

    fn selection_text(&self, handle: &str) -> Result<String, String> {
        Ok(self
            .eval(handle, "String(window.getSelection ? window.getSelection() : '')", false, Duration::from_secs(3))?
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    fn resize(&self, handle: &str, spec: &crate::engine::ResizeSpec) -> Result<(), String> {
        WebDriver::resize(self, handle, spec)
    }

    fn downloads_list(&self, _handle: &str) -> Result<String, String> {
        let cdp = self.cdp()?;
        Ok(cdp.format_downloads())
    }

    fn downloads_since(&self, _handle: &str, since: u64) -> (u64, Vec<String>) {
        self.browser
            .lock()
            .unwrap()
            .as_ref()
            .map(|b| b.cdp.downloads_since(since))
            .unwrap_or((since, Vec::new()))
    }
}

/// Dynamic user-browser driver: prefers the MV3 CDP bridge (`chrome.debugger` over Native
/// Messaging: zero Allow dialogs, zero open ports, inactive same-window background tabs with live
/// cookies/IndexedDB/extensions), falling back to `DevToolsActivePort` CDP when the extension is absent.
struct UserCdpState {
    driver: Option<Arc<WebDriver>>,
    connecting: bool,
    last_failed: Option<(Instant, String)>,
}

struct UserBrowserDriver {
    cfg: Config,
    bridge_cdp: Mutex<HashMap<u32, Arc<WebDriver>>>,
    state: Mutex<UserCdpState>,
    cv: Condvar,
}

impl UserBrowserDriver {
    fn new(cfg: Config) -> Self {
        Self {
            cfg,
            bridge_cdp: Mutex::default(),
            state: Mutex::new(UserCdpState { driver: None, connecting: false, last_failed: None }),
            cv: Condvar::new(),
        }
    }

    fn link_driver(&self, link: Arc<bridge::BridgeLink>) -> Result<Arc<dyn Driver>, String> {
        if self.cfg.user_chrome_dir.is_some() || !link.alive() {
            return Err("profile disconnected".into());
        }
        if !link.supports_cdp() {
            return Ok(Arc::new(bridge::BridgeDriver::with_link(link)));
        }
        let mut drivers = self.bridge_cdp.lock().unwrap();
        drivers.retain(|id, _| bridge::is_known(*id));
        let id = link.link_id();
        let d = drivers.entry(id).or_insert_with(|| WebDriver::with(self.cfg.clone(), WebMode::LiveBridge(id))).clone();
        drop(drivers);
        d.cdp()?;
        Ok(d)
    }

    fn existing_cdp(&self) -> Option<Arc<WebDriver>> {
        let mut g = self.state.lock().unwrap();
        if let Some(d) = g.driver.as_ref() {
            if d.is_connected() {
                return Some(d.clone());
            }
            g.driver = None;
        }
        None
    }

    fn connect_cdp(&self) -> Result<Arc<WebDriver>, String> {
        let mut g = self.state.lock().unwrap();
        loop {
            if let Some(d) = g.driver.as_ref() {
                if d.is_connected() {
                    return Ok(d.clone());
                }
                g.driver = None;
            }
            if let Some((at, msg)) = &g.last_failed
                && at.elapsed() < USER_CDP_COOLDOWN
            {
                return Err(msg.clone());
            }
            if !g.connecting {
                g.connecting = true;
                break;
            }
            g = self.cv.wait(g).unwrap();
        }
        drop(g);
        // Perform the blocking CDP handshake outside the lock so MV3-bridge and liveness calls
        // never stall behind a 60s Allow dialog.
        let res = WebDriver::user(self.cfg.clone()).map_err(|e| {
            format!("{e}. For zero Allow dialogs forever, install the MV3 bridge: `cua-mcp extension install`")
        });
        let mut g = self.state.lock().unwrap();
        g.connecting = false;
        match res {
            Ok(d) => {
                g.driver = Some(d.clone());
                g.last_failed = None;
                self.cv.notify_all();
                Ok(d)
            }
            Err(msg) => {
                g.last_failed = Some((Instant::now(), msg.clone()));
                self.cv.notify_all();
                Err(msg)
            }
        }
    }

    fn preferred(&self, wake: bool) -> Result<Arc<dyn Driver>, String> {
        let allow_bridge = self.cfg.user_chrome_dir.is_none();
        let installed = allow_bridge && crate::config::data_dir_path().join("native-host.json").exists();
        if allow_bridge && let Some(l) = bridge::current().or_else(reconnected_link) { return self.link_driver(l); }
        if let Some(d) = self.existing_cdp() { return Ok(d); }
        #[cfg(windows)]
        if !chrome::user_browser_running(&self.cfg) {
            if !wake { return Err("your Chrome browser is not running".into()); }
            chrome::wake(&self.cfg, installed)?;
            crate::workers::without_slot(|| bridge::wait_connected(Duration::from_secs(6)));
            return self.link_driver(bridge::current().ok_or("Chrome started but the MV3 bridge did not connect within 6s")?);
        }
        #[cfg(not(windows))]
        let _ = wake;
        let err = if chrome::user_endpoint(&self.cfg).is_ok() {
            match self.connect_cdp() {
                Ok(d) => return Ok(d),
                Err(e) => e,
            }
        } else {
            format!("your browser is not connected: install the MV3 bridge or {}", chrome::USER_HOWTO)
        };
        if installed && crate::workers::without_slot(|| bridge::wait_connected(Duration::from_millis(2500)))
            && let Some(link) = bridge::current()
        {
            return self.link_driver(link);
        }
        Err(err)
    }

    fn for_handle(&self, handle: &str) -> Result<Arc<dyn Driver>, String> {
        if let Some(id) = bridge_profile(handle) {
            return self.link_driver(profile_link(id)?);
        }
        if !handle.is_empty() && handle.bytes().all(|b| b.is_ascii_digit()) {
            return self.link_driver(bridge::current().ok_or("bridge disconnected")?);
        }
        Ok(self.connect_cdp()?)
    }
}

fn profile_link(id: u32) -> Result<Arc<bridge::BridgeLink>, String> {
    // Keeps its worker slot: the caller holds the target's lock, and whoever took the slot could wait for it.
    bridge::await_link(id)
        .ok_or_else(|| format!("profile disconnected: the cua-mcp extension of p{id} is not connected; retry in a few seconds"))
}

/// Any profile that comes back right after its worker restarted, so a call in between does not
/// fall through to the DevTools port and its Allow dialog.
fn reconnected_link() -> Option<Arc<bridge::BridgeLink>> {
    let left = bridge::reconnect_grace()?;
    bridge::wait_connected(left).then(bridge::current)?
}

pub(crate) fn bridge_profile(handle: &str) -> Option<u32> {
    handle.strip_prefix('b')?.split_once(':')?.0.parse().ok()
}

fn tab_handle(handle: &str) -> &str {
    if bridge_profile(handle).is_some() { handle.split_once(':').unwrap().1 } else { handle }
}

fn scoped(mut tab: TargetInfo, link: &bridge::BridgeLink, label: bool) -> TargetInfo {
    tab.handle = format!("b{}:{}", link.link_id(), tab.handle);
    if label {
        tab.title = match link.profile() {
            Some((dir, _)) => format!("[p{} {dir}] {}", link.link_id(), tab.title),
            None => format!("[p{}] {}", link.link_id(), tab.title),
        };
    }
    tab
}

impl Driver for UserBrowserDriver {
    fn prepare_user(&self) -> Result<(), String> {
        self.preferred(true).map(drop)
    }
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        if self.cfg.user_chrome_dir.is_some() {
            return self.preferred(false)?.list(filter);
        }
        let mut links = bridge::links();
        if links.is_empty() {
            let driver = self.preferred(false)?;
            // It may have waited for the bridge, whose tabs are told apart by profile.
            links = bridge::links();
            if links.is_empty() { return driver.list(filter); }
        }
        let mut tabs = Vec::new();
        for link in &links {
            let driver = self.link_driver(link.clone())?;
            tabs.extend(driver.list(filter)?.into_iter().map(|tab| scoped(tab, link, links.len() > 1)));
        }
        Ok(tabs)
    }
    fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
        self.open_url_profile(url, None, None)
    }
    fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
        self.open_url_profile(url, group, None)
    }
    fn open_url_profile(&self, url: &str, group: Option<&str>, profile: Option<u32>) -> Result<TargetInfo, String> {
        if self.cfg.user_chrome_dir.is_none() {
            if profile.is_none() && !bridge::connected() { self.prepare_user()?; }
            let link = profile.or_else(bridge::default_id).map(profile_link).transpose().map_err(|e| format!("{e}, or select another profile"))?;
            if let Some(link) = link {
                let info = self.link_driver(link.clone())?.open_url_in_group(url, group)?;
                return Ok(scoped(info, &link, false));
            }
        }
        self.connect_cdp()?.open_url_in_group(url, group)
    }
    fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
        if let Ok(d) = self.for_handle(handle) {
            d.assign_tab_group(tab_handle(handle), group, move_tab);
        }
    }
    fn close_tab_group(&self, group: &str) {
        let drivers: Vec<_> = self.bridge_cdp.lock().unwrap().values().cloned().collect();
        let mut covered = HashSet::new();
        for d in drivers {
            // A driver whose link was replaced closes nothing until its next use.
            if let WebMode::LiveBridge(id) = d.mode && d.is_connected() {
                covered.insert(id);
                d.close_tab_group(group);
            }
        }
        for link in bridge::links() {
            if !covered.contains(&link.link_id()) {
                let _ = link.call("close_group", json!({"group": group}), Duration::from_secs(3));
            }
        }
    }
    fn close(&self, handle: &str) -> Result<(), String> {
        self.for_handle(handle)?.close(tab_handle(handle))
    }
    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        self.for_handle(handle)?.snapshot(tab_handle(handle), all)
    }
    fn text(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.text(tab_handle(handle))
    }
    fn text_at(&self, handle: &str, at: &Pointer) -> Result<String, String> {
        self.for_handle(handle)?.text_at(tab_handle(handle), at)
    }
    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        self.for_handle(handle)?.perform(tab_handle(handle), action)
    }
    fn take_action_note(&self, handle: &str) -> Option<String> {
        self.for_handle(handle).ok()?.take_action_note(tab_handle(handle))
    }
    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        self.for_handle(handle)?.wait(tab_handle(handle), cond, timeout)
    }
    fn settle(&self, handle: &str, timeout: Duration) {
        if let Ok(d) = self.for_handle(handle) {
            d.settle(tab_handle(handle), timeout);
        }
    }
    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.fingerprint(tab_handle(handle))
    }
    fn capture(&self, handle: &str) -> Result<Frame, String> {
        self.for_handle(handle)?.capture(tab_handle(handle))
    }
    fn capture_region(&self, handle: &str, region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        self.for_handle(handle)?.capture_region(tab_handle(handle), region)
    }
    fn capture_crop_encoded(
        &self,
        handle: &str,
        region: Option<crate::vision::Region>,
        max_side: u32,
    ) -> Option<Result<crate::engine::EncodedCrop, String>> {
        self.for_handle(handle).ok()?.capture_crop_encoded(tab_handle(handle), region, max_side)
    }
    fn net_list(&self, handle: &str, filter: Option<&str>) -> Result<String, String> {
        self.for_handle(handle)?.net_list(tab_handle(handle), filter)
    }
    fn net_body(&self, handle: &str, n: u64) -> Result<(crate::web::cdp::NetEntry, String), String> {
        self.for_handle(handle)?.net_body(tab_handle(handle), n)
    }
    fn net_grep(&self, handle: &str, query: &str, tab: Option<&str>, cfg: &Config) -> Result<String, String> {
        self.for_handle(handle)?.net_grep(tab_handle(handle), query, tab, cfg)
    }
    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<(String, String), String> {
        self.for_handle(handle)?.net_fetch(tab_handle(handle), url, method, headers, body)
    }
    fn net_block(&self, handle: &str, url: Option<&str>, filter: Option<&str>) -> Result<String, String> {
        self.for_handle(handle)?.net_block(tab_handle(handle), url, filter)
    }
    fn net_mock(&self, handle: &str, spec: &crate::engine::NetMockSpec<'_>) -> Result<String, String> {
        self.for_handle(handle)?.net_mock(tab_handle(handle), spec)
    }
    fn net_cookies(
        &self,
        handle: &str,
        url: Option<&str>,
        filter: Option<&str>,
        headers: Option<&str>,
        body: Option<&str>,
        allow_browser_clear: bool,
    ) -> Result<String, String> {
        self.for_handle(handle)?.net_cookies(tab_handle(handle), url, filter, headers, body, allow_browser_clear)
    }
    fn page_host(&self, handle: &str) -> Option<String> {
        self.for_handle(handle).ok()?.page_host(tab_handle(handle))
    }
    fn page_scope(&self, handle: &str) -> Option<String> {
        self.for_handle(handle).ok()?.page_scope(tab_handle(handle))
    }
    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        self.for_handle(handle).ok()?.locator(tab_handle(handle), key)
    }
    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        self.for_handle(handle)?.find(tab_handle(handle), locator)
    }
    fn mark(&self, handle: &str, action: &DAction) -> Option<crate::hud::Mark> {
        self.for_handle(handle).ok()?.mark(tab_handle(handle), action)
    }
    fn alive(&self, handle: &str) -> bool {
        if let Some(id) = bridge_profile(handle) {
            // Without its worker the profile cannot tell; the tab is presumed open for a while.
            let ask = |l| self.link_driver(l).is_ok_and(|d| d.alive(tab_handle(handle)));
            let Some(link) = bridge::link_by_id(id) else { return bridge::reconnecting(id) };
            return ask(link.clone()) || bridge::reconnecting(id)
                || (!link.alive() && bridge::link_by_id(id).is_some_and(ask));
        }
        if handle.bytes().all(|b| b.is_ascii_digit()) {
            return self.for_handle(handle).is_ok_and(|d| d.alive(handle));
        }
        self.existing_cdp().is_some_and(|d| d.alive(tab_handle(handle)))
    }
    fn forget(&self, handle: &str) {
        if let Some(id) = bridge_profile(handle) {
            let driver = self.bridge_cdp.lock().unwrap().get(&id).cloned();
            if let Some(d) = driver { d.forget(tab_handle(handle)); }
        } else if let Some(d) = self.existing_cdp() {
            d.forget(tab_handle(handle));
        }
    }
    fn layout(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        self.for_handle(handle)?.layout(tab_handle(handle), id)
    }
    fn parse(&self, handle: &str, query: &str) -> Result<crate::engine::ParseView, String> {
        self.for_handle(handle)?.parse(tab_handle(handle), query)
    }
    fn parse_scroll(&self, handle: &str, at: Option<&Pointer>, up: bool) -> Result<bool, String> {
        self.for_handle(handle)?.parse_scroll(tab_handle(handle), at, up)
    }
    fn styles(&self, handle: &str, find: Option<&str>) -> Result<Option<String>, String> {
        self.for_handle(handle)?.styles(tab_handle(handle), find)
    }
    fn eval_page(&self, handle: &str, code: &str, host: Option<&str>, timeout: Duration) -> Result<String, String> {
        self.for_handle(handle)?.eval_page(tab_handle(handle), code, host, timeout)
    }
    fn errors_since(&self, handle: &str, since: u64) -> (u64, Vec<String>) {
        self.for_handle(handle).map(|d| d.errors_since(tab_handle(handle), since)).unwrap_or((since, Vec::new()))
    }
    fn console(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        self.for_handle(handle)?.console(tab_handle(handle), id)
    }
    fn input_kind(&self, handle: &str, key: Option<&str>) -> crate::engine::InputKind {
        self.for_handle(handle).map_or(crate::engine::InputKind::Normal, |d| d.input_kind(tab_handle(handle), key))
    }
    fn is_captcha_target(&self, handle: &str, at: &Pointer) -> bool {
        self.for_handle(handle).is_ok_and(|d| d.is_captcha_target(tab_handle(handle), at))
    }
    fn settle_captcha(&self, handle: &str, timeout: Duration) {
        if let Ok(d) = self.for_handle(handle) {
            d.settle_captcha(tab_handle(handle), timeout);
        }
    }
    fn captcha_challenge_region(&self, handle: &str, had_captcha_action: bool) -> Option<crate::vision::Region> {
        self.for_handle(handle).ok()?.captcha_challenge_region(tab_handle(handle), had_captcha_action)
    }
    fn has_file_chooser(&self, handle: &str) -> bool {
        self.for_handle(handle).is_ok_and(|d| d.has_file_chooser(tab_handle(handle)))
    }
    fn has_live_user_cdp(&self) -> bool {
        self.existing_cdp().is_some()
    }
    fn shutdown(&self) {
        let drivers: Vec<_> = self.bridge_cdp.lock().unwrap().values().cloned().collect();
        let mut covered = HashSet::new();
        for d in drivers {
            if let WebMode::LiveBridge(id) = d.mode && d.is_connected() {
                covered.insert(id);
            }
            d.shutdown();
        }
        for link in bridge::links() {
            if !covered.contains(&link.link_id()) {
                let _ = link.call("cleanup_agent_tabs", json!({}), Duration::from_secs(2));
            }
        }
        let driver = self.state.lock().unwrap().driver.clone();
        if let Some(d) = driver {
            d.shutdown();
        }
    }
    fn export_session(&self, handle: &str) -> Result<SessionSnapshot, String> {
        self.for_handle(handle)?.export_session(tab_handle(handle))
    }
    fn selection_text(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.selection_text(tab_handle(handle))
    }
    fn resize(&self, handle: &str, spec: &crate::engine::ResizeSpec) -> Result<(), String> {
        self.for_handle(handle)?.resize(tab_handle(handle), spec)
    }
    fn downloads_list(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.downloads_list(tab_handle(handle))
    }
    fn downloads_since(&self, handle: &str, since: u64) -> (u64, Vec<String>) {
        self.for_handle(handle).map(|d| d.downloads_since(tab_handle(handle), since)).unwrap_or_default()
    }
}

/// A driver whose browser is a loopback CDP peer. `reply` sees each request and may push events ahead of its answer;
/// None leaves the request without one. The peer ends with the driver.
#[cfg(test)]
fn peer_driver(
    mode: WebMode,
    mut reply: impl FnMut(&Value, &mut Vec<Value>) -> Option<Result<Value, &'static str>> + Send + 'static,
) -> Arc<WebDriver> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        while let Ok(msg) = ws.read() {
            let Ok(req) = serde_json::from_str::<Value>(msg.to_text().unwrap_or("")) else { continue };
            let mut events = Vec::new();
            let answer = match reply(&req, &mut events) {
                Some(Ok(result)) => Some(json!({"id": req["id"], "result": result})),
                Some(Err(e)) => Some(json!({"id": req["id"], "error": {"message": e}})),
                None => None,
            };
            for m in events.into_iter().chain(answer) {
                if ws.send(tungstenite::Message::text(m.to_string())).is_err() { return; }
            }
        }
    });
    let d = WebDriver::with(Config::default(), mode);
    let cdp = Cdp::connect(port, "/test", Duration::from_secs(5)).unwrap();
    *d.browser.lock().unwrap() = Some(Browser { chrome: None, cdp, keepalive: None });
    d
}

#[cfg(test)]
mod tests {
    use super::captcha::is_captcha_hint;
    use super::nav::{normalize_url, quiet_settled, validate_nav_url};
    use super::observe::collect_closed_shadow_roots;
    use super::*;

    #[test]
    fn a_screenshot_pixel_maps_to_css_with_the_dpr_the_page_reports_now() {
        let at_100 = View::from_page(&json!({"dpr": 1.0, "vw": 1280, "vh": 800})).unwrap();
        let zoomed = View::from_page(&json!({"dpr": 1.5, "vw": 853.5, "vh": 533.5})).unwrap();
        assert_eq!(at_100.css(300.0, 150.0), (300.0, 150.0));
        assert_eq!(zoomed.css(300.0, 150.0), (200.0, 100.0));
        assert_eq!(View::from_page(&json!({"dpr": 0, "vw": 1, "vh": 1})), None, "a dpr of 0 would send clicks to infinity");
        assert_eq!(View::from_page(&json!({"vw": 1, "vh": 1})), None);
    }

    #[test]
    fn urls_get_a_scheme() {
        assert_eq!(normalize_url("example.com/x"), "https://example.com/x");
        assert_eq!(normalize_url("http://localhost:3000"), "http://localhost:3000");
        assert_eq!(normalize_url("about:blank"), "about:blank");
        assert_eq!(normalize_url("ABOUT:blank"), "ABOUT:blank");
        assert_eq!(normalize_url("DATA:text/plain,ok"), "DATA:text/plain,ok");
        assert_eq!(normalize_url("FILE:///C:/a"), "FILE:///C:/a");
        assert_eq!(validate_nav_url("back").unwrap(), "https://back");
        assert_eq!(validate_nav_url("reload").unwrap(), "https://reload");
        assert!(validate_nav_url("https://example.com").is_ok());
        assert!(validate_nav_url("http://127.0.0.1:8080/test").is_ok());
        assert!(validate_nav_url("about:blank").is_ok());
        assert!(validate_nav_url("ABOUT:BLANK").is_ok());
        assert!(validate_nav_url("file:///C:/Users/me/.ssh/id_rsa").is_err());
        assert!(validate_nav_url("FILE:///C:/Users/me/.ssh/id_rsa").is_err());
        assert!(validate_nav_url("javascript:alert(1)").is_err());
        assert!(validate_nav_url("chrome://settings").is_err());
        assert!(validate_nav_url("https://example.com/\r\nx").is_err());
        assert!(validate_nav_url("java\tscript:alert(1)").is_err());
        assert!(validate_nav_url("").is_err());
    }

    #[test]
    fn evaluated_objects_keep_their_storage_and_undefined_remains_null() {
        let reply = json!({"result": {"value": {"els": [["k", "btn", "Купить"]]}}});
        let rows = reply["result"]["value"]["els"].as_array().unwrap().as_ptr();
        let value = eval_value(reply);
        assert_eq!(rows, value["els"].as_array().unwrap().as_ptr());
        assert_eq!(eval_value(json!({"result": {"value": false}})), json!(false));
        for reply in [json!({"result": {"type": "undefined"}}), json!({"result": []}), json!(null)] {
            assert_eq!(eval_value(reply), Value::Null);
        }
    }

    #[test]
    fn navigation_during_agent_install_discards_the_old_context() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done, hold) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            for (frame, ctx) in [("old", 1), ("new", 2)] {
                let read = |msg: tungstenite::Message| serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap();
                let create = read(ws.read().unwrap());
                assert_eq!(create["params"]["frameId"], frame);
                let world = json!({"id": create["id"], "result": {"executionContextId": ctx}});
                ws.send(tungstenite::Message::text(world.to_string())).unwrap();
                let install = read(ws.read().unwrap());
                assert_eq!(install["params"]["contextId"], ctx);
                if ctx == 1 {
                    let event = json!({"sessionId": "s", "method": "Page.frameNavigated", "params": {"frame": {"id": "new"}}});
                    ws.send(tungstenite::Message::text(event.to_string())).unwrap();
                }
                let reply = json!({"id": install["id"], "result": {}});
                ws.send(tungstenite::Message::text(reply.to_string())).unwrap();
            }
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        let cdp = d.cdp().unwrap();
        let ps = cdp.add_page("s", "7");
        ps.data.lock().unwrap().main_frame = "old".into();
        assert_eq!(d.context(&cdp, "s", &ps, T_SETUP).unwrap(), 2);
        assert_eq!(ps.data.lock().unwrap().context, Some(2));
        done.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn iframe_reload_during_agent_install_discards_the_old_world() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done, hold) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut world = 0;
            loop {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let frame = json!({"id": "child", "parentId": "main", "url": "https://b.test/"});
                let result = match req["method"].as_str().unwrap() {
                    "Page.getFrameTree" => json!({"frameTree": {
                        "frame": {"url": "https://a.test/"}, "childFrames": [{"frame": frame}]
                    }}),
                    "Page.createIsolatedWorld" => {
                        world += 1;
                        json!({"executionContextId": world})
                    }
                    "Runtime.evaluate" => {
                        if world == 1 {
                            let event = json!({"sessionId": "s", "method": "Page.frameNavigated", "params": {"frame": frame}});
                            ws.send(tungstenite::Message::text(event.to_string())).unwrap();
                        }
                        json!({})
                    }
                    other => panic!("unexpected {other}"),
                };
                let reply = json!({"id": req["id"], "result": result});
                ws.send(tungstenite::Message::text(reply.to_string())).unwrap();
                if world == 2 && req["method"] == "Runtime.evaluate" { break; }
            }
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        let cdp = d.cdp().unwrap();
        let ps = cdp.add_page("s", "7");
        d.sync_inproc_subframes(&cdp, "s", &ps);
        assert_eq!(d.subframe_context(&cdp, &ps, "child").unwrap(), ("s".into(), 2));
        assert_eq!(ps.data.lock().unwrap().subframes["child"].context, Some(2));
        done.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn detach_during_frame_sync_cannot_restore_an_obsolete_iframe() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            for attempt in 0..2 {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(req["method"], "Page.getFrameTree");
                let mut tree = json!({"frame": {"url": "https://a.test/"}});
                if attempt == 0 {
                    tree["childFrames"] = json!([{"frame": {"id": "gone", "url": "https://b.test/"}}]);
                    let event = json!({"sessionId": "s", "method": "Page.frameDetached", "params": {"frameId": "gone"}});
                    ws.send(tungstenite::Message::text(event.to_string())).unwrap();
                }
                let reply = json!({"id": req["id"], "result": {"frameTree": tree}});
                ws.send(tungstenite::Message::text(reply.to_string())).unwrap();
            }
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        let cdp = d.cdp().unwrap();
        let ps = cdp.add_page("s", "7");
        d.sync_inproc_subframes(&cdp, "s", &ps);
        assert!(ps.data.lock().unwrap().frames_dirty);
        assert!(!ps.data.lock().unwrap().subframes.contains_key("gone"));
        d.sync_inproc_subframes(&cdp, "s", &ps);
        assert!(!ps.data.lock().unwrap().frames_dirty);
        peer.join().unwrap();
    }

    #[test]
    fn failed_page_setup_detaches_and_preserves_history_for_retry() {
        for failure in ["Page.enable", "Page.getFrameTree"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let peer = std::thread::spawn(move || {
                let stream = listener.accept().unwrap().0;
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut ws = tungstenite::accept(stream).unwrap();
                loop {
                    let msg = ws.read().unwrap();
                    let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    let method = req["method"].as_str().unwrap();
                    let mut reply = json!({"id": req["id"]});
                    match method {
                        "Target.attachToTarget" => reply["result"] = json!({"sessionId": "s"}),
                        "Target.detachFromTarget" => {
                            assert_eq!(req["params"]["sessionId"], "s");
                            return;
                        }
                        m if m == failure => reply["error"] = json!({"message": "setup failed"}),
                        _ => reply["result"] = json!({}),
                    }
                    ws.send(tungstenite::Message::text(reply.to_string())).unwrap();
                }
            });
            let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
            let cdp = d.cdp().unwrap();
            d.archived.lock().unwrap().insert("7".into(), cdp::ArchivedPage { net_seq: 42, ..Default::default() });
            assert!(d.attach("7").err().unwrap().contains("setup failed"));
            assert!(cdp.page("s").is_none());
            assert!(!d.last_use.lock().unwrap().contains_key("7"));
            assert_eq!(d.archived.lock().unwrap()["7"].net_seq, 42);
            peer.join().unwrap();
        }
    }

    #[test]
    fn a_navigation_during_attach_is_not_undone_by_the_older_frame_tree() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            loop {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let last = req["method"] == "Page.getFrameTree";
                let result = match req["method"].as_str().unwrap() {
                    "Target.attachToTarget" => json!({"sessionId": "s"}),
                    "Page.getFrameTree" => {
                        let event = json!({"sessionId": "s", "method": "Page.frameNavigated", "params": {"frame": {"id": "new", "url": "data:text/html,x"}}});
                        ws.send(tungstenite::Message::text(event.to_string())).unwrap();
                        json!({"frameTree": {"frame": {"id": "old", "url": "about:blank"}}})
                    }
                    _ => json!({}),
                };
                ws.send(tungstenite::Message::text(json!({"id": req["id"], "result": result}).to_string())).unwrap();
                if last { return ws; }
            }
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        let ps = d.attach("7").unwrap().2;
        let _ws = peer.join().unwrap();
        let page = ps.data.lock().unwrap();
        assert_eq!((page.main_frame.as_str(), page.url.as_str()), ("new", "data:text/html,x"));
    }

    #[test]
    fn a_tab_opened_with_its_url_is_ready_without_a_navigation_event() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut trees = 0;
            while trees < 3 {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "Target.attachToTarget" => json!({"sessionId": "s"}),
                    "Page.getFrameTree" => {
                        trees += 1;
                        json!({"frameTree": {"frame": {"id": "main", "url": if trees < 3 { "" } else { "data:text/html,x" }}}})
                    }
                    _ => json!({}),
                };
                ws.send(tungstenite::Message::text(json!({"id": req["id"], "result": result}).to_string())).unwrap();
            }
            ws
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        d.wait_first_document("7", Instant::now() + Duration::from_secs(5)).unwrap();
        let _ws = peer.join().unwrap();
        assert_eq!(d.page_state("7").unwrap().data.lock().unwrap().url, "data:text/html,x");
    }

    #[test]
    fn a_page_that_ignores_its_setup_costs_one_deadline_and_keeps_its_history() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let (mut attached, mut detached) = (0, 0);
            while attached < 2 {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let result = match req["method"].as_str().unwrap() {
                    "Target.attachToTarget" => {
                        attached += 1;
                        json!({"sessionId": format!("s{attached}")})
                    }
                    "Target.detachFromTarget" => {
                        detached += 1;
                        json!({})
                    }
                    "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "main", "url": "https://a.test/"}}}),
                    "Page.createIsolatedWorld" => continue,
                    _ => json!({}),
                };
                ws.send(tungstenite::Message::text(json!({"id": req["id"], "result": result}).to_string())).unwrap();
            }
            detached
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        d.attach("7").unwrap().2.data.lock().unwrap().push_error("console.error", "boom".into(), true);
        // A settle on its own short deadline is not a verdict about the page.
        let start = Instant::now();
        d.settle("7", Duration::from_millis(200));
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert!(d.sessions.lock().unwrap().contains_key("7"));
        let start = Instant::now();
        assert!(nav::timed_out(&d.eval("7", "1", false, T_CALL).unwrap_err()));
        assert!(start.elapsed() < T_SETUP + Duration::from_secs(2), "{:?}", start.elapsed());
        let start = Instant::now();
        assert!(d.eval("7", "1", false, T_CALL).unwrap_err().contains("not responding"));
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(d.archived.lock().unwrap()["7"].format_console().contains("boom"));
        std::thread::sleep(STALL_COOLDOWN);
        let _ = d.attach("7");
        assert_eq!(peer.join().unwrap(), 1);
    }

    #[test]
    fn net_rules_are_listed_checked_and_taken_back_when_refused() {
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let (log, refuse) = (seen.clone(), Arc::new(AtomicBool::new(false)));
        let no = refuse.clone();
        let d = peer_driver(WebMode::AppCdp { port: 1, ws_path: "/test".into() }, move |req, events| {
            let method = req["method"].as_str().unwrap();
            log.lock().unwrap().push((method.into(), req["params"].clone()));
            Some(Ok(match method {
                "Target.attachToTarget" => json!({"sessionId": "s1"}),
                "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "main", "url": "https://a.test/"}}}),
                "Fetch.enable" if no.load(Ordering::SeqCst) => return Some(Err("refused")),
                "Test.request" => {
                    let request = json!({"url": "https://a.test/api", "method": "GET"});
                    events.push(json!({"sessionId": "s1", "method": "Fetch.requestPaused", "params": {"requestId": "r1", "request": request, "resourceType": "Fetch"}}));
                    json!({})
                }
                _ => json!({}),
            }))
        });
        let mock = |status: u16, headers: &str| {
            d.net_mock("7", &crate::engine::NetMockSpec { url: Some("*/api"), method: None, status: Some(status), headers: Some(headers), body: None, filter: None })
        };
        let patterns = || seen.lock().unwrap().iter().rev().find(|(m, _)| m == "Fetch.enable").unwrap().1["patterns"].clone();
        assert!(d.net_block("7", None, Some("image")).unwrap().contains("+1, 1 active"));
        assert_eq!(patterns(), json!([{"urlPattern": "*", "resourceType": "Image"}]));
        assert!(d.net_block("7", None, Some("font, pictures")).unwrap_err().contains("'pictures'"));
        refuse.store(true, Ordering::SeqCst);
        assert!(d.net_block("7", Some("*ads*"), None).is_err() && mock(200, "").is_err() && d.net_block("7", None, Some("manifest")).is_err());
        refuse.store(false, Ordering::SeqCst);
        let list = d.net_block("7", None, Some("list")).unwrap();
        assert!(list.starts_with("1 block rules active") && list.contains("#1 type=Image url=*"), "{list}");
        assert!(d.net_block("7", None, Some("manifest")).unwrap().contains("+1, 2 active"));
        assert_eq!(patterns(), json!([{"urlPattern": "*"}]), "Chrome has no filter for this type");

        for headers in [r#"{"X A": "1"}"#, r#"{"": "1"}"#, r#"{"X-A": "a\r\nSet-Cookie: b"}"#, r#"{"Ж": "1"}"#] {
            assert!(mock(200, headers).unwrap_err().contains("not a valid HTTP header"), "{headers}");
        }
        let (cdp, _, _) = d.attach("7").unwrap();
        for (status, phrase) in [(404, "Not Found"), (520, "Unknown")] {
            mock(status, r#"{"X-Count": 5}"#).unwrap();
            cdp.call(None, "Test.request", json!({}), T_SETUP).unwrap();
            // The answer to the paused request is on the wire before this next call.
            cdp.call(None, "Test.sync", json!({}), T_SETUP).unwrap();
            let seen = seen.lock().unwrap();
            let sent = &seen.iter().rev().find(|(m, _)| m == "Fetch.fulfillRequest").unwrap().1;
            assert_eq!((sent["responseCode"].as_u64(), sent["responsePhrase"].as_str()), (Some(status as u64), Some(phrase)));
            assert_eq!(sent["responseHeaders"][0], json!({"name": "X-Count", "value": "5"}));
        }
    }

    #[test]
    fn a_page_the_browser_detached_comes_back_with_its_history_rules_and_size() {
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let (log, mut attached) = (seen.clone(), 0);
        let d = peer_driver(WebMode::AppCdp { port: 1, ws_path: "/test".into() }, move |req, events| {
            let method = req["method"].as_str().unwrap();
            log.lock().unwrap().push((method.into(), req["params"].clone()));
            Some(Ok(match method {
                "Target.attachToTarget" => {
                    attached += 1;
                    json!({"sessionId": format!("s{attached}")})
                }
                "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "main", "url": "https://a.test/"}}}),
                "Test.detach" => {
                    events.push(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "s1", "targetId": "7"}}));
                    json!({})
                }
                _ => json!({}),
            }))
        });
        let (cdp, sid, ps) = d.attach("7").unwrap();
        assert_eq!(sid, "s1");
        {
            let mut page = ps.data.lock().unwrap();
            page.push_error("console.error", "boom".into(), true);
            page.fetch_blocks.push(cdp::BlockRule { url_pattern: Some("*ads*".into()), resource_type: None });
            page.metrics = Some(json!({"width": 500, "height": 400, "deviceScaleFactor": 1, "mobile": false}));
        }
        cdp.call(None, "Test.detach", json!({}), T_SETUP).unwrap();
        assert!(cdp.page("s1").is_none());
        seen.lock().unwrap().clear();

        let (cdp, sid, ps) = d.attach("7").unwrap();
        assert_eq!(sid, "s2");
        cdp.call(None, "Test.sync", json!({}), T_SETUP).unwrap();
        let page = ps.data.lock().unwrap();
        assert!(page.archive().format_console().contains("boom"));
        assert_eq!((page.fetch_blocks.len(), page.metrics.as_ref().map(|m| m["width"].clone())), (1, Some(json!(500))));
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|(m, _)| m == "Fetch.enable"), "the rules work in the new session: {seen:?}");
        assert!(seen.iter().any(|(m, p)| m == "Emulation.setDeviceMetricsOverride" && p["width"] == 500), "{seen:?}");
        assert!(cdp.take_detached("7").is_none(), "one copy of the history");
    }

    #[test]
    fn a_forgotten_tab_leaves_no_detached_history() {
        let d = peer_driver(WebMode::AppCdp { port: 1, ws_path: "/test".into() }, |req, events| {
            if req["method"] == "Target.attachToTarget" { return Some(Ok(json!({"sessionId": "s1"}))); }
            if req["method"] == "Test.detach" {
                events.push(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "s1", "targetId": "7"}}));
            }
            Some(Ok(json!({})))
        });
        let (cdp, _, ps) = d.attach("7").unwrap();
        ps.data.lock().unwrap().push_error("console.error", "boom".into(), true);
        cdp.call(None, "Test.detach", json!({}), T_SETUP).unwrap();
        d.release_target("7", None);
        assert!(cdp.take_all_detached().is_empty());
    }

    #[test]
    fn a_late_verdict_about_an_old_session_spares_the_new_one() {
        let mut attached = 0;
        let d = peer_driver(WebMode::AppCdp { port: 1, ws_path: "/test".into() }, move |req, _| {
            if req["method"] == "Target.attachToTarget" {
                attached += 1;
                return Some(Ok(json!({"sessionId": format!("s{attached}")})));
            }
            Some(Ok(json!({})))
        });
        let (cdp, old, old_page) = d.attach("7").unwrap();
        old_page.data.lock().unwrap().push_error("console.error", "boom".into(), true);
        d.drop_stalled(&cdp, &old, &old_page);
        assert!(!d.sessions.lock().unwrap().contains_key("7") && cdp.page(&old).is_none());
        assert!(d.archived.lock().unwrap()["7"].format_console().contains("boom"));
        assert!(d.attach("7").err().unwrap().contains("not responding"));

        d.stalled.lock().unwrap().clear();
        let (_, new, _) = d.attach("7").unwrap();
        assert_ne!(old, new);
        // A second caller that waited on the old session gives up only now.
        d.drop_stalled(&cdp, &old, &old_page);
        assert_eq!(d.sessions.lock().unwrap().get("7"), Some(&new));
        assert!(cdp.page(&new).is_some() && d.attach("7").is_ok(), "no cooldown for a page that answers");
    }

    #[test]
    fn restoring_the_rules_of_a_silent_tab_costs_a_setup_deadline() {
        let d = peer_driver(WebMode::AppCdp { port: 1, ws_path: "/test".into() }, |req, _| match req["method"].as_str().unwrap() {
            "Target.attachToTarget" => Some(Ok(json!({"sessionId": "s1"}))),
            "Fetch.enable" => None,
            _ => Some(Ok(json!({}))),
        });
        let mut page = cdp::PageData::default();
        page.fetch_blocks.push(cdp::BlockRule { url_pattern: Some("*ads*".into()), resource_type: None });
        d.archived.lock().unwrap().insert("7".into(), page.archive());
        let start = Instant::now();
        let _ = d.attach("7");
        let took = start.elapsed();
        assert!(took >= T_SETUP && took < T_SETUP + Duration::from_secs(3), "{took:?}");
    }

    #[test]
    fn forgetting_a_busy_tab_does_not_lock_other_profiles() {
        let user = Arc::new(UserBrowserDriver::new(Config::default()));
        let driver = WebDriver::new(Config::default());
        let target = driver.target_lock("7");
        let busy = target.lock().unwrap();
        user.bridge_cdp.lock().unwrap().insert(3, driver);
        let other = user.clone();
        let cleanup = std::thread::spawn(move || other.forget("b3:7"));
        let start = Instant::now();
        while Arc::strong_count(&target) < 3 && start.elapsed() < Duration::from_secs(3) {
            std::thread::yield_now();
        }
        let waiting = Arc::strong_count(&target) == 3;
        let available = user.bridge_cdp.try_lock().is_ok();
        drop(busy);
        cleanup.join().unwrap();
        assert!(waiting, "cleanup never reached the busy tab");
        assert!(available, "waiting for one tab blocked the profile registry");
    }

    #[test]
    fn confirmed_close_releases_the_page_without_a_detach_event() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done, hold) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            for success in [false, true] {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(req["method"], "Target.closeTarget");
                let reply = json!({"id": req["id"], "result": {"success": success}});
                ws.send(tungstenite::Message::text(reply.to_string())).unwrap();
            }
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        let d = WebDriver::app_cdp(Config::default(), port, "/test".into()).unwrap();
        let cdp = d.cdp().unwrap();
        let ps = cdp.add_page("s", "7");
        d.opened.lock().unwrap().insert("7".into());
        d.sessions.lock().unwrap().insert("7".into(), "s".into());
        d.last_use.lock().unwrap().insert("7".into(), Instant::now());
        assert!(d.close("7").is_err());
        assert!(cdp.page("s").is_some());
        assert!(d.opened.lock().unwrap().contains("7"));
        d.close("7").unwrap();
        assert!(cdp.page("s").is_none());
        assert!(ps.data.lock().unwrap().closed);
        assert!(d.sessions.lock().unwrap().is_empty());
        assert!(d.last_use.lock().unwrap().is_empty());
        assert!(d.target_locks.lock().unwrap().is_empty());
        done.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn forgetting_a_closed_tab_reclaims_state_even_after_session_removal() {
        let d = WebDriver::new(Config::default());
        let other = d.target_lock("other");
        for tab in ["closed", "other"] {
            d.last_use.lock().unwrap().insert(tab.into(), Instant::now());
            d.action_notes.lock().unwrap().insert(tab.into(), "scroll".into());
            d.archived.lock().unwrap().insert(tab.into(), Default::default());
        }
        d.forget("closed");
        assert_eq!(d.last_use.lock().unwrap().len(), 1);
        assert_eq!(d.action_notes.lock().unwrap().len(), 1);
        assert_eq!(d.archived.lock().unwrap().len(), 1);
        assert!(!d.target_locks.lock().unwrap().contains_key("closed"));
        d.forget("other");
        assert!(Arc::ptr_eq(&other, &d.target_lock("other")), "a concurrent caller still holds this lock");
        drop(other);
        d.forget("other");
        assert!(d.target_locks.lock().unwrap().is_empty());
    }

    #[test]
    fn fetch_headers_and_redirect_validation_enforce_allowlist_invariants() {
        assert_eq!(parse_fetch_headers("").unwrap(), json!({}));
        assert_eq!(parse_fetch_headers(r#"{"Accept":"application/json"}"#).unwrap()["Accept"], "application/json");
        for bad in ["[]", "42", "\"text\"", "true", "null"] {
            assert!(parse_fetch_headers(bad).is_err(), "{bad}");
        }
        assert!(format_net_fetch_result("GET", &json!({"err": "fetch redirected (redirect following is disabled to enforce net_allowlist)"})).unwrap_err().contains("redirect"));
        assert!(format_net_fetch_result("GET", &json!({"status": 302, "url": "https://a.test"})).unwrap_err().contains("redirect"));
        assert!(format_net_fetch_result("GET", &json!({"status": 200, "url": ""})).unwrap_err().contains("opaque"));
        assert!(format_net_fetch_result("GET", &json!({"status": 200})).unwrap_err().contains("opaque"));
        let (final_url, shown) = format_net_fetch_result("GET", &json!({"status": 200, "url": "https://a.test/ok", "type": "text/plain", "body": "hi", "len": 2})).unwrap();
        assert_eq!(final_url, "https://a.test/ok");
        assert!(shown.contains("GET https://a.test/ok -> 200 text/plain\nhi"), "{shown}");
    }

    #[test]
    fn upload_path_validation_rejects_relative_unc_dirs_and_data_dir() {
        assert!(parse_upload_paths("").is_err());
        assert!(parse_upload_paths("token").is_err(), "relative path must be rejected");
        assert!(parse_upload_paths(r"\\127.0.0.1\c$\Windows\win.ini").is_err(), "UNC path must be rejected");
        assert!(parse_upload_paths(&std::env::temp_dir().to_string_lossy()).is_err(), "directory must be rejected");
        // A regular file in temp_dir is accepted (stripped of \\?\).
        let ok_file = std::env::temp_dir().join(format!("cua-upload-unit-{}.txt", std::process::id()));
        std::fs::write(&ok_file, "ok").unwrap();
        let parsed = parse_upload_paths(&ok_file.to_string_lossy()).unwrap();
        let _ = std::fs::remove_file(&ok_file);
        assert_eq!(parsed.len(), 1);
        assert!(!parsed[0].starts_with(r"\\?\"), "got {}", parsed[0]);
        // A file inside cua-mcp's data directory is rejected.
        let secret = crate::config::data_dir().join(format!("cua-upload-secret-{}.tmp", std::process::id()));
        std::fs::write(&secret, "secret").unwrap();
        let blocked = parse_upload_paths(&secret.to_string_lossy());
        let _ = std::fs::remove_file(&secret);
        assert!(blocked.is_err(), "data_dir file must be rejected: {blocked:?}");
    }

    #[test]
    fn closed_shadow_roots_collector_skips_own_overlay_and_finds_nested_roots() {
        let doc = json!({
            "nodeName": "#document",
            "children": [
                {
                    "nodeName": "DIV",
                    "attributes": ["data-cua-overlay", "1"],
                    "shadowRoots": [{"shadowRootType": "closed", "backendNodeId": 999}]
                },
                {
                    "nodeName": "MY-WIDGET",
                    "shadowRoots": [{
                        "shadowRootType": "closed",
                        "backendNodeId": 101,
                        "children": [{
                            "nodeName": "INNER-WIDGET",
                            "shadowRoots": [
                                {"shadowRootType": "open", "backendNodeId": 102},
                                {"shadowRootType": "closed", "backendNodeId": 103}
                            ]
                        }]
                    }]
                }
            ]
        });
        let mut found = Vec::new();
        collect_closed_shadow_roots(&doc, &mut found);
        assert_eq!(found, vec![101, 103]);
    }

    #[test]
    fn an_awaited_quiet_wait_ends_the_settle_unless_the_page_could_not_run_it() {
        assert!(quiet_settled(&Ok(Some(json!({"result": {"type": "object", "value": {"ms": 42, "changed": false}}})))));
        assert!(quiet_settled(&Ok(None)), "a dialog opened or the tab closed: nothing more to wait for");
        assert!(quiet_settled(&Err("Runtime.evaluate: no answer in 1500ms".into())), "the deadline passed");
        let old_agent = json!({"exceptionDetails": {"exception": {"description": "TypeError: __cua.waitQuiet is not a function"}}});
        assert!(!quiet_settled(&Ok(Some(old_agent))), "an older agent: poll instead");
        assert!(!quiet_settled(&Err("Runtime.evaluate: Execution context was destroyed.".into())), "a navigation: poll instead");
        assert!(!quiet_settled(&Err("Runtime.evaluate: Promise was collected".into())));
    }

    #[test]
    fn captcha_hint_matches_unicode_cyrillic_and_providers() {
        assert!(is_captcha_hint("Я не робот"));
        assert!(is_captcha_hint("Подтвердите, что вы человек"));
        assert!(is_captcha_hint("Проверка, что вы не робот"));
        assert!(is_captcha_hint("Verify you're human"));
        assert!(is_captcha_hint("https://challenges.cloudflare.com/cdn-cgi/challenge-platform/"));
        assert!(is_captcha_hint("geetest_radar_tip"));
        assert!(is_captcha_hint("altcha-checkbox"));
        assert!(!is_captcha_hint("Submit order"));
        assert!(!is_captcha_hint("Отправить сообщение"));
    }

    #[test]
    fn drag_trajectory_keeps_normal_exact_and_human_overshoots_within_viewport() {
        // Normal UI drag: S-curve, zero overshoot, exact landing on target.
        let plan = WebDriver::drag_trajectory((100.0, 200.0), (300.0, 200.0), Some(150), false, Some((1280.0, 800.0)), 42);
        assert_eq!(plan.end_pos, (300.0, 200.0));
        assert_eq!(plan.release_settle_ms, 0);
        assert_eq!(plan.moves.last().unwrap().0, (300.0, 200.0));
        assert!(plan.moves.iter().all(|((x, y), _)| (100.0..=300.0).contains(x) && (*y - 200.0).abs() < 1e-6));

        // Human CAPTCHA slider drag: overshoots past 300, pulls back near 300, drifts slightly on Y, stays in viewport.
        let hplan = WebDriver::drag_trajectory((100.0, 200.0), (300.0, 200.0), None, true, Some((1280.0, 800.0)), 42);
        assert!((45..=90).contains(&hplan.release_settle_ms), "settle={}", hplan.release_settle_ms);
        assert!((hplan.end_pos.0 - 300.0).abs() <= 2.0 && (hplan.end_pos.1 - 200.0).abs() <= 2.0, "end={:?}", hplan.end_pos);
        let max_x = hplan.moves.iter().map(|((x, _), _)| *x).fold(0.0f64, f64::max);
        assert!((307.0..=335.0).contains(&max_x), "expected 6-14% overshoot, max_x={max_x}");
        let max_y_dev = hplan.moves.iter().map(|((_, y), _)| (*y - 200.0).abs()).fold(0.0f64, f64::max);
        assert!((0.5..=5.0).contains(&max_y_dev), "expected subtle Y drift, max_y_dev={max_y_dev}");

        // Viewport boundary clamping near right edge (to.x = 395 in 400px viewport).
        let cplan = WebDriver::drag_trajectory((100.0, 150.0), (395.0, 150.0), None, true, Some((400.0, 300.0)), 99);
        assert!(cplan.moves.iter().all(|((x, y), _)| (1.0..=399.0).contains(x) && (1.0..=299.0).contains(y)));
        assert!((1.0..=399.0).contains(&cplan.end_pos.0));
    }

    #[test]
    fn upload_store_checks_distinguish_project_folders_from_credentials() {
        let root = std::env::temp_dir().join(format!("cua-upload-stores-{}", std::process::id()));
        let fixture = |rel: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
            parse_upload_paths(&path.to_string_lossy())
        };
        for rel in ["notes/vault/diagram.png", "project/protect/test.txt", "docs/credentials/guide.md"] {
            assert_eq!(fixture(rel).unwrap().len(), 1, "{rel}");
        }
        for rel in [
            "Microsoft/Vault/data", "Microsoft/Protect/SID/key", "MICROSOFT/Credentials/entry",
            ".aws/credentials", ".azure/msal_token_cache.json", ".config/gcloud/credentials.db",
            "AppData/Roaming/gcloud/application_default_credentials.json", ".local/share/keyrings/login.keyring",
            "Library/Keychains/login.keychain-db", "notes/vault/.env", "project/protect/.env.local",
            "docs/credentials/passwords.json",
        ] {
            assert!(fixture(rel).is_err(), "{rel}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn upload_paths_blocks_credential_and_browser_profile_dirs_with_either_slash() {
        let root = std::env::temp_dir().join(format!("cua-upload-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ok_file = root.join("safe").join("doc.txt");
        let ssh_file = root.join(".ssh").join("id_rsa");
        let cred_file = root.join("Microsoft").join("Credentials").join("cred");
        let ff_file = root.join("Mozilla").join("Firefox").join("Profiles").join("logins.json");
        for f in [&ok_file, &ssh_file, &cred_file, &ff_file] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, b"x").unwrap();
        }
        assert!(upload::parse_upload_paths(&ok_file.to_string_lossy()).is_ok());
        assert!(upload::parse_upload_paths(&ssh_file.to_string_lossy()).is_err());
        assert!(upload::parse_upload_paths(&ssh_file.to_string_lossy().replace('\\', "/")).is_err());
        assert!(upload::parse_upload_paths(&cred_file.to_string_lossy()).is_err());
        assert!(upload::parse_upload_paths(&ff_file.to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
