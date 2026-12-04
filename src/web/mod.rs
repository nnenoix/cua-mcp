//! Web driver: browser tabs through CDP, without OS focus or the real mouse.

pub mod app_cdp;
pub mod bridge;
pub mod cdp;
pub mod chrome;
pub mod keys;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

use self::cdp::{Cdp, PageState};
use self::chrome::Chrome;
use crate::config::{ChromeMode, Config};
use crate::engine::{DAction, DCond, Driver, Frame, Kind, Pointer, SessionSnapshot, TargetInfo};
use crate::model::{Flags, RawElement, RawSnapshot, Rect, Role};
use crate::steps::{Button, Chord, Mods};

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

pub(crate) fn is_captcha_hint(text: &str) -> bool {
    let l = text.to_lowercase();
    const MARKERS: &[&str] = &[
        "recaptcha",
        "hcaptcha",
        "h-captcha",
        "turnstile",
        "challenges.cloudflare.com",
        "smartcaptcha",
        "arkoselabs",
        "funcaptcha",
        "geetest",
        "datadome",
        "px-captcha",
        "perimeterx",
        "aws-waf-captcha",
        "friendlycaptcha",
        "frc-captcha",
        "mcaptcha",
        "altcha",
        "g-recaptcha",
        "cf-turnstile",
        "captcha",
        "i'm not a robot",
        "i am not a robot",
        "not a robot",
        "verify you are human",
        "verify you're human",
        "confirm you are human",
        "prove you are human",
        "human verification",
        "are you human",
        "are you a robot",
        "я не робот",
        "вы не робот",
        "не робот",
        "подтвердите, что вы человек",
        "подтвердите что вы человек",
        "подтвердите, что вы не робот",
        "проверка, что вы не робот",
        "проверка, что вы человек",
        "проверка безопасности",
        "нажмите, чтобы подтвердить",
    ];
    MARKERS.iter().any(|m| l.contains(m))
}

