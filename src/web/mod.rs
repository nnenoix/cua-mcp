//! Web driver: browser tabs through CDP, without OS focus or the real mouse.

pub mod app_cdp;
pub mod bridge;
mod captcha;
pub mod cdp;
pub mod chrome;
mod input;
pub mod keys;
mod nav;
mod observe;
mod upload;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

use self::cdp::{Cdp, PageState};
use self::chrome::Chrome;
use self::nav::normalize_url;
pub(crate) use self::upload::parse_upload_paths;
use crate::config::{ChromeMode, Config};
use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, SessionSnapshot, TargetInfo};
use crate::model::{RawSnapshot, Rect};

const AGENT_JS: &str = include_str!("agent.js");
const T_CALL: Duration = Duration::from_secs(15);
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
    LiveBridge,
    AppCdp { port: u16, ws_path: String },
}

pub struct WebDriver {
    cfg: Config,
    /// Agent browser, user's Chrome over DevToolsActivePort, or user's Chrome over MV3 bridge.
    mode: WebMode,
    browser: Mutex<Option<Browser>>,
    sessions: Mutex<HashMap<String, String>>,
    /// Last activity timestamp per attached target (used for MV3 bridge idle auto-detach).
    last_use: Mutex<HashMap<String, Instant>>,
    /// Signals the MV3 bridge idle-detach thread to exit on drop.
    reaper_stop: Arc<AtomicBool>,
    /// Tabs opened in the user's browser by cua-mcp: the only ones it may close.
    opened: Mutex<HashSet<String>>,
    /// Ephemeral incognito mirror targets active during `render_session` (hidden from `list()`).
    mirrors: Mutex<HashSet<String>>,
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Error text from the page agent that names an element by key; the engine maps keys to ids.
pub fn key_ref(key: &str) -> String {
    format!("{{{{key:{key}}}}}")
}

/// Detect common CAPTCHA widget/iframe markers (reCAPTCHA, hCaptcha, Cloudflare Turnstile,
/// Yandex SmartCaptcha, Arkose/FunCaptcha, GeeTest, DataDome, AWS WAF, FriendlyCaptcha,
/// generic human-verification checkboxes in English and Russian).
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host_port = rest.split(['/', '?', '#']).next()?;
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{}://{}", scheme.to_ascii_lowercase(), host_port.to_ascii_lowercase()))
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
            last_use: Mutex::new(HashMap::new()),
            reaper_stop: stop.clone(),
            opened: Mutex::new(HashSet::new()),
            mirrors: Mutex::new(HashSet::new()),
        });
        if matches!(mode, WebMode::LiveBridge) && cfg.bridge_detach_secs > 0 {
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
            let sid = self.sessions.lock().unwrap().remove(&tid);
            self.last_use.lock().unwrap().remove(&tid);
            if let Some(sid) = sid {
                if let Some(ctx) = cdp.page(&sid).and_then(|ps| ps.data.lock().unwrap().context) {
                    let _ = cdp.call(
                        Some(&sid),
                        "Runtime.evaluate",
                        json!({"expression": "window.__cua && __cua.hudOff()", "contextId": ctx, "returnByValue": true}),
                        Duration::from_millis(300),
                    );
                }
                let _ = cdp.call(Some(&sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": false}), Duration::from_millis(300));
                let _ = cdp.call(None, "Target.detachFromTarget", json!({"sessionId": sid}), Duration::from_secs(1));
                crate::log!("web: auto-detached idle bridge tab {tid}");
            }
        }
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
        let allow_bridge = cfg.user_chrome_dir.is_none();
        if allow_bridge && bridge::connected() {
            let initial_bridge = if bridge::supports_cdp() { WebDriver::user_bridge(cfg.clone()).ok() } else { None };
            return Ok(Arc::new(UserBrowserDriver::new(cfg, initial_bridge, None)));
        }
        if chrome::user_endpoint(&cfg).is_ok() {
            match WebDriver::user(cfg.clone()) {
                Ok(d) => return Ok(Arc::new(UserBrowserDriver::new(cfg, None, Some(d)))),
                Err(_) if allow_bridge && bridge::connected() => {
                    return Ok(Arc::new(UserBrowserDriver::new(cfg, None, None)));
                }
                Err(e) => {
                    return Err(format!(
                        "{e}. For zero Allow dialogs forever, install the MV3 bridge: `cua-mcp extension install`"
                    ));
                }
            }
        }
        Err(format!(
            "your browser is not connected: run `cua-mcp extension install` and load %LOCALAPPDATA%\\cua-mcp\\extension in chrome://extensions (0 Allow dialogs forever), or {}",
            chrome::USER_HOWTO
        ))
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
        let d = WebDriver::with(cfg, WebMode::LiveBridge);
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
            WebMode::LiveCdp | WebMode::LiveBridge => Kind::User,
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
                }
            }
            for tid in opened {
                let _ = cdp.call(None, "Target.closeTarget", json!({"targetId": tid}), Duration::from_secs(2));
            }
        }
    }

    fn cdp(&self) -> Result<Arc<Cdp>, String> {
        let mut g = self.browser.lock().unwrap();
        if let Some(b) = g.as_ref() {
            if b.cdp.alive() {
                return Ok(b.cdp.clone());
            }
            crate::log!("web: browser connection lost; restarting");
        }
        *g = None;
        self.sessions.lock().unwrap().clear();
        match self.mode {
            WebMode::LiveBridge => {
                let link = bridge::current().filter(|l| l.supports_cdp()).ok_or("MV3 CDP bridge is not connected")?;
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
                let cdp = Cdp::connect(port, ws_path, Duration::from_secs(5))
                    .map_err(|e| format!("connect CDP app 127.0.0.1:{port}: {e}"))?;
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
            target: Some(top.0 as isize),
        })
    }

    fn attach(&self, target: &str) -> Result<(Arc<Cdp>, String, Arc<PageState>), String> {
        let cdp = self.cdp()?;
        self.last_use.lock().unwrap().insert(target.to_string(), Instant::now());
        if let Some(sid) = self.sessions.lock().unwrap().get(target).cloned()
            && let Some(ps) = cdp.page(&sid)
                && !ps.data.lock().unwrap().closed {
                    return Ok((cdp, sid, ps));
                }
        let r = cdp
            .call(None, "Target.attachToTarget", json!({"targetId": target, "flatten": true}), T_CALL)
            .map_err(|e| if e.contains("No target with given id") { cdp::TAB_CLOSED.to_string() } else { e })?;
        let sid = r["sessionId"].as_str().ok_or("attach: no session")?.to_string();
        let ps = cdp.add_page(&sid, target);
        cdp.call(Some(&sid), "Page.enable", json!({}), T_CALL)?;
        // Omit unconditional Runtime.enable on user-browser / stealth sessions to avoid the V8
        // console/Error.stack CDP anti-bot side effect; Runtime.enable is enabled lazily in console().
        let eager_runtime = !self.is_live() && !self.cfg.stealth;
        if eager_runtime {
            let _ = cdp.send_pipelined(Some(&sid), "Runtime.enable", json!({}));
        }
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
            let _ = cdp.send_pipelined(
                Some(&sid),
                "Emulation.setUserAgentOverride",
                json!({"userAgent": clean_ua}),
            );
        }
        let _ = cdp.send_pipelined(
            Some(&sid),
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
        );
        let ft = cdp.call(Some(&sid), "Page.getFrameTree", json!({}), T_CALL)?;
        {
            let mut d = ps.data.lock().unwrap();
            d.main_frame = ft["frameTree"]["frame"]["id"].as_str().unwrap_or("").to_string();
            d.url = ft["frameTree"]["frame"]["url"].as_str().unwrap_or("").to_string();
            d.runtime_enabled = eager_runtime;
        }
        self.sessions.lock().unwrap().insert(target.to_string(), sid.clone());
        Ok((cdp, sid, ps))
    }

    /// The isolated world with the agent installed; recreated after navigations.
    fn context(&self, cdp: &Cdp, sid: &str, ps: &PageState) -> Result<i64, String> {
        if let Some(c) = ps.data.lock().unwrap().context {
            return Ok(c);
        }
        let frame = {
            let d = ps.data.lock().unwrap();
            d.main_frame.clone()
        };
        let frame = if frame.is_empty() {
            let ft = cdp.call(Some(sid), "Page.getFrameTree", json!({}), T_CALL)?;
            ft["frameTree"]["frame"]["id"].as_str().unwrap_or("").to_string()
        } else {
            frame
        };
        let r = cdp.call(Some(sid), "Page.createIsolatedWorld", json!({"frameId": frame, "worldName": "cua", "grantUniveralAccess": true}), T_CALL)?;
        let ctx = r["executionContextId"].as_i64().ok_or("no isolated world")?;
        let r = cdp.call(Some(sid), "Runtime.evaluate", json!({"expression": AGENT_JS, "contextId": ctx, "returnByValue": true}), T_CALL)?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(format!("page agent failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
        }
        if self.is_live() && self.cfg.hud && !self.cfg.stealth {
            let _ = cdp.call(
                Some(sid),
                "Runtime.evaluate",
                json!({"expression": "__cua.hudInit()", "contextId": ctx, "returnByValue": true}),
                Duration::from_secs(2),
            );
        }
        ps.data.lock().unwrap().context = Some(ctx);
        Ok(ctx)
    }

    fn eval(&self, target: &str, expr: &str, await_promise: bool, timeout: Duration) -> Result<Value, String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let deadline = Instant::now() + timeout + Duration::from_secs(2);
        let mut last_err = String::new();
        for _ in 0..4 {
            if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
                return Err(format!("a page dialog is open ({}: {}); click its OK or Cancel element first", d.kind, d.message));
            }
            let ctx = self.context(&cdp, &sid, &ps)?;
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
                    return Ok(r["result"]["value"].clone());
                }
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
        let mut d = ps.data.lock().unwrap();
        d.subframes.retain(|fid, sf| !sf.in_process || live_ids.contains(fid.as_str()));
        for (fid, url) in found {
            match d.subframes.get_mut(&fid) {
                Some(sf) if sf.in_process => {
                    if sf.url != url {
                        sf.url = url;
                        sf.context = None;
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
                            initialized: true,
                            in_process: true,
                        },
                    );
                }
            }
        }
    }

    fn subframe_context(&self, cdp: &Cdp, ps: &PageState, frame_id: &str) -> Result<(String, i64), String> {
        let (child_sid, existing_ctx, initialized) = {
            let d = ps.data.lock().unwrap();
            let sf = d.subframes.get(frame_id).ok_or_else(|| "iframe is gone".to_string())?;
            (sf.session_id.clone(), sf.context, sf.initialized)
        };
        if !initialized {
            let _ = cdp.call(Some(&child_sid), "Page.enable", json!({}), Duration::from_secs(3));
            let _ = cdp.call(Some(&child_sid), "Page.setInterceptFileChooserDialog", json!({"enabled": true}), Duration::from_secs(3));
            if !self.is_live() && !self.cfg.stealth {
                let _ = cdp.call(Some(&child_sid), "Runtime.enable", json!({}), Duration::from_secs(3));
            }
            let _ = cdp.call(Some(&child_sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": true}), Duration::from_secs(3));
            if let Some(sf) = ps.data.lock().unwrap().subframes.get_mut(frame_id)
                && sf.session_id == child_sid
            {
                sf.initialized = true;
            }
        }
        if let Some(ctx) = existing_ctx {
            return Ok((child_sid, ctx));
        }
        let r = cdp.call(
            Some(&child_sid),
            "Page.createIsolatedWorld",
            json!({"frameId": frame_id, "worldName": "cua", "grantUniveralAccess": true}),
            Duration::from_secs(5),
        )?;
        let ctx = r["executionContextId"].as_i64().ok_or("no iframe isolated world")?;
        let r = cdp.call(Some(&child_sid), "Runtime.evaluate", json!({"expression": AGENT_JS, "contextId": ctx, "returnByValue": true}), Duration::from_secs(5))?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(format!("iframe agent failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
        }
        if let Some(sf) = ps.data.lock().unwrap().subframes.get_mut(frame_id)
            && sf.session_id == child_sid
        {
            sf.context = Some(ctx);
        }
        Ok((child_sid, ctx))
    }

    fn eval_subframe(&self, target: &str, frame_id: &str, expr: &str, await_promise: bool, timeout: Duration) -> Result<Value, String> {
        let (cdp, _, ps) = self.attach(target)?;
        for _ in 0..2 {
            if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
                return Err(format!("a page dialog is open ({}: {}); click its OK or Cancel element first", d.kind, d.message));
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
                    return Ok(r["result"]["value"].clone());
                }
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
        if !self.is_live() || !self.cfg.hud {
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
        if !self.is_live() || !self.cfg.hud {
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
}

/// Top-level window and screen rectangle (physical px) of the page area of the browser window
/// that shows a tab with this title in front: (top_hwnd, (x, y, width, height)).
fn viewport_on_screen(title: &str) -> Option<(windows::Win32::Foundation::HWND, (i32, i32, i32, i32))> {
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
            .map(|r| (top, r))
    })
}

/// Park every top-level window of the agent browser: off-screen, behind everything, no taskbar button.
fn park_browser_windows(pid: u32) {
    for h in crate::win::windows_of(pid) {
        if crate::win::class(h).starts_with("Chrome_WidgetWin") {
            crate::win::park_offscreen(h);
        }
    }
}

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
        self.opened.lock().unwrap().remove(handle);
        let Some(sid) = self.sessions.lock().unwrap().remove(handle) else { return };
        let cdp = self.browser.lock().unwrap().as_ref().map(|b| b.cdp.clone());
        if let Some(cdp) = cdp.filter(|c| c.page(&sid).is_some()) {
            let _ = cdp.call(None, "Target.detachFromTarget", json!({"sessionId": sid}), T_CALL);
        }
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

    fn close(&self, handle: &str) -> Result<(), String> {
        WebDriver::close(self, handle)
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        WebDriver::snapshot(self, handle, all)
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        WebDriver::text(self, handle)
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        WebDriver::perform(self, handle, action)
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
            | DAction::Hover { at }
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
        let ps = self.page_state(handle)?;
        let d = ps.data.lock().unwrap();
        let f = filter.map(str::to_lowercase);
        let rows: Vec<&cdp::NetEntry> = d
            .net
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
        Ok(out)
    }

    fn net_body(&self, handle: &str, n: u64) -> Result<(String, String), String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        let (rid, url, done, size, sse_chunks) = {
            let d = ps.data.lock().unwrap();
            let e = d.net.iter().find(|e| e.n == n).ok_or_else(|| format!("no request #{n}; net list shows recent ones"))?;
            (e.request_id.clone(), e.url.clone(), e.done, e.size, e.body_chunks.clone())
        };
        let text = match cdp.call(Some(&sid), "Network.getResponseBody", json!({"requestId": rid}), T_CALL) {
            Ok(r) => {
                let body = r["body"].as_str().unwrap_or("");
                if r["base64Encoded"].as_bool() == Some(true) {
                    let bytes = base64::engine::general_purpose::STANDARD.decode(body).unwrap_or_default();
                    match String::from_utf8(bytes) {
                        Ok(s) => s,
                        Err(e) => format!("(binary, {} bytes)", e.as_bytes().len()),
                    }
                } else {
                    body.to_string()
                }
            }
            Err(_) if !sse_chunks.is_empty() => sse_chunks,
            Err(_) if !done => {
                return Err(format!(
                    "request #{n} is still streaming ({size}B received so far); wait until it finishes before calling net get"
                ));
            }
            Err(e) if e.contains("No data found") => {
                return Err(format!(
                    "Chrome did not retain the response body for #{n} (streaming response or buffer evicted); use `net action=fetch` to fetch the URL with tab cookies"
                ));
            }
            Err(e) => return Err(e),
        };
        let clipped: String = text.chars().take(20_000).collect();
        let more = if text.chars().count() > 20_000 { "\n(body clipped at 20000 chars)" } else { "" };
        let shown = format!("#{n} {url}\n{clipped}{more}");
        Ok((url, shown))
    }

    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<(String, String), String> {
        let hdrs: Value = if headers.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(headers).map_err(|e| format!("headers must be a JSON object string: {e}"))?
        };
        let body_val = if body.is_empty() || method == "GET" || method == "HEAD" { Value::Null } else { Value::from(body) };
        let init = json!({"method": method, "headers": hdrs, "credentials": "include", "body": body_val});
        let expr = format!(
            "(async () => {{ const r = await fetch({}, {}); const t = await r.text(); return {{status: r.status, url: r.url || '', type: r.headers.get('content-type') || '', body: t.slice(0, 20000), len: t.length}}; }})()",
            js_str(url),
            init
        );
        let v = self.eval(handle, &expr, true, Duration::from_secs(60))?;
        let final_url = v["url"].as_str().filter(|u| !u.is_empty()).unwrap_or(url).to_string();
        let shown = format!(
            "{} {} -> {} {}\n{}{}",
            method,
            final_url,
            v["status"],
            v["type"].as_str().unwrap_or(""),
            v["body"].as_str().unwrap_or(""),
            if v["len"].as_u64().unwrap_or(0) > 20_000 { "\n(body clipped at 20000 chars)" } else { "" }
        );
        Ok((final_url, shown))
    }

    fn page_host(&self, handle: &str) -> Option<String> {
        let ps = self.page_state(handle).ok()?;
        let url = ps.data.lock().unwrap().url.clone();
        crate::net::host_of(&url)
    }

    fn layout(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        let v = self.eval(handle, "__cua.layout()", false, T_CALL)?;
        Ok(Some(crate::model::format_web_layout(id, &v)))
    }

    fn errors_since(&self, handle: &str, since: u64) -> (u64, Vec<String>) {
        self.page_state(handle).ok().map(|ps| ps.data.lock().unwrap().errors_since(since)).unwrap_or((since, Vec::new()))
    }

    fn console(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        let need_enable = {
            let mut d = ps.data.lock().unwrap();
            if d.runtime_enabled {
                false
            } else {
                d.runtime_enabled = true;
                true
            }
        };
        if need_enable {
            let _ = cdp.call(Some(&sid), "Runtime.enable", json!({}), Duration::from_secs(2));
        }
        let text = ps.data.lock().unwrap().format_console();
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

    fn captcha_challenge_region(&self, handle: &str) -> Option<crate::vision::Region> {
        WebDriver::captcha_challenge_region(self, handle)
    }

    fn shutdown(&self) {
        self.close_opened_targets();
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

    fn render_session(&self, _source_id: &str, session: &SessionSnapshot) -> Result<Frame, String> {
        if self.is_live() {
            return Err("render_session runs only on the hidden agent browser".into());
        }
        let target_host = crate::net::host_of(&session.url).ok_or("session url has no valid host")?;
        if !self.cfg.session_sync_allowed(&target_host) {
            return Err(format!("{target_host} is not in session_sync_allowlist"));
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
                    self.driver.sessions.lock().unwrap().remove(&tid);
                    let _ = self.cdp.call(None, "Target.closeTarget", json!({"targetId": tid}), Duration::from_secs(5));
                }
                let _ = self.cdp.call(None, "Target.disposeBrowserContext", json!({"browserContextId": self.ctx_id}), Duration::from_secs(5));
            }
        }
        let mut guard = EphemeralGuard { driver: self, cdp: cdp.clone(), ctx_id: ctx_id.clone(), tid: None };

        let vw = if session.vw >= 200 && session.vw <= 4096 { session.vw } else { 1280 };
        let vh = if session.vh >= 200 && session.vh <= 4096 { session.vh } else { 900 };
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
        let _ = cdp.call(
            Some(&sid),
            "Emulation.setDeviceMetricsOverride",
            json!({"width": vw, "height": vh, "deviceScaleFactor": dpr, "mobile": false}),
            T_CALL,
        );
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

    fn downloads_list(&self) -> Result<String, String> {
        let cdp = self.cdp()?;
        Ok(cdp.format_downloads())
    }

    fn downloads_since(&self, since: u64) -> (u64, Vec<String>) {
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
    bridge_cdp: Mutex<Option<Arc<WebDriver>>>,
    state: Mutex<UserCdpState>,
    cv: Condvar,
}

impl UserBrowserDriver {
    fn new(cfg: Config, initial_bridge: Option<Arc<WebDriver>>, initial_cdp: Option<Arc<WebDriver>>) -> Self {
        Self {
            cfg,
            bridge_cdp: Mutex::new(initial_bridge),
            state: Mutex::new(UserCdpState { driver: initial_cdp, connecting: false, last_failed: None }),
            cv: Condvar::new(),
        }
    }

    fn is_bridge_handle(handle: &str) -> bool {
        !handle.is_empty() && handle.bytes().all(|b| b.is_ascii_digit())
    }

    fn existing_bridge_cdp(&self) -> Option<Arc<WebDriver>> {
        let mut g = self.bridge_cdp.lock().unwrap();
        if let Some(d) = g.as_ref() {
            if d.is_connected() {
                return Some(d.clone());
            }
            g.take();
        }
        None
    }

    fn bridge_cdp_driver(&self) -> Result<Arc<WebDriver>, String> {
        let mut g = self.bridge_cdp.lock().unwrap();
        if let Some(d) = g.as_ref() {
            if d.is_connected() {
                return Ok(d.clone());
            }
            *g = None;
        }
        let d = WebDriver::user_bridge(self.cfg.clone())?;
        *g = Some(d.clone());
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

    fn preferred(&self) -> Result<Arc<dyn Driver>, String> {
        let allow_bridge = self.cfg.user_chrome_dir.is_none();
        if allow_bridge && bridge::connected() {
            if bridge::supports_cdp() {
                return Ok(self.bridge_cdp_driver()? as Arc<dyn Driver>);
            }
            return Ok(Arc::new(bridge::BridgeDriver::global()));
        }
        if let Some(d) = self.existing_cdp() {
            return Ok(d as Arc<dyn Driver>);
        }
        if chrome::user_endpoint(&self.cfg).is_ok() {
            return Ok(self.connect_cdp()? as Arc<dyn Driver>);
        }
        Err(format!(
            "your browser is not connected: run `cua-mcp extension install` and load %LOCALAPPDATA%\\cua-mcp\\extension in chrome://extensions (0 Allow dialogs forever), or {}",
            chrome::USER_HOWTO
        ))
    }

    fn for_handle(&self, handle: &str) -> Result<Arc<dyn Driver>, String> {
        if Self::is_bridge_handle(handle) {
            if let Some(d) = self.existing_bridge_cdp() {
                return Ok(d as Arc<dyn Driver>);
            }
            if bridge::supports_cdp() {
                return Ok(self.bridge_cdp_driver()? as Arc<dyn Driver>);
            }
            return Ok(Arc::new(bridge::BridgeDriver::global()));
        }
        Ok(self.connect_cdp()? as Arc<dyn Driver>)
    }
}

impl Driver for UserBrowserDriver {
    fn list(&self, filter: Option<&str>) -> Result<Vec<TargetInfo>, String> {
        self.preferred()?.list(filter)
    }
    fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
        self.preferred()?.open_url(url)
    }
    fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
        self.preferred()?.open_url_in_group(url, group)
    }
    fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
        if let Ok(d) = self.for_handle(handle) {
            d.assign_tab_group(handle, group, move_tab);
        }
    }
    fn close(&self, handle: &str) -> Result<(), String> {
        self.for_handle(handle)?.close(handle)
    }
    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        self.for_handle(handle)?.snapshot(handle, all)
    }
    fn text(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.text(handle)
    }
    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        self.for_handle(handle)?.perform(handle, action)
    }
    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        self.for_handle(handle)?.wait(handle, cond, timeout)
    }
    fn settle(&self, handle: &str, timeout: Duration) {
        if let Ok(d) = self.for_handle(handle) {
            d.settle(handle, timeout);
        }
    }
    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.fingerprint(handle)
    }
    fn capture(&self, handle: &str) -> Result<Frame, String> {
        self.for_handle(handle)?.capture(handle)
    }
    fn capture_region(&self, handle: &str, region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        self.for_handle(handle)?.capture_region(handle, region)
    }
    fn net_list(&self, handle: &str, filter: Option<&str>) -> Result<String, String> {
        self.for_handle(handle)?.net_list(handle, filter)
    }
    fn net_body(&self, handle: &str, n: u64) -> Result<(String, String), String> {
        self.for_handle(handle)?.net_body(handle, n)
    }
    fn net_fetch(&self, handle: &str, url: &str, method: &str, headers: &str, body: &str) -> Result<(String, String), String> {
        self.for_handle(handle)?.net_fetch(handle, url, method, headers, body)
    }
    fn page_host(&self, handle: &str) -> Option<String> {
        self.for_handle(handle).ok()?.page_host(handle)
    }
    fn locator(&self, handle: &str, key: &str) -> Option<String> {
        self.for_handle(handle).ok()?.locator(handle, key)
    }
    fn find(&self, handle: &str, locator: &str) -> Result<Option<String>, String> {
        self.for_handle(handle)?.find(handle, locator)
    }
    fn mark(&self, handle: &str, action: &DAction) -> Option<crate::hud::Mark> {
        self.for_handle(handle).ok()?.mark(handle, action)
    }
    fn alive(&self, handle: &str) -> bool {
        if Self::is_bridge_handle(handle) {
            if let Some(d) = self.existing_bridge_cdp() {
                return d.alive(handle);
            }
            return bridge::connected() && bridge::BridgeDriver::global().alive(handle);
        }
        self.existing_cdp().is_some_and(|d| d.alive(handle))
    }
    fn forget(&self, handle: &str) {
        if Self::is_bridge_handle(handle) {
            if let Some(d) = self.existing_bridge_cdp() {
                d.forget(handle);
            } else {
                bridge::BridgeDriver::global().forget(handle);
            }
        } else if let Some(d) = self.existing_cdp() {
            d.forget(handle);
        }
    }
    fn layout(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        self.for_handle(handle)?.layout(handle, id)
    }
    fn errors_since(&self, handle: &str, since: u64) -> (u64, Vec<String>) {
        self.for_handle(handle).map(|d| d.errors_since(handle, since)).unwrap_or((since, Vec::new()))
    }
    fn console(&self, handle: &str, id: &str) -> Result<Option<String>, String> {
        self.for_handle(handle)?.console(handle, id)
    }
    fn input_kind(&self, handle: &str, key: Option<&str>) -> crate::engine::InputKind {
        self.for_handle(handle).map_or(crate::engine::InputKind::Normal, |d| d.input_kind(handle, key))
    }
    fn is_captcha_target(&self, handle: &str, at: &Pointer) -> bool {
        self.for_handle(handle).is_ok_and(|d| d.is_captcha_target(handle, at))
    }
    fn settle_captcha(&self, handle: &str, timeout: Duration) {
        if let Ok(d) = self.for_handle(handle) {
            d.settle_captcha(handle, timeout);
        }
    }
    fn captcha_challenge_region(&self, handle: &str) -> Option<crate::vision::Region> {
        self.for_handle(handle).ok()?.captcha_challenge_region(handle)
    }
    fn has_file_chooser(&self, handle: &str) -> bool {
        self.for_handle(handle).is_ok_and(|d| d.has_file_chooser(handle))
    }
    fn has_live_user_cdp(&self) -> bool {
        self.existing_cdp().is_some()
    }
    fn shutdown(&self) {
        if let Some(d) = self.bridge_cdp.lock().unwrap().clone() {
            d.shutdown();
        }
        if let Some(d) = self.state.lock().unwrap().driver.clone() {
            d.shutdown();
        }
    }
    fn export_session(&self, handle: &str) -> Result<SessionSnapshot, String> {
        self.for_handle(handle)?.export_session(handle)
    }
    fn selection_text(&self, handle: &str) -> Result<String, String> {
        self.for_handle(handle)?.selection_text(handle)
    }
    fn resize(&self, handle: &str, spec: &crate::engine::ResizeSpec) -> Result<(), String> {
        self.for_handle(handle)?.resize(handle, spec)
    }
    fn downloads_list(&self) -> Result<String, String> {
        self.preferred()?.downloads_list()
    }
    fn downloads_since(&self, since: u64) -> (u64, Vec<String>) {
        if let Some(d) = self.existing_bridge_cdp() {
            return d.downloads_since(since);
        }
        if let Some(d) = self.existing_cdp() {
            return d.downloads_since(since);
        }
        (since, Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::captcha::is_captcha_hint;
    use super::nav::{quiet_settled, validate_nav_url};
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
        assert!(validate_nav_url("https://example.com").is_ok());
        assert!(validate_nav_url("http://127.0.0.1:8080/test").is_ok());
        assert!(validate_nav_url("about:blank").is_ok());
        assert!(validate_nav_url("file:///C:/Users/me/.ssh/id_rsa").is_err());
        assert!(validate_nav_url("javascript:alert(1)").is_err());
        assert!(validate_nav_url("chrome://settings").is_err());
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
}