fn normalize_url(u: &str) -> String {
    let u = u.trim();
    if u.contains("://") || u.starts_with("about:") || u.starts_with("data:") || u.starts_with("file:") {
        u.to_string()
    } else {
        format!("https://{u}")
    }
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
            let busy_net = self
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
        let _ = cdp.send_pipelined(Some(&sid), "DOM.enable", json!({}));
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

    fn mouse(&self, target: &str, kind: &str, pos: (f64, f64), btn: (&str, i64, i64), mods: Mods) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let (x, y) = pos;
        let (button, buttons, count) = btn;
        let mut p = json!({"type": kind, "x": x, "y": y, "button": button, "buttons": buttons, "clickCount": count});
        let mask = keys::mod_mask(mods) | ps.data.lock().unwrap().held_mods;
        if mask != 0 {
            p["modifiers"] = Value::from(mask);
        }
        cdp.call_unless(
            Some(&sid),
            "Input.dispatchMouseEvent",
            p,
            T_CALL,
            || ps.data.lock().unwrap().dialog.is_some(),
        )?;
        ps.data.lock().unwrap().last_mouse = Some((x, y));
        Ok(())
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
            let _ = cdp.call(Some(&child_sid), "DOM.enable", json!({}), Duration::from_secs(3));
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

    /// Set file(s) on an `<input type="file">` via CDP `DOM.setFileInputFiles`, retrying once on
    /// stale execution context.
    fn set_files(&self, target: &str, frame_id: Option<&str>, inner_key: &str, raw_paths: &str) -> Result<(), String> {
        let files = parse_upload_paths(raw_paths)?;
        let (cdp, parent_sid, ps) = self.attach(target)?;
        for attempt in 0..2 {
            let (sid, ctx) = match frame_id {
                Some(fid) => self.subframe_context(&cdp, &ps, fid)?,
                None => {
                    let c = self.context(&cdp, &parent_sid, &ps)?;
                    (parent_sid.clone(), c)
                }
            };
            let r = match cdp.call(
                Some(&sid),
                "Runtime.evaluate",
                json!({"expression": format!("__cua.el({})", js_str(inner_key)), "contextId": ctx, "returnByValue": false}),
                T_CALL,
            ) {
                Ok(r) => r,
                Err(e) if attempt == 0 && (e.contains("context") || e.contains("navigated")) => {
                    self.clear_context(&ps, frame_id, &sid);
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Some(ex) = r.get("exceptionDetails") {
                let desc = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("error").to_string();
                if attempt == 0 && (desc.contains("__cua") || desc.contains("context")) {
                    self.clear_context(&ps, frame_id, &sid);
                    continue;
                }
                return Err(format!("file input lookup failed: {}", crate::model::clip(&desc, 200)));
            }
            let obj_id = r["result"]["objectId"].as_str().ok_or("file input element is gone")?.to_string();
            let res = cdp.call(Some(&sid), "DOM.setFileInputFiles", json!({"objectId": obj_id, "files": files}), T_CALL);
            let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": obj_id}), Duration::from_secs(2));
            return res.map(|_| ());
        }
        Err("file input is not responding".into())
    }

    fn set_files_via_chooser(&self, target: &str, raw_paths: &str) -> Result<(), String> {
        let files = parse_upload_paths(raw_paths)?;
        let (cdp, sid, ps) = self.attach(target)?;
        let chooser = ps
            .data
            .lock()
            .unwrap()
            .file_chooser
            .take()
            .ok_or("no intercepted file chooser is open")?;
        let target_sid = chooser.session_id.as_deref().unwrap_or(&sid);
        cdp.call(
            Some(target_sid),
            "DOM.setFileInputFiles",
            json!({"backendNodeId": chooser.backend_node_id, "files": files}),
            T_CALL,
        )
        .map(|_| ())
    }

    fn inject_files(&self, target: &str, into: Option<&str>, files: &[String], drop: bool) -> Result<(), String> {
        use base64::Engine as _;
        const MAX_INJECT_BYTES: usize = 25 * 1024 * 1024;
        let mut total = 0usize;
        let mut payload = Vec::with_capacity(files.len());
        for path in files {
            let bytes = std::fs::read(path).map_err(|e| format!("read upload file '{path}': {e}"))?;
            total = total.saturating_add(bytes.len());
            if total > MAX_INJECT_BYTES {
                return Err(format!("paste_file/drop_file total size exceeds {} MB limit", MAX_INJECT_BYTES / (1024 * 1024)));
            }
            let name = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let mime = mime_for_path(path);
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            payload.push(json!({"name": name, "mime": mime, "b64": b64}));
        }
        let js_fn = r#"function(files, isDrop) {
            const el = (this && this.nodeType === 1) ? this : (document.activeElement || document.body);
            if (!el) return 'no target element';
            const dt = new DataTransfer();
            for (const f of files) {
                const bin = atob(f.b64);
                const bytes = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                dt.items.add(new File([bytes], f.name, { type: f.mime, lastModified: Date.now() }));
            }
            if (isDrop) {
                for (const t of ['dragenter', 'dragover', 'drop']) {
                    const ev = new DragEvent(t, { bubbles: true, cancelable: true, composed: true, dataTransfer: dt });
                    el.dispatchEvent(ev);
                }
            } else {
                if (typeof el.focus === 'function') { try { el.focus({ preventScroll: true }); } catch (e) {} }
                const ev = new ClipboardEvent('paste', { bubbles: true, cancelable: true, composed: true, clipboardData: dt });
                el.dispatchEvent(ev);
            }
            return 'ok';
        }"#;
        let (cdp, parent_sid, ps) = self.attach(target)?;
        if let Some(k) = into {
            self.hud_key(target, k, false, if drop { "перетаскивание файла" } else { "вставка файла" });
            let (frame_id, inner_key) = match parse_frame_key(k) {
                Some((fid, ik)) => (Some(fid), ik),
                None => (None, k),
            };
            let (sid, ctx) = match frame_id {
                Some(fid) => self.subframe_context(&cdp, &ps, fid)?,
                None => {
                    let c = self.context(&cdp, &parent_sid, &ps)?;
                    (parent_sid.clone(), c)
                }
            };
            let r = cdp.call(
                Some(&sid),
                "Runtime.evaluate",
                json!({"expression": format!("__cua.el({})", js_str(inner_key)), "contextId": ctx, "returnByValue": false}),
                T_CALL,
            )?;
            let iso_oid = r["result"]["objectId"].as_str().ok_or("target element is gone")?.to_string();
            let desc = cdp.call(Some(&sid), "DOM.describeNode", json!({"objectId": iso_oid}), T_CALL);
            let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": iso_oid}), Duration::from_secs(2));
            let bid = desc?["node"]["backendNodeId"].as_i64().ok_or("target element has no DOM node")?;
            let resolved = cdp.call(Some(&sid), "DOM.resolveNode", json!({"backendNodeId": bid}), T_CALL)?;
            let main_oid = resolved["object"]["objectId"].as_str().ok_or("could not resolve target in main world")?.to_string();
            let call_res = cdp.call(
                Some(&sid),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": main_oid,
                    "functionDeclaration": js_fn,
                    "arguments": [{"value": payload}, {"value": drop}],
                    "returnByValue": true
                }),
                T_CALL,
            );
            let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": main_oid}), Duration::from_secs(2));
            let out = call_res?;
            if let Some(ex) = out.get("exceptionDetails") {
                return Err(format!("file inject failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
            }
            if out["result"]["value"].as_str() != Some("ok") {
                return Err(format!("file inject failed: {}", out["result"]["value"]));
            }
            return Ok(());
        }
        let expr = format!("({js_fn}).call(null, {}, {})", Value::Array(payload), if drop { "true" } else { "false" });
        let out = cdp.call(Some(&parent_sid), "Runtime.evaluate", json!({"expression": expr, "returnByValue": true}), T_CALL)?;
        if let Some(ex) = out.get("exceptionDetails") {
            return Err(format!("file inject failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
        }
        if out["result"]["value"].as_str() != Some("ok") {
            return Err(format!("file inject failed: {}", out["result"]["value"]));
        }
        Ok(())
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

    /// CSS-pixel point (and optional element bounding box) for a pointer, scrolling the element into view.
    fn css_point(&self, target: &str, at: &Pointer) -> Result<(f64, f64, Option<Rect>), String> {
        let box_from = |r: &Value, ox: f64, oy: f64| -> Option<Rect> {
            let (rx, ry, rw, rh) = (r["rx"].as_f64()?, r["ry"].as_f64()?, r["rw"].as_f64()?, r["rh"].as_f64()?);
            (rw > 0.0 && rh > 0.0).then_some(Rect { x: ox + rx, y: oy + ry, w: rw, h: rh })
        };
        match at {
            Pointer::Pixel(x, y) => {
                let (cx, cy) = self.view(target)?.css(*x, *y);
                Ok((cx, cy, None))
            }
            Pointer::Key(k) => {
                if let Some((frame_id, inner)) = parse_frame_key(k) {
                    let (cdp, parent_sid, _) = self.attach(target)?;
                    self.scroll_subframe_into_view(&cdp, &parent_sid, frame_id);
                    let r = self.eval_subframe(target, frame_id, &format!("__cua.point({})", js_str(inner)), false, T_CALL)?;
                    if let Some(err) = r["err"].as_str() {
                        return Err(err.to_string());
                    }
                    let (ox, oy, _, _) = self.subframe_box(&cdp, &parent_sid, frame_id).ok_or("iframe is not visible")?;
                    return Ok((ox + r["x"].as_f64().unwrap_or(0.0), oy + r["y"].as_f64().unwrap_or(0.0), box_from(&r, ox, oy)));
                }
                let r = self.eval(target, &format!("__cua.point({})", js_str(k)), false, T_CALL)?;
                if let Some(err) = r["err"].as_str() {
                    if err == "covered" {
                        let by = r["by"].as_str().map(key_ref).unwrap_or_else(|| r["byText"].as_str().unwrap_or("").to_string());
                        return Err(format!("covered by {by}; close or act on that first"));
                    }
                    return Err(err.to_string());
                }
                Ok((r["x"].as_f64().unwrap_or(0.0), r["y"].as_f64().unwrap_or(0.0), box_from(&r, 0.0, 0.0)))
            }
        }
    }

    fn button_cdp(button: Button) -> (&'static str, i64) {
        match button {
            Button::Left => ("left", 1),
            Button::Right => ("right", 2),
            Button::Middle => ("middle", 4),
            Button::Back => ("back", 8),
            Button::Forward => ("forward", 16),
        }
    }

    /// Move the pointer to `to`; on live user tabs or stealth mode, interpolate a short curved pointer path
    /// from the last mouse position so hover/pointer-event listeners observe a continuous trajectory.
    fn glide_mouse(&self, target: &str, to: (f64, f64), mods: Mods) -> Result<(), String> {
        if !self.is_live() && !self.cfg.stealth {
            return self.mouse(target, "mouseMoved", to, ("none", 0, 0), mods);
        }
        let ps = self.page_state(target)?;
        let from = ps
            .data
            .lock()
            .unwrap()
            .last_mouse
            .unwrap_or(((to.0 - 48.0).max(4.0), (to.1 - 32.0).max(4.0)));
        let dx = to.0 - from.0;
        let dy = to.1 - from.1;
        let dist = dx.hypot(dy);
        if dist >= 4.0 {
            let steps = ((dist / 55.0).round() as usize).clamp(5, 9);
            let bend = (dist * 0.08).clamp(4.0, 22.0);
            let sign = if ((to.0 as i64) ^ (to.1 as i64)) & 1 == 0 { 1.0 } else { -1.0 };
            let nx = -dy / dist;
            let ny = dx / dist;
            let cx = (from.0 + to.0) * 0.5 + nx * bend * sign;
            let cy = (from.1 + to.1) * 0.5 + ny * bend * sign;
            for i in 1..steps {
                if ps.data.lock().unwrap().dialog.is_some() {
                    return Ok(());
                }
                let u = i as f64 / steps as f64;
                let t = 1.0 - (1.0 - u) * (1.0 - u);
                let omt = 1.0 - t;
                let ix = omt * omt * from.0 + 2.0 * omt * t * cx + t * t * to.0;
                let iy = omt * omt * from.1 + 2.0 * omt * t * cy + t * t * to.1;
                self.mouse(target, "mouseMoved", (ix, iy), ("none", 0, 0), mods)?;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.mouse(target, "mouseMoved", to, ("none", 0, 0), mods)
    }

    fn click(&self, target: &str, at: &Pointer, button: Button, count: u8, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, true, "клик", rect);
        let (b, bs) = Self::button_cdp(button);
        self.glide_mouse(target, (x, y), mods)?;
        let ps = self.page_state(target)?;
        for c in 1..=count as i64 {
            self.mouse(target, "mousePressed", (x, y), (b, bs, c), mods)?;
            if (self.is_live() || self.cfg.stealth) && ps.data.lock().unwrap().dialog.is_none() {
                let jitter = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos() as u64)
                    .unwrap_or(0))
                    % 25;
                std::thread::sleep(Duration::from_millis(38 + jitter));
            }
            self.mouse(target, "mouseReleased", (x, y), (b, 0, c), mods)?;
            if ps.data.lock().unwrap().dialog.is_some() {
                break;
            }
            if (self.is_live() || self.cfg.stealth) && c < count as i64 {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        Ok(())
    }

    fn drag(&self, target: &str, from: &Pointer, to: &Pointer, button: Button, mods: Mods, duration_ms: Option<u64>) -> Result<(), String> {
        let (x1, y1, rect1) = self.css_point(target, from)?;
        let (x2, y2, rect2) = self.css_point(target, to)?;
        self.hud_at(target, x1, y1, true, "перетаскивание", rect1);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        self.mouse(target, "mouseMoved", (x1, y1), ("none", 0, 0), mods)?;
        self.mouse(target, "mousePressed", (x1, y1), (b, bs, 1), mods)?;
        let (steps, pause_ms) = match duration_ms {
            Some(ms) => {
                let s = (ms / 12).clamp(10, 120) as i32;
                (s, (ms / s as u64).max(4))
            }
            None => (10, 6),
        };
        for i in 1..=steps {
            if ps.data.lock().unwrap().dialog.is_some() {
                return Ok(());
            }
            let t = i as f64 / steps as f64;
            let ix = x1 + (x2 - x1) * t;
            let iy = y1 + (y2 - y1) * t;
            std::thread::sleep(Duration::from_millis(pause_ms));
            self.mouse(target, "mouseMoved", (ix, iy), (b, bs, 0), mods)?;
        }
        self.hud_at(target, x2, y2, true, "перетаскивание", rect2);
        self.mouse(target, "mouseReleased", (x2, y2), (b, 0, 1), mods)
    }

    fn mouse_down(&self, target: &str, at: &Pointer, button: Button, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, true, "удержание", rect);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let held = {
            let mut d = ps.data.lock().unwrap();
            d.held_buttons |= bs;
            d.held_buttons
        };
        self.mouse(target, "mouseMoved", (x, y), ("none", held & !bs, 0), mods)?;
        self.mouse(target, "mousePressed", (x, y), (b, held, 1), mods)
    }

    fn mouse_up(&self, target: &str, at: &Pointer, button: Button, mods: Mods) -> Result<(), String> {
        let (x, y, rect) = self.css_point(target, at)?;
        self.hud_at(target, x, y, false, "отпускание", rect);
        let (b, bs) = Self::button_cdp(button);
        let ps = self.page_state(target)?;
        let held = {
            let mut d = ps.data.lock().unwrap();
            d.held_buttons &= !bs;
            d.held_buttons
        };
        self.mouse(target, "mouseMoved", (x, y), (b, held | bs, 0), mods)?;
        self.mouse(target, "mouseReleased", (x, y), (b, held, 1), mods)
    }

    fn key(&self, target: &str, chord: &Chord) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        if ps.data.lock().unwrap().dialog.is_some() {
            let accept = match chord.key.as_str() {
                "Enter" => true,
                "Escape" => false,
                _ => return Err("a page dialog is open; press Enter or Escape, or click OK/Cancel".into()),
            };
            return self.close_dialog(target, accept);
        }
        let held_mods = ps.data.lock().unwrap().held_mods;
        let mods = keys::modifiers(chord) | held_mods;
        let def = keys::key_def(chord);
        let mod_keys: [(bool, &str, &str, i32); 4] = [
            (chord.mods.ctrl, "Control", "ControlLeft", 17),
            (chord.mods.shift, "Shift", "ShiftLeft", 16),
            (chord.mods.alt, "Alt", "AltLeft", 18),
            (chord.mods.meta, "Meta", "MetaLeft", 91),
        ];
        let send = |p: Value| {
            cdp.call_unless(Some(&sid), "Input.dispatchKeyEvent", p, T_CALL, || ps.data.lock().unwrap().dialog.is_some()).map(|_| ())
        };
        for (on, k, c, vk) in mod_keys {
            if on {
                send(json!({"type": "rawKeyDown", "modifiers": mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        let mut down = json!({
            "type": if def.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk,
        });
        if def.location == 3 {
            down["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            down["location"] = Value::from(def.location);
        }
        if let Some(t) = &def.text {
            down["text"] = Value::from(t.clone());
            down["unmodifiedText"] = Value::from(t.clone());
        }
        send(down)?;
        let mut up = json!({"type": "keyUp", "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk});
        if def.location == 3 {
            up["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            up["location"] = Value::from(def.location);
        }
        send(up)?;
        for (on, k, c, vk) in mod_keys.iter().rev() {
            if *on {
                send(json!({"type": "keyUp", "modifiers": held_mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        Ok(())
    }

    fn key_down(&self, target: &str, chord: &Chord) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let def = keys::key_def(chord);
        let self_bit = keys::modifier_bit(&chord.key);
        let mods = {
            let mut d = ps.data.lock().unwrap();
            d.held_mods |= keys::modifiers(chord) | self_bit;
            d.held_mods
        };
        let send = |p: Value| {
            cdp.call_unless(Some(&sid), "Input.dispatchKeyEvent", p, T_CALL, || ps.data.lock().unwrap().dialog.is_some()).map(|_| ())
        };
        let mod_keys: [(bool, &str, &str, i32); 4] = [
            (chord.mods.ctrl, "Control", "ControlLeft", 17),
            (chord.mods.shift, "Shift", "ShiftLeft", 16),
            (chord.mods.alt, "Alt", "AltLeft", 18),
            (chord.mods.meta, "Meta", "MetaLeft", 91),
        ];
        for (on, k, c, vk) in mod_keys {
            if on {
                send(json!({"type": "rawKeyDown", "modifiers": mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        let mut down = json!({
            "type": if def.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk,
        });
        if def.location == 3 {
            down["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            down["location"] = Value::from(def.location);
        }
        if let Some(t) = &def.text {
            down["text"] = Value::from(t.clone());
            down["unmodifiedText"] = Value::from(t.clone());
        }
        send(down)
    }

    fn key_up(&self, target: &str, chord: &Chord) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let def = keys::key_def(chord);
        let self_bit = keys::modifier_bit(&chord.key);
        let clear_mask = keys::modifiers(chord) | self_bit;
        let mods = {
            let mut d = ps.data.lock().unwrap();
            d.held_mods &= !clear_mask;
            d.held_mods
        };
        let send = |p: Value| {
            cdp.call_unless(Some(&sid), "Input.dispatchKeyEvent", p, T_CALL, || ps.data.lock().unwrap().dialog.is_some()).map(|_| ())
        };
        let mut up = json!({"type": "keyUp", "modifiers": mods, "key": def.key, "code": def.code, "windowsVirtualKeyCode": def.vk});
        if def.location == 3 {
            up["isKeypad"] = Value::from(true);
        } else if def.location != 0 {
            up["location"] = Value::from(def.location);
        }
        send(up)?;
        let mod_keys: [(bool, &str, &str, i32); 4] = [
            (chord.mods.ctrl, "Control", "ControlLeft", 17),
            (chord.mods.shift, "Shift", "ShiftLeft", 16),
            (chord.mods.alt, "Alt", "AltLeft", 18),
            (chord.mods.meta, "Meta", "MetaLeft", 91),
        ];
        for (on, k, c, vk) in mod_keys.iter().rev() {
            if *on {
                send(json!({"type": "keyUp", "modifiers": mods, "key": k, "code": c, "windowsVirtualKeyCode": vk, "location": 1}))?;
            }
        }
        Ok(())
    }

    fn type_keystrokes(&self, cdp: &Cdp, sid: &str, text: &str) -> Result<(), String> {
        for ch in text.chars() {
            match ch {
                '\n' => {
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r", "unmodifiedText": "\r"}), T_CALL)?;
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13}), T_CALL)?;
                }
                '\r' => {}
                '\t' => {
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "rawKeyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}), T_CALL)?;
                    cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}), T_CALL)?;
                }
                _ => {
                    let s = ch.to_string();
                    if let Some((code, vk, shifted)) = keys::ascii_char_def(ch) {
                        let mods = if shifted { 8 } else { 0 };
                        cdp.call(
                            Some(sid),
                            "Input.dispatchKeyEvent",
                            json!({"type": "keyDown", "modifiers": mods, "key": s, "code": code, "windowsVirtualKeyCode": vk, "text": s, "unmodifiedText": s}),
                            T_CALL,
                        )?;
                        cdp.call(
                            Some(sid),
                            "Input.dispatchKeyEvent",
                            json!({"type": "keyUp", "modifiers": mods, "key": s, "code": code, "windowsVirtualKeyCode": vk}),
                            T_CALL,
                        )?;
                    } else {
                        cdp.call(
                            Some(sid),
                            "Input.dispatchKeyEvent",
                            json!({"type": "keyDown", "key": s, "text": s, "unmodifiedText": s}),
                            T_CALL,
                        )?;
                        cdp.call(Some(sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": s}), T_CALL)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn close_dialog(&self, target: &str, accept: bool) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let prompt = ps.data.lock().unwrap().prompt_text.clone();
        let mut p = json!({"accept": accept});
        if let Some(t) = prompt {
            p["promptText"] = Value::from(t);
        }
        cdp.call(Some(&sid), "Page.handleJavaScriptDialog", p, T_CALL)?;
        ps.wait_until(Instant::now() + Duration::from_secs(2), |d| d.dialog.is_none());
        Ok(())
    }

    fn navigate(&self, target: &str, url: &str) -> Result<(), String> {
        let (cdp, sid, ps) = self.attach(target)?;
        let (loads, dom_loads, prev_url) = {
            let d = ps.data.lock().unwrap();
            (d.loads, d.dom_loads, d.url.clone())
        };
        let cmd = url.trim().to_ascii_lowercase();
        let wait_nav = |cdp_loads: u64, cdp_dom: u64, allow_spa: bool| {
            ps.wait_until(Instant::now() + NAV_TIMEOUT, |d| {
                d.loads > cdp_loads || d.dom_loads > cdp_dom || (allow_spa && d.url != prev_url) || d.closed
            });
            let need_load = {
                let d = ps.data.lock().unwrap();
                d.loads == cdp_loads && !d.closed
            };
            if need_load {
                ps.wait_until(Instant::now() + Duration::from_millis(400), |d| d.loads > cdp_loads || d.closed);
            }
        };
        if cmd == "reload" {
            cdp.call(Some(&sid), "Page.reload", json!({}), NAV_TIMEOUT)?;
            wait_nav(loads, dom_loads, false);
            return Ok(());
        }
        if cmd == "back" || cmd == "forward" {
            let h = cdp.call(Some(&sid), "Page.getNavigationHistory", json!({}), T_CALL)?;
            let idx = h["currentIndex"].as_i64().ok_or("no navigation history")?;
            let entries = h["entries"].as_array().ok_or("no navigation history entries")?;
            let want = if cmd == "back" { idx - 1 } else { idx + 1 };
            if want < 0 || (want as usize) >= entries.len() {
                return Err(format!("no {cmd} history entry"));
            }
            let entry_id = entries[want as usize]["id"].as_i64().ok_or("bad history entry id")?;
            cdp.call(Some(&sid), "Page.navigateToHistoryEntry", json!({"entryId": entry_id}), NAV_TIMEOUT)?;
            wait_nav(loads, dom_loads, true);
            return Ok(());
        }
        let r = cdp.call(Some(&sid), "Page.navigate", json!({"url": normalize_url(url)}), NAV_TIMEOUT)?;
        if let Some(e) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("navigation failed: {e}"));
        }
        if r.get("loaderId").is_some() {
            // Wake as soon as the DOM is parsed (`domContentEventFired`) or full load finishes,
            // then give `loadEventFired` at most 400ms grace so slow third-party images/analytics
            // never block navigation for 5-7s; `settle()` handles SPA hydration afterwards.
            wait_nav(loads, dom_loads, false);
        }
        Ok(())
    }

    /// Discover closed Shadow DOM roots via CDP `DOM.getDocument(pierce: true)` once per page load
    /// epoch and register them into `window.__cua` so `snap`/`text`/`point`/`click`/`type` pierce
    /// closed shadow trees transparently without hurting incremental `observe` latency.
    fn sync_closed_shadows(&self, target: &str, force: bool) {
        let Ok((cdp, sid, ps)) = self.attach(target) else { return };
        let epoch = {
            let d = ps.data.lock().unwrap();
            let ep = (d.loads, d.dom_loads, d.contexts_epoch);
            if !force && d.shadow_synced == Some(ep) {
                return;
            }
            ep
        };
        let Ok(ctx) = self.context(&cdp, &sid, &ps) else { return };
        let Ok(doc) = cdp.call(Some(&sid), "DOM.getDocument", json!({"depth": -1, "pierce": true}), Duration::from_secs(2)) else {
            return;
        };
        let mut closed_ids = Vec::new();
        collect_closed_shadow_roots(&doc["root"], &mut closed_ids);
        for bid in closed_ids {
            if let Ok(resolved) = cdp.call(
                Some(&sid),
                "DOM.resolveNode",
                json!({"backendNodeId": bid, "executionContextId": ctx}),
                Duration::from_secs(1),
            ) && let Some(oid) = resolved["object"]["objectId"].as_str()
            {
                let _ = cdp.call(
                    Some(&sid),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": oid,
                        "functionDeclaration": "function() { if (window.__cua) window.__cua.addShadowRoot(this); }",
                        "returnByValue": true
                    }),
                    Duration::from_secs(1),
                );
                let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": oid}), Duration::from_secs(1));
            }
        }
        ps.data.lock().unwrap().shadow_synced = Some(epoch);
    }

    fn dialog_snapshot(&self, ps: &PageState) -> Option<RawSnapshot> {
        let d = ps.data.lock().unwrap();
        let dlg = d.dialog.clone()?;
        let mut els = vec![RawElement {
            key: "__dlg_ok".into(),
            role: Role::Button,
            name: format!("OK ({}: {})", dlg.kind, dlg.message),
            value: None,
            flags: Flags::default(),
            rect: Rect::default(),
            locator: None,
        }];
        if dlg.kind != "alert" {
            els.push(RawElement { key: "__dlg_cancel".into(), role: Role::Button, name: "Cancel".into(), value: None, flags: Flags::default(), rect: Rect::default(), locator: None });
        }
        if dlg.kind == "prompt" {
            els.push(RawElement {
                key: "__dlg_input".into(),
                role: Role::Input,
                name: "prompt".into(),
                value: Some(d.prompt_text.clone().unwrap_or(dlg.default_prompt.clone())),
                flags: Flags::default(),
                rect: Rect::default(),
                locator: None,
            });
        }
        Some(RawSnapshot { title: d.title.clone(), location: d.url.clone(), elements: els, offscreen: 0, scale: 1.0 })
    }

    fn cond_js(&self, c: &DCond) -> String {
        let v = match c {
            DCond::Text(t) => json!({"k": "text", "v": t}),
            DCond::NoText(t) => json!({"k": "notext", "v": t}),
            DCond::Url(t) => json!({"k": "url", "v": t}),
            DCond::Title(t) => json!({"k": "title", "v": t}),
            DCond::Exists(k) => json!({"k": "exists", "key": k}),
            DCond::Gone(k) => json!({"k": "gone", "key": k}),
            DCond::Value(k, v) => json!({"k": "value", "key": k, "v": v}),
            DCond::Changed(fp) => json!({"k": "changed", "v": fp.split('|').next().unwrap_or(fp.as_str())}),
        };
        v.to_string()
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

fn has_attr(node: &Value, name: &str) -> bool {
    let Some(attrs) = node["attributes"].as_array() else { return false };
    let mut i = 0;
    while i + 1 < attrs.len() {
        if attrs[i].as_str() == Some(name) {
            return true;
        }
        i += 2;
    }
    false
}

/// Recursively collect `backendNodeId` of every closed ShadowRoot in a `DOM.getDocument(pierce: true)`
/// tree, skipping cua-mcp's own `[data-cua-overlay]` closed shadow root.
fn collect_closed_shadow_roots(node: &Value, out: &mut Vec<i64>) {
    if has_attr(node, "data-cua-overlay") {
        return;
    }
    if let Some(roots) = node["shadowRoots"].as_array() {
        for sr in roots {
            if sr["shadowRootType"].as_str() == Some("closed")
                && let Some(bid) = sr["backendNodeId"].as_i64()
            {
                out.push(bid);
            }
            collect_closed_shadow_roots(sr, out);
        }
    }
    if let Some(children) = node["children"].as_array() {
        for ch in children {
            collect_closed_shadow_roots(ch, out);
        }
    }
    if let Some(doc) = node.get("contentDocument")
        && doc.is_object()
    {
        collect_closed_shadow_roots(doc, out);
    }
}

fn mime_for_path(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("txt" | "log") => "text/plain",
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Parse and strictly validate local file paths for `<input type="file">` upload:
/// requires absolute, non-UNC, existing regular files outside cua-mcp's own data directory.
pub(crate) fn parse_upload_paths(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("file upload needs at least one absolute local file path".into());
    }
    let single_is_valid_file = !trimmed.starts_with(r"\\")
        && !trimmed.starts_with("//")
        && Path::new(trimmed).is_absolute()
        && std::fs::metadata(trimmed).is_ok_and(|m| m.is_file());
    let candidates: Vec<&str> = if single_is_valid_file {
        vec![trimmed]
    } else if trimmed.contains('\n') {
        trimmed.lines().map(str::trim).filter(|s| !s.is_empty()).collect()
    } else if trimmed.contains(';') {
        trimmed.split(';').map(str::trim).filter(|s| !s.is_empty()).collect()
    } else {
        vec![trimmed]
    };
    if candidates.is_empty() {
        return Err("file upload needs at least one absolute local file path".into());
    }
    let data_root = std::fs::canonicalize(crate::config::data_dir_path()).ok();
    let mut out = Vec::with_capacity(candidates.len());
    for c in candidates {
        if c.starts_with(r"\\") || c.starts_with("//") {
            return Err(format!("UNC/network paths cannot be uploaded: {c}"));
        }
        let p = Path::new(c);
        if !p.is_absolute() {
            return Err(format!("upload path must be an absolute local file path: {c}"));
        }
        let meta = std::fs::metadata(p).map_err(|_| format!("upload file not found: {c}"))?;
        if !meta.is_file() {
            return Err(format!("upload path must be a regular file, not a directory: {c}"));
        }
        let abs = std::fs::canonicalize(p).map_err(|e| format!("upload file invalid ({c}): {e}"))?;
        let s = abs.to_string_lossy();
        if s.starts_with(r"\\?\UNC\") || s.starts_with(r"\\?\unc\") {
            return Err(format!("UNC/network paths cannot be uploaded: {c}"));
        }
        if let Some(root) = &data_root
            && abs.starts_with(root)
        {
            return Err("refused to upload a file inside cua-mcp's own data directory".into());
        }
        let lower = s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase();
        const BLOCKED_SEGMENTS: &[&str] = &[
            r"\.ssh\",
            r"\.aws\",
            r"\.gnupg\",
            r"\.kube\",
            r"\google\chrome\user data\",
            r"\microsoft\edge\user data\",
            r"\bravesoftware\brave-browser\user data\",
        ];
        if BLOCKED_SEGMENTS.iter().any(|seg| lower.contains(seg)) {
            return Err(format!("refused to upload a file from a protected credential/browser-profile directory: {c}"));
        }
        // Strip Windows extended-length `\\?\` prefix so Chrome accepts the path cleanly.
        out.push(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    }
    Ok(out)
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
        let cdp = self.cdp()?;
        let r = cdp.call(None, "Target.getTargets", json!({}), T_CALL)?;
        let keep = self.keepalive();
        let hidden_mirrors: HashSet<String> = self.mirrors.lock().unwrap().clone();
        let f = filter.map(str::to_lowercase);
        Ok(r["targetInfos"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t["type"] == "page")
            .filter(|t| t["targetId"].as_str() != keep.as_deref())
            .filter(|t| t["targetId"].as_str().is_none_or(|id| !hidden_mirrors.contains(id)))
            .filter(|t| !t["url"].as_str().unwrap_or("").starts_with("devtools://"))
            .map(|t| TargetInfo {
                kind: self.kind(),
                handle: t["targetId"].as_str().unwrap_or("").to_string(),
                title: t["title"].as_str().unwrap_or("").to_string(),
                app: t["url"].as_str().unwrap_or("").to_string(),
            })
            .filter(|t| f.as_ref().is_none_or(|f| t.title.to_lowercase().contains(f) || t.app.to_lowercase().contains(f)))
            .collect())
    }

    fn open_url(&self, url: &str) -> Result<TargetInfo, String> {
        self.open_url_in_group(url, None)
    }

    fn open_url_in_group(&self, url: &str, group: Option<&str>) -> Result<TargetInfo, String> {
        let cdp = self.cdp()?;
        struct TargetGuard<'a> {
            driver: &'a WebDriver,
            cdp: &'a Cdp,
            tid: Option<String>,
        }
        impl Drop for TargetGuard<'_> {
            fn drop(&mut self) {
                if let Some(tid) = self.tid.take() {
                    self.driver.opened.lock().unwrap().remove(&tid);
                    self.driver.sessions.lock().unwrap().remove(&tid);
                    let _ = self.cdp.call(None, "Target.closeTarget", json!({"targetId": tid}), Duration::from_secs(2));
                }
            }
        }
        if self.is_live() {
            // Open an inactive background tab inside the user's existing browser window (no new
            // window, no focus steal). `Page.captureScreenshot` with `fromSurface: true` renders
            // inactive tabs directly while the browser window is not minimized.
            let mut params = json!({"url": "about:blank", "background": true});
            if matches!(self.mode, WebMode::LiveBridge)
                && let Some(g) = group
            {
                params["cuaGroup"] = Value::from(g);
            }
            let r = cdp.call(None, "Target.createTarget", params, T_CALL)?;
            let tid = r["targetId"].as_str().ok_or("createTarget: no id")?.to_string();
            let mut guard = TargetGuard { driver: self, cdp: &cdp, tid: Some(tid.clone()) };
            self.opened.lock().unwrap().insert(tid.clone());
            self.attach(&tid)?;
            self.navigate(&tid, url)?;
            let ps = self.page_state(&tid)?;
            let d = ps.data.lock().unwrap();
            let info = TargetInfo { kind: Kind::User, handle: tid, title: d.title.clone(), app: d.url.clone() };
            guard.tid = None;
            return Ok(info);
        }
        let mut p = json!({"url": "about:blank", "newWindow": true, "background": true});
        if let Some((_, ChromeMode::Parked)) = self.chrome_pid() {
            p["left"] = Value::from(crate::win::PARK_X);
            p["top"] = Value::from(crate::win::PARK_Y);
            p["width"] = Value::from(1280);
            p["height"] = Value::from(900);
        }
        let r = cdp.call(None, "Target.createTarget", p, T_CALL)?;
        let tid = r["targetId"].as_str().ok_or("createTarget: no id")?.to_string();
        let mut guard = TargetGuard { driver: self, cdp: &cdp, tid: Some(tid.clone()) };
        if let Some((pid, ChromeMode::Parked)) = self.chrome_pid() {
            park_browser_windows(pid);
        }
        self.attach(&tid)?;
        self.navigate(&tid, url)?;
        let ps = self.page_state(&tid)?;
        let d = ps.data.lock().unwrap();
        let info = TargetInfo { kind: Kind::Tab, handle: tid, title: d.title.clone(), app: d.url.clone() };
        guard.tid = None;
        Ok(info)
    }

    fn assign_tab_group(&self, handle: &str, group: &str, move_tab: bool) {
        if !matches!(self.mode, WebMode::LiveBridge) {
            return;
        }
        if let Ok(cdp) = self.cdp() {
            let _ = cdp.send_pipelined(
                None,
                "Cua.setTabGroup",
                json!({"targetId": handle, "group": group, "move": move_tab}),
            );
        }
    }

    fn close(&self, handle: &str) -> Result<(), String> {
        if self.is_live() && !self.opened.lock().unwrap().contains(handle) {
            return Err("this is one of your own tabs; cua-mcp closes only the tabs it opened".into());
        }
        let cdp = self.cdp()?;
        cdp.call(None, "Target.closeTarget", json!({"targetId": handle}), T_CALL)?;
        self.sessions.lock().unwrap().remove(handle);
        self.opened.lock().unwrap().remove(handle);
        Ok(())
    }

    fn snapshot(&self, handle: &str, all: bool) -> Result<RawSnapshot, String> {
        let ps = self.page_state(handle)?;
        if let Some(s) = self.dialog_snapshot(&ps) {
            return Ok(s);
        }
        self.sync_closed_shadows(handle, all);
        let v = self.eval(handle, &format!("__cua.snap({all})"), false, T_CALL)?;
        let view = View::from_page(&v);
        let dpr = view.map_or(1.0, |w| w.dpr);
        let mut elements = Vec::new();
        for e in v["els"].as_array().cloned().unwrap_or_default() {
            let a = e.as_array().cloned().unwrap_or_default();
            if a.len() < 9 {
                continue;
            }
            let num = |i: usize| a[i].as_f64().unwrap_or(0.0) * dpr;
            elements.push(RawElement {
                key: a[0].as_str().unwrap_or("").to_string(),
                role: Role::from_code(a[1].as_str().unwrap_or("")),
                name: a[2].as_str().unwrap_or("").to_string(),
                value: a[3].as_str().map(str::to_string),
                flags: Flags::from_names(a[4].as_array().map(|f| f.iter().filter_map(Value::as_str).collect::<Vec<_>>()).unwrap_or_default()),
                rect: Rect { x: num(5), y: num(6), w: num(7), h: num(8) },
                locator: None,
            });
        }
        let title = v["t"].as_str().unwrap_or("").to_string();
        let url = v["u"].as_str().unwrap_or("").to_string();
        let mut offscreen = v["off"].as_u64().unwrap_or(0) as u32;
        let (cdp, parent_sid, _) = self.attach(handle)?;
        self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
        let mut subframe_ids: Vec<String> = {
            let mut d = ps.data.lock().unwrap();
            d.title = title.clone();
            d.url = url.clone();
            d.subframes.keys().cloned().collect()
        };
        subframe_ids.sort();
        for frame_id in subframe_ids {
            let Some((ox, oy, ow, oh)) = self.subframe_box(&cdp, &parent_sid, &frame_id) else { continue };
            if ow <= 0.0 || oh <= 0.0 {
                continue;
            }
            let Ok(sv) = self.eval_subframe(handle, &frame_id, &format!("__cua.snap({all})"), false, Duration::from_secs(3)) else {
                continue;
            };
            offscreen += sv["off"].as_u64().unwrap_or(0) as u32;
            for e in sv["els"].as_array().cloned().unwrap_or_default() {
                let a = e.as_array().cloned().unwrap_or_default();
                if a.len() < 9 {
                    continue;
                }
                let inner_k = a[0].as_str().unwrap_or("");
                if inner_k.is_empty() {
                    continue;
                }
                let num = |i: usize| a[i].as_f64().unwrap_or(0.0);
                let (ex, ey, ew, eh) = (num(5) + ox, num(6) + oy, num(7), num(8));
                if !all
                    && let Some(vw) = view
                    && (ex + ew <= 0.0 || ey + eh <= 0.0 || ex >= vw.vw || ey >= vw.vh)
                {
                    offscreen += 1;
                    continue;
                }
                elements.push(RawElement {
                    key: format!("f:{frame_id}:{inner_k}"),
                    role: Role::from_code(a[1].as_str().unwrap_or("")),
                    name: a[2].as_str().unwrap_or("").to_string(),
                    value: a[3].as_str().map(str::to_string),
                    flags: Flags::from_names(a[4].as_array().map(|f| f.iter().filter_map(Value::as_str).collect::<Vec<_>>()).unwrap_or_default()),
                    rect: Rect { x: ex * dpr, y: ey * dpr, w: ew * dpr, h: eh * dpr },
                    locator: None,
                });
            }
        }
        Ok(RawSnapshot { title, location: url, elements, offscreen, scale: dpr })
    }

    fn text(&self, handle: &str) -> Result<String, String> {
        let mut out = self.eval(handle, "__cua.text()", false, T_CALL)?.as_str().unwrap_or("").to_string();
        let subframe_ids: Vec<String> = self.page_state(handle).ok().map(|ps| ps.data.lock().unwrap().subframes.keys().cloned().collect()).unwrap_or_default();
        for frame_id in subframe_ids {
            if let Ok(v) = self.eval_subframe(handle, &frame_id, "__cua.text()", false, Duration::from_secs(2))
                && let Some(t) = v.as_str().map(str::trim).filter(|t| !t.is_empty())
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        Ok(out)
    }

    fn perform(&self, handle: &str, action: &DAction) -> Result<(), String> {
        let ps = self.page_state(handle)?;
        let dialog_open = ps.data.lock().unwrap().dialog.is_some();
        if dialog_open {
            return match action {
                DAction::Click { at: Pointer::Key(k), .. } if k == "__dlg_ok" => self.close_dialog(handle, true),
                DAction::Click { at: Pointer::Key(k), .. } if k == "__dlg_cancel" => self.close_dialog(handle, false),
                DAction::Type { into: Some(k), text, .. } if k == "__dlg_input" => {
                    ps.data.lock().unwrap().prompt_text = Some(text.clone());
                    Ok(())
                }
                DAction::Key { chord } => self.key(handle, chord),
                _ => Err("a page dialog is open; click its OK or Cancel element first".into()),
            };
        }
        match action {
            DAction::Click { at, button, count, mods } => self.click(handle, at, *button, *count, *mods),
            DAction::Hover { at } => {
                let (x, y, rect) = self.css_point(handle, at)?;
                self.hud_at(handle, x, y, false, "наведение", rect);
                let held = ps.data.lock().unwrap().held_buttons;
                let btn = if held & 1 != 0 {
                    "left"
                } else if held & 2 != 0 {
                    "right"
                } else if held & 4 != 0 {
                    "middle"
                } else if held & 8 != 0 {
                    "back"
                } else if held & 16 != 0 {
                    "forward"
                } else {
                    "none"
                };
                self.mouse(handle, "mouseMoved", (x, y), (btn, held, 0), Mods::default())
            }
            DAction::Drag { from, to, button, mods, duration_ms } => self.drag(handle, from, to, *button, *mods, *duration_ms),
            DAction::MouseDown { at, button, mods } => self.mouse_down(handle, at, *button, *mods),
            DAction::MouseUp { at, button, mods } => self.mouse_up(handle, at, *button, *mods),
            DAction::InjectFile { into, files, drop } => self.inject_files(handle, into.as_deref(), files, *drop),
            DAction::Type { into, text, keystrokes } => {
                let mut target_frame: Option<String> = None;
                let mut inner_key: Option<String> = None;
                if let Some(k) = into {
                    self.hud_key(handle, k, false, "ввод");
                    let (fid, ik) = match parse_frame_key(k) {
                        Some((f, i)) => (Some(f.to_string()), i.to_string()),
                        None => (None, k.clone()),
                    };
                    let eval_focus = |fid: Option<&str>, ik: &str| match fid {
                        Some(f) => self.eval_subframe(handle, f, &format!("__cua.focus({}, true)", js_str(ik)), false, T_CALL),
                        None => self.eval(handle, &format!("__cua.focus({}, true)", js_str(ik)), false, T_CALL),
                    };
                    let r = eval_focus(fid.as_deref(), &ik)?;
                    match r.as_str() {
                        Some("ok") => {}
                        Some("select") => return self.perform(handle, &DAction::Select { key: k.clone(), option: text.clone() }),
                        Some("file") => return self.set_files(handle, fid.as_deref(), &ik, text),
                        _ => {
                            // Not focusable through script: click it instead. Text never goes to
                            // whatever else has the focus.
                            self.click(handle, &Pointer::Key(k.clone()), Button::Left, 1, Mods::default())?;
                            if ps.wait_until(Instant::now() + Duration::from_millis(150), |d| d.file_chooser.is_some()) {
                                return Err("clicking this element opened an intercepted file chooser; send op=\"type\" without id/name with the absolute file path so upload confirmation can run".into());
                            }
                            let r = eval_focus(fid.as_deref(), &ik)?;
                            if r.as_str() == Some("file") {
                                return self.set_files(handle, fid.as_deref(), &ik, text);
                            }
                            if r.as_str() != Some("ok") {
                                return Err(format!(
                                    "this element does not take typed text ({}); nothing was typed. To type where a click puts the cursor, click it, then type without a name",
                                    r.as_str().unwrap_or("?")
                                ));
                            }
                        }
                    }
                    target_frame = fid;
                    inner_key = Some(ik);
                } else if ps.data.lock().unwrap().file_chooser.is_some() {
                    return self.set_files_via_chooser(handle, text);
                }
                let (cdp, parent_sid, ps) = self.attach(handle)?;
                let input_sid = match target_frame.as_deref() {
                    Some(fid) => ps
                        .data
                        .lock()
                        .unwrap()
                        .subframes
                        .get(fid)
                        .map(|sf| sf.session_id.clone())
                        .unwrap_or_else(|| parent_sid.clone()),
                    None => parent_sid,
                };
                if text.is_empty() {
                    cdp.call(Some(&input_sid), "Input.dispatchKeyEvent", json!({"type": "rawKeyDown", "key": "Delete", "code": "Delete", "windowsVirtualKeyCode": 46}), T_CALL)?;
                    cdp.call(Some(&input_sid), "Input.dispatchKeyEvent", json!({"type": "keyUp", "key": "Delete", "code": "Delete", "windowsVirtualKeyCode": 46}), T_CALL)?;
                } else if *keystrokes {
                    self.type_keystrokes(&cdp, &input_sid, text)?;
                } else {
                    cdp.call(Some(&input_sid), "Input.insertText", json!({"text": text}), T_CALL)?;
                }
                if let Some(ik) = inner_key {
                    let now = match target_frame.as_deref() {
                        Some(fid) => self.eval_subframe(handle, fid, &format!("__cua.valueNow({})", js_str(&ik)), false, T_CALL)?,
                        None => self.eval(handle, &format!("__cua.valueNow({})", js_str(&ik)), false, T_CALL)?,
                    };
                    if now.as_str() == Some("") && !text.is_empty() {
                        let r = match target_frame.as_deref() {
                            Some(fid) => self.eval_subframe(handle, fid, &format!("__cua.setValue({}, {})", js_str(&ik), js_str(text)), false, T_CALL)?,
                            None => self.eval(handle, &format!("__cua.setValue({}, {})", js_str(&ik), js_str(text)), false, T_CALL)?,
                        };
                        if r.as_str() != Some("ok") {
                            return Err(format!("the field did not take the text ({})", r.as_str().unwrap_or("?")));
                        }
                    }
                }
                Ok(())
            }
            DAction::Key { chord } => self.key(handle, chord),
            DAction::KeyDown { chord } => self.key_down(handle, chord),
            DAction::KeyUp { chord } => self.key_up(handle, chord),
            DAction::ScrollTo { key } => {
                let r = match parse_frame_key(key) {
                    Some((fid, ik)) => {
                        let (cdp, parent_sid, _) = self.attach(handle)?;
                        self.scroll_subframe_into_view(&cdp, &parent_sid, fid);
                        self.eval_subframe(handle, fid, &format!("__cua.point({})", js_str(ik)), false, T_CALL)?
                    }
                    None => self.eval(handle, &format!("__cua.point({})", js_str(key)), false, T_CALL)?,
                };
                self.hud_key(handle, key, false, "прокрутка");
                match r["err"].as_str() {
                    Some("covered") | None => Ok(()),
                    Some(e) => Err(e.to_string()),
                }
            }
            DAction::Wheel { at, dx, dy, mods } => {
                let v = self.view(handle)?;
                let (wx, wy) = match at {
                    Some(p) => {
                        let (x, y, _) = self.css_point(handle, p)?;
                        (x, y)
                    }
                    None => (v.vw / 2.0, v.vh / 2.0),
                };
                let (cdx, cdy) = v.css(*dx, *dy);
                self.hud_at(handle, wx, wy, false, "прокрутка", None);
                let (cdp, sid, ps) = self.attach(handle)?;
                let mask = keys::mod_mask(*mods) | ps.data.lock().unwrap().held_mods;
                let mut p = json!({"type": "mouseWheel", "x": wx, "y": wy, "deltaX": cdx, "deltaY": cdy});
                if mask != 0 {
                    p["modifiers"] = Value::from(mask);
                }
                cdp.call(Some(&sid), "Input.dispatchMouseEvent", p, T_CALL)?;
                Ok(())
            }
            DAction::Select { key, option } => {
                self.hud_key(handle, key, false, "выбор");
                let r = match parse_frame_key(key) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &format!("__cua.select({}, {})", js_str(ik), js_str(option)), false, T_CALL)?,
                    None => self.eval(handle, &format!("__cua.select({}, {})", js_str(key), js_str(option)), false, T_CALL)?,
                };
                match r.as_str() {
                    Some("ok") => Ok(()),
                    Some("custom") => {
                        self.click(handle, &Pointer::Key(key.clone()), Button::Left, 1, Mods::default())?;
                        self.settle(handle, Duration::from_millis(800));
                        let opt = match parse_frame_key(key) {
                            Some((fid, _)) => self
                                .eval_subframe(handle, fid, &format!("__cua.findOption({})", js_str(option)), false, T_CALL)?
                                .as_str()
                                .map(|ik| format!("f:{fid}:{ik}")),
                            None => self.eval(handle, &format!("__cua.findOption({})", js_str(option)), false, T_CALL)?.as_str().map(str::to_string),
                        };
                        let k = opt.ok_or_else(|| format!("no visible option \"{option}\" after opening the list"))?;
                        self.click(handle, &Pointer::Key(k), Button::Left, 1, Mods::default())
                    }
                    Some(other) => Err(other.to_string()),
                    None => Err("select failed".into()),
                }
            }
            DAction::Navigate { url } => self.navigate(handle, url),
        }
    }

    fn wait(&self, handle: &str, cond: &DCond, timeout: Duration) -> Result<bool, String> {
        let ps = self.page_state(handle)?;
        let deadline = Instant::now() + timeout;
        if let DCond::Url(u) = cond
            && ps.data.lock().unwrap().url.contains(u.as_str()) {
                return Ok(true);
            }
        if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
            return Ok(match cond {
                DCond::Text(t) => d.message.to_lowercase().contains(&t.to_lowercase()),
                DCond::Changed(_) => true,
                _ => false,
            });
        }
        // Element conditions targeting a cross-origin OOPIF run directly inside that iframe.
        let subframe_cond = match cond {
            DCond::Exists(k) => parse_frame_key(k).map(|(f, i)| (f.to_string(), json!({"k": "exists", "key": i}).to_string())),
            DCond::Gone(k) => parse_frame_key(k).map(|(f, i)| (f.to_string(), json!({"k": "gone", "key": i}).to_string())),
            DCond::Value(k, v) => parse_frame_key(k).map(|(f, i)| (f.to_string(), json!({"k": "value", "key": i, "v": v}).to_string())),
            _ => None,
        };
        if let Some((fid, sc)) = subframe_cond {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let expr = if left.is_zero() { format!("__cua.check({sc})") } else { format!("__cua.wait({sc}, {})", left.as_millis()) };
                match self.eval_subframe(handle, &fid, &expr, !left.is_zero(), left + Duration::from_secs(1)) {
                    Ok(v) if v.as_bool() == Some(true) => return Ok(true),
                    Ok(_) if Instant::now() >= deadline => return Ok(false),
                    Ok(_) => {}
                    Err(e) if matches!(cond, DCond::Gone(_)) && (e.contains("iframe is gone") || e.contains(cdp::TAB_CLOSED)) => {
                        return Ok(true);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let subframe_has_text = |want: &str| -> bool {
            let ids: Vec<String> = ps.data.lock().unwrap().subframes.keys().cloned().collect();
            ids.iter().any(|fid| {
                self.eval_subframe(handle, fid, "__cua.text()", false, Duration::from_secs(1))
                    .ok()
                    .and_then(|v| v.as_str().map(|t| t.to_lowercase().contains(want)))
                    .unwrap_or(false)
            })
        };
        let c = self.cond_js(cond);
        loop {
            match cond {
                DCond::Text(needle) if subframe_has_text(&needle.to_lowercase()) => return Ok(true),
                DCond::Changed(fp) if self.fingerprint(handle).is_ok_and(|cur| cur != *fp) => return Ok(true),
                _ => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let has_subframes = !ps.data.lock().unwrap().subframes.is_empty();
            let slice = match cond {
                // Always slice Text (a dynamically mounted OOPIF can appear mid-wait).
                DCond::Text(_) => left.min(Duration::from_millis(250)),
                DCond::Changed(fp) if has_subframes || fp.contains('|') => left.min(Duration::from_millis(250)),
                DCond::NoText(_) if has_subframes => left.min(Duration::from_millis(250)),
                _ => left,
            };
            let expr = if slice.is_zero() { format!("__cua.check({c})") } else { format!("__cua.wait({c}, {})", slice.as_millis()) };
            match self.eval(handle, &expr, !slice.is_zero(), slice + Duration::from_secs(1)) {
                Ok(v) => {
                    if v.as_bool() == Some(true) {
                        if let DCond::NoText(needle) = cond
                            && subframe_has_text(&needle.to_lowercase())
                        {
                            if Instant::now() >= deadline {
                                return Ok(false);
                            }
                            std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                            continue;
                        }
                        return Ok(true);
                    }
                    if Instant::now() >= deadline {
                        return Ok(match cond {
                            DCond::Text(needle) => subframe_has_text(&needle.to_lowercase()),
                            DCond::Changed(fp) => self.fingerprint(handle).is_ok_and(|cur| cur != *fp),
                            _ => false,
                        });
                    }
                }
                Err(e) if e.contains("dialog") => return Ok(matches!(cond, DCond::Changed(_))),
                Err(e) => return Err(e),
            }
        }
    }

    fn settle(&self, handle: &str, timeout: Duration) {
        let Ok(ps) = self.page_state(handle) else { return };
        let deadline = Instant::now() + timeout;
        // A started navigation: wait for its load event.
        ps.wait_until(deadline, |d| !d.loading || d.closed || d.dialog.is_some());
        // XHR/fetch quiet: wait briefly for fresh API requests, but cap so persistent long-polls /
        // streaming endpoints (e.g. Gmail channel/bind) never stall every click.
        let xhr_deadline = deadline.min(Instant::now() + Duration::from_millis(450));
        ps.wait_until(xhr_deadline, |d| {
            d.closed || d.dialog.is_some() || d.inflight.values().all(|t| t.elapsed() > Duration::from_millis(1200))
        });
        // Poll DOM mutation fingerprint from Rust rather than JS setTimeout: Chrome throttles
        // setTimeout in inactive background tabs to 1000 ms per tick.
        let quiet = Duration::from_millis(110);
        let mut last_fp = String::new();
        let mut last_change = Instant::now();
        loop {
            if ps.data.lock().unwrap().closed || ps.data.lock().unwrap().dialog.is_some() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let left = deadline.saturating_duration_since(now).min(Duration::from_millis(500));
            let state = self
                .eval(handle, "document.readyState + '|' + __cua.fp()", false, left)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string));
            let Some(cur) = state else { return };
            let loading = cur.starts_with("loading|");
            if cur != last_fp {
                last_fp = cur;
                last_change = now;
            } else if !loading && now.duration_since(last_change) >= quiet {
                return;
            }
            let next = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(30));
            if next.is_zero() {
                return;
            }
            std::thread::sleep(next);
        }
    }

    fn fingerprint(&self, handle: &str) -> Result<String, String> {
        let ps = self.page_state(handle)?;
        if let Some(d) = ps.data.lock().unwrap().dialog.clone() {
            return Ok(format!("dialog:{}", d.message));
        }
        let mut fp = self.eval(handle, "__cua.fp()", false, T_CALL)?.as_str().unwrap_or("").to_string();
        let mut subframe_ids: Vec<String> = ps.data.lock().unwrap().subframes.keys().cloned().collect();
        subframe_ids.sort();
        for fid in subframe_ids {
            if let Ok(v) = self.eval_subframe(handle, &fid, "__cua.fp()", false, Duration::from_secs(1))
                && let Some(s) = v.as_str()
            {
                fp.push('|');
                fp.push_str(s);
            }
        }
        Ok(fp)
    }

    fn capture(&self, handle: &str) -> Result<Frame, String> {
        let t0 = Instant::now();
        let (cdp, sid, _) = self.attach(handle)?;
        // On live user tabs, `captureBeyondViewport: true` clipped to `cssVisualViewport` uses
        // Chromium's offscreen compositor path, capturing inactive tabs even in occluded or
        // minimized windows without opening a second window or stealing focus.
        let params = if self.is_live()
            && let Ok(m) = cdp.call(Some(&sid), "Page.getLayoutMetrics", json!({}), Duration::from_secs(3))
            && let Some(vp) = m.get("cssVisualViewport")
            && let (Some(w), Some(h)) = (vp["clientWidth"].as_f64(), vp["clientHeight"].as_f64())
            && w >= 1.0
            && h >= 1.0
        {
            let x = vp["pageX"].as_f64().unwrap_or(0.0).max(0.0);
            let y = vp["pageY"].as_f64().unwrap_or(0.0).max(0.0);
            json!({
                "format": "png",
                "fromSurface": true,
                "captureBeyondViewport": true,
                "clip": {"x": x, "y": y, "width": w, "height": h, "scale": 1}
            })
        } else {
            json!({"format": "png", "fromSurface": true, "captureBeyondViewport": false})
        };
        let timeout = if self.is_live() { Duration::from_secs(10) } else { Duration::from_secs(20) };
        let r = cdp
            .call(Some(&sid), "Page.captureScreenshot", params, timeout)
            .map_err(|e| {
                if self.is_live() && (e.contains("no answer in") || e.contains("timed out")) {
                    format!("BACKGROUND_TAB: {e}")
                } else {
                    e
                }
            })?;
        let b64 = r["data"].as_str().ok_or("no screenshot data")?;
        let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
        let frame = crate::vision::decode_png(&png)?;
        let elapsed = t0.elapsed().as_millis();
        if elapsed >= 300 {
            crate::log!("web: capture {}x{} png={}KB in {}ms", frame.width, frame.height, png.len().div_ceil(1024), elapsed);
        }
        Ok(frame)
    }

    fn capture_region(&self, handle: &str, region: crate::vision::Region) -> Result<(Frame, u32, u32), String> {
        let t0 = Instant::now();
        let (cdp, sid, _) = self.attach(handle)?;
        let dpr = self.view(handle).ok().map_or(1.0, |v| v.dpr);
        let (page_x, page_y, vw, vh) = cdp
            .call(Some(&sid), "Page.getLayoutMetrics", json!({}), Duration::from_secs(3))
            .ok()
            .and_then(|m| {
                let vp = m.get("cssVisualViewport")?;
                let w = vp["clientWidth"].as_f64()?;
                let h = vp["clientHeight"].as_f64()?;
                (w >= 1.0 && h >= 1.0).then_some((
                    vp["pageX"].as_f64().unwrap_or(0.0).max(0.0),
                    vp["pageY"].as_f64().unwrap_or(0.0).max(0.0),
                    w,
                    h,
                ))
            })
            .unwrap_or((0.0, 0.0, 0.0, 0.0));
        let mut cx = (region.x as f64 / dpr).max(0.0);
        let mut cy = (region.y as f64 / dpr).max(0.0);
        let mut cw = (region.w as f64 / dpr).max(1.0);
        let mut ch = (region.h as f64 / dpr).max(1.0);
        if vw >= 1.0 && vh >= 1.0 {
            if cx >= vw || cy >= vh {
                return Ok((self.capture(handle)?, 0, 0));
            }
            cw = cw.min((vw - cx).max(1.0));
            ch = ch.min((vh - cy).max(1.0));
        }
        cx = cx.floor();
        cy = cy.floor();
        let params = json!({
            "format": "png",
            "fromSurface": true,
            "captureBeyondViewport": true,
            "clip": {"x": page_x + cx, "y": page_y + cy, "width": cw.ceil(), "height": ch.ceil(), "scale": 1}
        });
        let timeout = if self.is_live() { Duration::from_secs(10) } else { Duration::from_secs(20) };
        let r = cdp
            .call(Some(&sid), "Page.captureScreenshot", params, timeout)
            .map_err(|e| {
                if self.is_live() && (e.contains("no answer in") || e.contains("timed out")) {
                    format!("BACKGROUND_TAB: {e}")
                } else {
                    e
                }
            })?;
        let b64 = r["data"].as_str().ok_or("no screenshot data")?;
        let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
        let frame = crate::vision::decode_png(&png)?;
        let elapsed = t0.elapsed().as_millis();
        if elapsed >= 300 {
            crate::log!(
                "web: capture_region {}x{} png={}KB in {}ms",
                frame.width,
                frame.height,
                png.len().div_ceil(1024),
                elapsed
            );
        }
        Ok((frame, (cx * dpr).round() as u32, (cy * dpr).round() as u32))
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
        if let Some(k) = self.eval(handle, &format!("__cua.findLoc({})", js_str(locator)), false, T_CALL)?.as_str() {
            return Ok(Some(k.to_string()));
        }
        let subframe_ids: Vec<String> = self.page_state(handle).ok().map(|ps| ps.data.lock().unwrap().subframes.keys().cloned().collect()).unwrap_or_default();
        for fid in subframe_ids {
            if let Ok(v) = self.eval_subframe(handle, &fid, &format!("__cua.findLoc({})", js_str(locator)), false, Duration::from_secs(2))
                && let Some(k) = v.as_str()
            {
                return Ok(Some(format!("f:{fid}:{k}")));
            }
        }
        Ok(None)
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
        use crate::engine::InputKind;
        let classify = |expr: &str| {
            format!(
                "(() => {{ let e = {expr}; while (e && e.shadowRoot && e.shadowRoot.activeElement) e = e.shadowRoot.activeElement; if (!e) return 'normal'; if (e.tagName === 'IFRAME') return 'iframe'; const t = (e.type || '').toLowerCase(); if (e.tagName === 'INPUT' && t === 'file') return 'file'; const ac = (e.getAttribute && e.getAttribute('autocomplete') || '').toLowerCase(); if ((e.tagName === 'INPUT' && t === 'password') || ac.includes('password')) return 'password'; return 'normal'; }})()"
            )
        };
        let parse = |v: Result<Value, String>| match v.ok().and_then(|x| x.as_str().map(str::to_string)).as_deref() {
            Some("file") => (InputKind::File, false),
            Some("password") => (InputKind::Password, false),
            Some("iframe") => (InputKind::Normal, true),
            _ => (InputKind::Normal, false),
        };
        match key {
            Some(k) => {
                let res = match parse_frame_key(k) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &classify(&format!("__cua.el({})", js_str(ik))), false, Duration::from_secs(2)),
                    None => self.eval(handle, &classify(&format!("__cua.el({})", js_str(k))), false, Duration::from_secs(2)),
                };
                parse(res).0
            }
            None => {
                let (kind, is_iframe) = parse(self.eval(handle, &classify("document.activeElement"), false, Duration::from_secs(2)));
                if kind != InputKind::Normal || !is_iframe {
                    return kind;
                }
                let fids: Vec<String> = self
                    .page_state(handle)
                    .ok()
                    .map(|ps| ps.data.lock().unwrap().subframes.keys().cloned().collect())
                    .unwrap_or_default();
                for fid in fids {
                    let (sk, _) = parse(self.eval_subframe(handle, &fid, &classify("document.activeElement"), false, Duration::from_secs(1)));
                    if sk != InputKind::Normal {
                        return sk;
                    }
                }
                InputKind::Normal
            }
        }
    }

    fn is_captcha_target(&self, handle: &str, at: &Pointer) -> bool {
        match at {
            Pointer::Key(key) => {
                if let Some((fid, _)) = parse_frame_key(key)
                    && let Ok(ps) = self.page_state(handle)
                    && let Some(sf) = ps.data.lock().unwrap().subframes.get(fid)
                    && is_captcha_hint(&sf.url)
                {
                    return true;
                }
                let check = |ik: &str| {
                    format!(
                        "(() => {{ let e = __cua.el({}); let s = ''; for (let i = 0; i < 4 && e; i++, e = e.parentElement) {{ s += ' ' + (e.id||'') + ' ' + (typeof e.className === 'string' ? e.className : '') + ' ' + (e.getAttribute && (e.getAttribute('aria-label')||e.getAttribute('title')||e.getAttribute('name')||e.getAttribute('src')||'') || '') + ' ' + ((e.innerText||'').slice(0, 80)); }} return s; }})()",
                        js_str(ik)
                    )
                };
                let res = match parse_frame_key(key) {
                    Some((fid, ik)) => self.eval_subframe(handle, fid, &check(ik), false, Duration::from_secs(2)),
                    None => self.eval(handle, &check(key), false, Duration::from_secs(2)),
                };
                res.ok().and_then(|v| v.as_str().map(is_captcha_hint)).unwrap_or(false)
            }
            Pointer::Pixel(x, y) => {
                let expr = format!(
                    "(() => {{ const dpr = window.devicePixelRatio || 1; let e = document.elementFromPoint({x}/dpr, {y}/dpr); let s = ''; for (let i = 0; i < 4 && e; i++, e = e.parentElement) {{ s += ' ' + (e.id||'') + ' ' + (typeof e.className === 'string' ? e.className : '') + ' ' + (e.getAttribute && (e.getAttribute('aria-label')||e.getAttribute('title')||e.getAttribute('name')||e.getAttribute('src')||'') || '') + ' ' + ((e.innerText||'').slice(0, 80)); }} return s; }})()"
                );
                self.eval(handle, &expr, false, Duration::from_secs(2))
                    .ok()
                    .and_then(|v| v.as_str().map(is_captcha_hint))
                    .unwrap_or(false)
            }
        }
    }

    fn settle_captcha(&self, handle: &str, timeout: Duration) {
        let Ok((cdp, parent_sid, ps)) = self.attach(handle) else { return };
        let start = Instant::now();
        let deadline = start + timeout;
        // Network round-trip to reCAPTCHA/hCaptcha verification servers typically takes 0.7-1.6s;
        // wait up to `pending_grace` for either `checked` or a loaded tile grid before concluding idle.
        let pending_grace = Duration::from_millis(2000).min(timeout);
        let mut quiet_polls = 0u32;
        while Instant::now() < deadline {
            if ps.data.lock().unwrap().closed || ps.data.lock().unwrap().dialog.is_some() {
                return;
            }
            self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
            let mut any_checked = false;
            let mut any_loading = false;
            let mut any_ready = false;
            let mut inspect = |v: &Value| {
                if v["checked"].as_bool() == Some(true) {
                    any_checked = true;
                }
                if v["loading"].as_bool() == Some(true) {
                    any_loading = true;
                }
                if v["ready"].as_bool() == Some(true) {
                    any_ready = true;
                }
            };
            if let Ok(v) = self.eval(handle, "__cua.captchaState()", false, Duration::from_millis(500)) {
                inspect(&v);
            }
            let fids: Vec<String> = ps
                .data
                .lock()
                .unwrap()
                .subframes
                .values()
                .filter(|sf| is_captcha_hint(&sf.url))
                .map(|sf| sf.target_id.clone())
                .collect();
            for fid in &fids {
                if let Ok(v) = self.eval_subframe(handle, fid, "__cua.captchaState()", false, Duration::from_millis(500)) {
                    inspect(&v);
                }
            }
            if (any_checked || any_ready) && !any_loading {
                crate::log!(
                    "captcha settle {handle}: {}ms checked={any_checked} ready={any_ready} frames={}",
                    start.elapsed().as_millis(),
                    fids.len()
                );
                return;
            }
            if !any_loading && start.elapsed() >= pending_grace {
                quiet_polls += 1;
                if quiet_polls >= 2 {
                    crate::log!(
                        "captcha settle {handle}: {}ms quiet checked={any_checked} ready={any_ready} frames={}",
                        start.elapsed().as_millis(),
                        fids.len()
                    );
                    return;
                }
            } else {
                quiet_polls = 0;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                crate::log!(
                    "captcha settle {handle}: {}ms timeout checked={any_checked} ready={any_ready} loading={any_loading} frames={}",
                    start.elapsed().as_millis(),
                    fids.len()
                );
                return;
            }
            std::thread::sleep(left.min(Duration::from_millis(80)));
        }
    }

    fn captcha_challenge_region(&self, handle: &str) -> Option<crate::vision::Region> {
        let (cdp, parent_sid, ps) = self.attach(handle).ok()?;
        self.sync_inproc_subframes(&cdp, &parent_sid, &ps);
        let dpr = self.view(handle).ok().map_or(1.0, |v| v.dpr);
        let candidates: Vec<(String, String)> = ps
            .data
            .lock()
            .unwrap()
            .subframes
            .values()
            .filter(|sf| is_captcha_hint(&sf.url))
            .map(|sf| (sf.target_id.clone(), sf.url.to_ascii_lowercase()))
            .collect();
        let mut best: Option<(f64, crate::vision::Region)> = None;
        for (fid, url) in candidates {
            let Some((ox, oy, ow, oh)) = self.subframe_box(&cdp, &parent_sid, &fid) else { continue };
            if ow < 180.0 || oh < 180.0 {
                continue;
            }
            let is_challenge = url.contains("bframe") || url.contains("challenge") || oh >= 260.0;
            let score = ow * oh + if is_challenge { 1e9 } else { 0.0 };
            let reg = crate::vision::Region {
                x: (ox * dpr).max(0.0).floor() as u32,
                y: (oy * dpr).max(0.0).floor() as u32,
                w: (ow * dpr).round().max(1.0) as u32,
                h: (oh * dpr).round().max(1.0) as u32,
            };
            if best.is_none_or(|(bs, _)| score > bs) {
                best = Some((score, reg));
            }
        }
        best.map(|(_, r)| r)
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
        let (cdp, sid, _) = self.attach(handle)?;
        match spec {
            crate::engine::ResizeSpec::Reset => {
                cdp.call(Some(&sid), "Emulation.clearDeviceMetricsOverride", json!({}), T_CALL)?;
                let _ = cdp.call(Some(&sid), "Emulation.setTouchEmulationEnabled", json!({"enabled": false}), T_CALL);
                Ok(())
            }
            crate::engine::ResizeSpec::Size { width, height, dpr, mobile } => {
                cdp.call(
                    Some(&sid),
                    "Emulation.setDeviceMetricsOverride",
                    json!({"width": width, "height": height, "deviceScaleFactor": dpr, "mobile": mobile}),
                    T_CALL,
                )?;
                let _ = cdp.call(Some(&sid), "Emulation.setTouchEmulationEnabled", json!({"enabled": mobile}), T_CALL);
                Ok(())
            }
        }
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
